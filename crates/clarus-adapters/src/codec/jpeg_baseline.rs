// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! JPEG Baseline codec - decode/encode via `jpeg-decoder` crate.
//!
//! Transfer Syntax: 1.2.840.10008.1.2.4.50 (JPEG Baseline, lossy 8-bit).
//!
//! # DICOM-specific considerations
//!
//! DICOM JPEG Baseline uses YBR_FULL_422 photometric interpretation.
//! After decoding, pixels are in RGB. Color space conversion is handled
//! by the transcode pipeline in [`crate::transcode`].
//!
//! # Limitations
//! - Only 8-bit images are supported (JPEG Baseline is inherently 8-bit)
//! - JPEG encode uses quality=95 by default
//! - JPEG Lossless and JPEG 2000 are NOT covered here; they live in the
//!   shared transcode pipeline instead

#![forbid(unsafe_code)]

use super::jpegls::BitWidthPolicy;
use super::{CodecError, DecodedPixels, DicomCodec, DicomMeta, ts_uid};
use super::{
    TAG_BITS_ALLOCATED, TAG_BITS_STORED, TAG_COLUMNS, TAG_PHOTOMETRIC_INTERPRETATION,
    TAG_PIXEL_DATA, TAG_PIXEL_REPRESENTATION, TAG_ROWS, TAG_SAMPLES_PER_PIXEL,
};

/// Codec for JPEG Baseline (1.2.840.10008.1.2.4.50).
pub struct JpegBaselineCodec;

/// Extra decoded bytes allowed beyond `Rows * Columns * 3` (64 KiB).
///
/// The bound handed to `jpeg_decoder::Decoder::set_max_decoding_buffer_size`
/// is what stops a decoder from materialising a frame larger than the one the
/// (verified) DICOM geometry describes. Three bytes per pixel is the widest
/// interleaved output this codec accepts, and the slack covers a padded
/// partial row without opening the door to a second frame.
const DECODE_BUFFER_SLACK_BYTES: usize = 64 * 1024;

/// Ceiling on the sample count the DECLARED DICOM geometry may ask for, in
/// bytes at three bytes per pixel (1 GiB).
///
/// Rows and Columns are u16, so a header can declare 65535 x 65535 - about
/// 12.9 GiB at three bytes per pixel - and nothing downstream could carry such
/// a frame. The check runs before the first frame is parsed, so a lying header
/// is refused without the decoder seeing it at all. The same ceiling the JPEG
/// XL output budget uses, so the two codecs refuse the same sizes.
/// Aggregate decoded-output budget for one JPEG-family instance.
///
/// One gibibyte covers the DICOM images this server is expected to serve (a
/// 4096 x 4096 x 3 x 2-byte instance is 96 MiB, ten times over) while keeping a
/// single transcode comfortably inside a small VM. It bounds the DECODED
/// output, which is what the decoder allocates; the encoded source can be far
/// smaller and is bounded separately by the frame caps.
pub(crate) const JPEG_DECODE_BUDGET_BYTES: usize = 1024 * 1024 * 1024;

impl DicomCodec for JpegBaselineCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::JPEG_BASELINE
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        let meta = parse_jpeg_meta(dicom_bytes, BitWidthPolicy::Eight)?;

        // Encapsulated PixelData: one JPEG codestream per frame. Reuse the
        // shared fragment extractor (BOT detection incl. the filled 1-entry
        // case, 01.09 field).
        let fragments = super::jpegls::extract_encapsulated_fragments(dicom_bytes)
            .map_err(|e| CodecError::DecodeFailed(format!("JPEG pixel data not found: {e}")))?;
        if fragments.is_empty() {
            return Err(CodecError::DecodeFailed("JPEG pixel data is empty".into()));
        }

        let frames = meta.frames.max(1) as usize;
        // Budget from the VALIDATED DICOM geometry, applied before the frame
        // grouping and before any codestream byte is parsed. This is
        // deliberately the FIRST bound: Rows/Columns are u16, so the metadata
        // alone can declare a size no consumer could hold, and refusing it here
        // costs nothing. Running the empty-BOT scanner first would let a
        // malformed over-budget payload fail on a marker parse instead, which
        // reports a confusing reason and does work the budget already forbids.
        //
        // The budget is the AGGREGATE output of the instance, not one frame:
        // 100 frames of 12 MiB is a 1.2 GiB answer, and the per-frame limit
        // below never sees that because it only bounds each frame. The planar
        // planes hold those bytes once and the assembled `data` buffer holds
        // them a second time, so the budget is applied to the sum of both.
        //
        // The per-pixel width comes from the VERIFIED sample count, not from a
        // flat three: a conformant 20000 x 20000 grayscale frame is 400 M
        // samples, and charging it three samples per pixel refused a legal
        // image. The sample count is what `set_max_decoding_buffer_size` is
        // expressed in (jpeg-decoder 0.3.2 decoder.rs:636 multiplies
        // components x width x height), and a baseline frame is 8-bit, so the
        // sample count IS the byte count.
        let pixel_count = meta.rows as usize * meta.columns as usize;
        let spp = meta.samples_per_pixel as usize;
        let per_frame = pixel_count
            .checked_mul(spp)
            .ok_or_else(|| CodecError::DecodeFailed("JPEG Baseline: size overflow".into()))?;
        let aggregate = per_frame
            // Two buffers: the frame planes and the assembled output.
            .checked_mul(2)
            .and_then(|n| n.checked_mul(frames))
            .ok_or_else(|| {
                CodecError::ResourceLimit("JPEG Baseline: aggregate size overflow".into())
            })?;
        if aggregate > JPEG_DECODE_BUDGET_BYTES {
            // ResourceLimit, not NonConformantCodestream: the file is legal and
            // the answer is "this server will not decode it", not "your DICOM
            // is broken".
            return Err(CodecError::ResourceLimit(format!(
                "JPEG Baseline: {frames} frame(s) of {}x{}x{spp} need about {aggregate} bytes \
                 of decoded output, above the {JPEG_DECODE_BUDGET_BYTES}-byte decode budget",
                meta.columns, meta.rows
            )));
        }

        // A single frame may legitimately arrive split across fragments
        // (PS3.5 A.4 lets an encoder break a codestream anywhere), so the
        // fragment count alone cannot tell a split frame from a frame
        // boundary. The Basic Offset Table is what distinguishes them: a
        // non-empty table gives one offset per frame (PS3.5 A.4), and the
        // fragments between two offsets belong to one frame. Counting
        // fragments instead rejected a conformant two-frame file whose first
        // frame arrived in two fragments, because 3 fragments != 2 frames.
        let bot = super::jpegls::extract_basic_offset_table(dicom_bytes);
        let fragments = group_fragments_by_frame(fragments, bot, frames)?;
        if fragments.len() != frames {
            return Err(CodecError::DecodeFailed(format!(
                "JPEG Baseline: fragment count {} != NumberOfFrames {}",
                fragments.len(),
                frames
            )));
        }

        // What the decoder's own limit does and does not do, verified against
        // jpeg-decoder 0.3.2 (decoder.rs): `read_info` calls
        // `decode_internal(true, ..)` and returns right after `parse_sof`
        // (line 383), BEFORE the SOS branch that allocates the coefficient
        // planes (line 401). `set_max_decoding_buffer_size` is consulted only
        // in `decode_planes` (line 636), i.e. inside `decode()`. So the header
        // parse allocates nothing sized by the codestream's declared geometry,
        // and setting the limit between `read_info` and `decode` - where the
        // code below sets it - is early enough.
        let mut samples = 0usize;
        // Per-frame planar buffers, then assembled per-plane frame-major
        // (all frames of R, then all frames of G... - codec convention).
        // Reserving the counted frames is bounded by the aggregate budget
        // above, so the count cannot ask for more slots than were paid for.
        let mut frame_planes: Vec<Vec<u8>> = Vec::with_capacity(frames.min(fragments.len()));

        for frag in &fragments {
            let mut decoder = jpeg_decoder::Decoder::new(&frag[..]);
            // `Decoder::new` parses nothing; `read_info` parses the headers and
            // stops. That is what makes the dims check below happen BEFORE the
            // entropy decode: a codestream declaring a gigapixel frame is
            // refused here, having allocated only its coefficient planes.
            decoder
                .read_info()
                .map_err(|e| CodecError::DecodeFailed(format!("JPEG header: {e}")))?;
            let info = decoder
                .info()
                .ok_or_else(|| CodecError::DecodeFailed("JPEG decoder info unavailable".into()))?;
            // T.81 B.2.2 with PS3.5 Table 8.2.1-1: this transfer syntax carries
            // Sequential DCT (SOF0) and nothing else. Checking only "not
            // progressive" let SOF3 (lossless) through: it is not
            // `DctProgressive`, so it reached `decode()` and was decoded by the
            // crate's LOSSLESS path while this codec reported an 8-bit baseline
            // image. The positive test is the one the standard states.
            if info.coding_process != jpeg_decoder::CodingProcess::DctSequential {
                return Err(CodecError::NonConformantCodestream(format!(
                    "JPEG Baseline: coding process {:?} is not Sequential DCT (SOF0); PS3.5 \
                     Table 8.2.1-1 defines this syntax as baseline only",
                    info.coding_process
                )));
            }
            super::verify_codestream_dims(
                u32::from(info.width),
                u32::from(info.height),
                meta.columns,
                meta.rows,
            )?;
            // Second bound, with the declared geometry verified: the decoder
            // refuses a buffer larger than this before it allocates the
            // interleaved output. The image is Rows x Columns, so the limit only
            // has to admit its own output plus a short sample.
            let pixels = meta.rows as usize * meta.columns as usize;
            decoder.set_max_decoding_buffer_size(
                pixels
                    .saturating_mul(3)
                    .saturating_add(DECODE_BUFFER_SLACK_BYTES),
            );

            let frame_pixels = decoder
                .decode()
                .map_err(|e| CodecError::DecodeFailed(format!("JPEG decode error: {e}")))?;
            let info = decoder
                .info()
                .ok_or_else(|| CodecError::DecodeFailed("JPEG decoder info unavailable".into()))?;

            let s = match info.pixel_format {
                jpeg_decoder::PixelFormat::L8 => 1,
                // PS3.3 C.7.6.3.1.1: DICOM has no four-component photometric
                // interpretation, and `jpeg-decoder` performs no CMYK->RGB
                // conversion, so a 4-component frame has no representation here.
                // The previous `if L8 { 1 } else { 3 }` classified CMYK32 as
                // three samples and de-interleaved its RGBA-laid-out bytes as
                // RGB: every pixel boundary after the first shifted by one
                // sample, a quarter of the data was dropped, and the call
                // returned success.
                jpeg_decoder::PixelFormat::CMYK32 => {
                    return Err(CodecError::NonConformantCodestream(
                        "JPEG Baseline: four-component (CMYK) codestream has no DICOM \
                         photometric interpretation and no CMYK conversion exists in this \
                         decoder"
                            .into(),
                    ));
                }
                other => {
                    let count = other.pixel_bytes();
                    // RGB24 is the only remaining format a baseline frame can
                    // produce (the crate forces 8-bit precision on the lossy
                    // path, decoder.rs:358), so anything else is a format this
                    // codec has no layout for.
                    if count != 3 {
                        return Err(CodecError::DecodeFailed(format!(
                            "JPEG Baseline: decoded pixel format {other:?} has {count} bytes \
                             per pixel; expected L8 or RGB24"
                        )));
                    }
                    3
                }
            };
            // PS3.3 C.7.6.3.1.1: SamplesPerPixel describes the value that is
            // stored, so the decoded JPEG format and the attribute have to
            // agree. They were not compared, and a three-component codestream
            // declared as one sample decoded as colour behind metadata that
            // says monochrome - every downstream consumer then reads 3N bytes
            // as N samples.
            if s != meta.samples_per_pixel as usize {
                return Err(CodecError::DecodeFailed(format!(
                    "JPEG Baseline: decoded {s} component(s) but SamplesPerPixel (0028,0002) \
                     declares {}",
                    meta.samples_per_pixel
                )));
            }
            if samples == 0 {
                samples = s;
            } else if s != samples {
                return Err(CodecError::DecodeFailed(format!(
                    "JPEG Baseline: frame sample count changed {} -> {}",
                    samples, s
                )));
            }
            // jpeg-decoder outputs interleaved RGB for color.
            let planar = if s == 3 {
                interleaved_to_planar(&frame_pixels, meta.rows as usize, meta.columns as usize)
            } else {
                frame_pixels
            };
            frame_planes.push(planar);
        }

        let mut data = Vec::with_capacity(pixel_count * samples * frames);
        for channel in 0..samples {
            for plane in frame_planes.iter().take(frames) {
                data.extend_from_slice(&plane[channel * pixel_count..(channel + 1) * pixel_count]);
            }
        }

        // PS3.3 C.7.6.3.1.1: `jpeg-decoder` converts YCbCr->RGB internally
        // (`compute_image` calls `color_convert_line_ycbcr`), so a 3-component
        // decode IS RGB in R,G,B order, whatever the source declared - which is
        // why the resolver labels YBR_FULL_422 RGB. The monochrome polarity, by
        // contrast, is NOT a property of the decode: MONOCHROME1 and
        // MONOCHROME2 hold the same samples and differ only in how they are
        // displayed, so it must be carried through from the source.
        let photometric_interpretation: String = super::photometric::resolve_pi(
            super::photometric::CodecFamily::JpegBaseline,
            ts_uid::JPEG_BASELINE,
            &meta.photometric_interpretation,
            samples as u8,
        )?
        .to_string();

        Ok(DecodedPixels {
            data,
            rows: meta.rows,
            columns: meta.columns,
            samples_per_pixel: samples as u8,
            bits_allocated: 8,
            photometric_interpretation,
        })
    }

    fn encode(&self, pixels: &DecodedPixels, meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        if meta.frames > 1 {
            return Err(CodecError::EncodeFailed(
                "JPEG Baseline multi-frame encode is not supported".into(),
            ));
        }
        if pixels.bits_allocated != 8 {
            return Err(CodecError::EncodeFailed(format!(
                "JPEG Baseline requires 8-bit pixels, got {}-bit",
                pixels.bits_allocated
            )));
        }

        let width = pixels.columns;
        let height = pixels.rows;

        // PS3.3 C.7.6.3.1.1: SamplesPerPixel is 1 or 3. Anything else fell
        // through to the monochrome branch below, so a two-sample image was
        // encoded as a JPEG with the samples silently reinterpreted as Luma.
        if pixels.samples_per_pixel != 1 && pixels.samples_per_pixel != 3 {
            return Err(CodecError::EncodeFailed(format!(
                "JPEG Baseline: SamplesPerPixel must be 1 or 3, got {}",
                pixels.samples_per_pixel
            )));
        }

        // Build interleaved pixel buffer for JPEG encoder.
        // PS3.3 C.7.6.3.1.3: with SamplesPerPixel 3 the value holds three
        // whole-image planes - rows * columns bytes each. `planar_to_
        // interleaved` indexes all three, so a short buffer is a panic on
        // input rather than an error the caller can handle.
        let pixel_count = pixels.rows as usize * pixels.columns as usize;
        let interleaved = if pixels.samples_per_pixel == 3 {
            let needed = pixel_count
                .checked_mul(3)
                .ok_or_else(|| CodecError::EncodeFailed("pixel count overflow".into()))?;
            if pixels.data.len() < needed {
                return Err(CodecError::EncodeFailed(format!(
                    "JPEG Baseline: colour buffer holds {} bytes, {} rows x {} columns x 3 \
                     samples need {}",
                    pixels.data.len(),
                    pixels.rows,
                    pixels.columns,
                    needed
                )));
            }
            planar_to_interleaved(&pixels.data, pixels.rows as usize, pixels.columns as usize)
        } else {
            if pixels.data.len() < pixel_count {
                return Err(CodecError::EncodeFailed(format!(
                    "JPEG Baseline: monochrome buffer holds {} bytes, {} rows x {} columns \
                     need {}",
                    pixels.data.len(),
                    pixels.rows,
                    pixels.columns,
                    pixel_count
                )));
            }
            pixels.data.clone()
        };

        let mut output = Vec::new();

        let encoder = jpeg_encoder::Encoder::new(&mut output, 95);
        encoder
            .encode(
                &interleaved,
                width,
                height,
                if pixels.samples_per_pixel == 3 {
                    jpeg_encoder::ColorType::Rgb
                } else {
                    jpeg_encoder::ColorType::Luma
                },
            )
            .map_err(|e| CodecError::EncodeFailed(format!("JPEG encode error: {e}")))?;

        Ok(output)
    }

    fn encode_pixeldata(
        &self,
        pixels: &DecodedPixels,
        meta: &DicomMeta,
    ) -> Result<Vec<u8>, CodecError> {
        let compressed = self.encode(pixels, meta)?;
        Ok(crate::codec::build_encapsulated_pixeldata(&compressed))
    }
}

/// Group the fragments of an encapsulated Pixel Data value into frames.
///
/// PS3.5 A.4: a non-empty Basic Offset Table holds one offset per frame, in
/// bytes from the first fragment's Item tag to the Item tag of the first
/// fragment of that frame. Two fragments between consecutive offsets are one
/// frame split in two, and must be joined before the JPEG decoder sees them.
/// An empty table says nothing about frame boundaries, so a single-frame
/// image is the only case where joining everything is correct.
///
/// Shared with the JPEG 2000 decoder: J2K, unlike JPEG Baseline, may split one
/// frame across fragments (PS3.5 A.4), so its decoder uses the same BOT-based
/// per-frame grouping instead of joining the whole item stream.
pub(crate) fn group_fragments_by_frame(
    fragments: Vec<Vec<u8>>,
    bot: Vec<u32>,
    frames: usize,
) -> Result<Vec<Vec<u8>>, CodecError> {
    if bot.len() < 2 {
        // No usable table. Whole-item joining is only correct for one frame;
        // with several, the frame boundaries have to be found in the bytes.
        if frames <= 1 {
            return Ok(vec![fragments.into_iter().flatten().collect()]);
        }
        return split_at_codestream_endings(fragments, frames);
    }
    if bot.len() != frames {
        return Err(CodecError::DecodeFailed(format!(
            "JPEG Baseline: Basic Offset Table holds {} entries for {} frames",
            bot.len(),
            frames
        )));
    }

    // PS3.5 A.4: an offset is the distance from the first byte of the first
    // fragment's Item tag to the first byte of the target frame's Item tag.
    // Fragment k therefore starts at the sum of the Item headers and values
    // before it - the value of fragment 0 being padded to even length.
    let mut lengths = Vec::with_capacity(fragments.len());
    let mut starts = Vec::with_capacity(fragments.len());
    let mut at = 0u32;
    for frag in &fragments {
        starts.push(at);
        let padding = if frag.len().is_multiple_of(2) { 0 } else { 1 };
        at = at
            .checked_add(8 + frag.len() as u32 + padding)
            .ok_or_else(|| CodecError::DecodeFailed("fragment offsets overflow".into()))?;
        lengths.push(frag);
    }

    // PS3.5 A.4: each offset is the distance from the first byte of the first
    // fragment's Item tag to the first byte of the target frame's Item tag, so
    // every declared boundary must land EXACTLY on an Item start - including
    // the FIRST, which must be 0 because the first frame starts at the first
    // Item. The grouping loop below only compares `>=`, so an offset one byte
    // past a real boundary - or rounded UP to the next Item start - still
    // produced a plausible grouping and decoded: the table was wrong and
    // nothing said so. `.skip(1)` left bot[0] unchecked, so a table opening
    // at 5 passed and the first frame's real first fragment was dropped.
    //
    // Validated here, before the loop consumes `starts`.
    for (index, offset) in bot.iter().enumerate() {
        if !starts.contains(offset) {
            return Err(CodecError::NonConformantCodestream(format!(
                "Basic Offset Table entry {index} is {offset}, which is not the start of any \
                 Fragment Item (starts: {starts:?}); PS3.5 A.4 requires an offset to point at \
                 the first byte of a frame's first Item tag"
            )));
        }
    }
    // Offsets must also be strictly increasing, otherwise a table names the same
    // boundary twice and one frame would be empty.
    for pair in bot.windows(2) {
        if pair[0] >= pair[1] {
            return Err(CodecError::NonConformantCodestream(format!(
                "Basic Offset Table is not strictly increasing: {} then {} (PS3.5 A.4)",
                pair[0], pair[1]
            )));
        }
    }

    let mut grouped = Vec::with_capacity(frames);
    let mut current: Vec<u8> = Vec::new();
    let mut frame = 0usize;
    for (frag, start) in lengths.into_iter().zip(starts) {
        while frame + 1 < bot.len() && start >= bot[frame + 1] {
            grouped.push(std::mem::take(&mut current));
            frame += 1;
        }
        current.extend_from_slice(frag);
    }
    grouped.push(current);
    Ok(grouped)
}

// ===========================================================================
// Codestream boundaries (empty Basic Offset Table)
// ===========================================================================

/// JPEG EOI (T.81 B.1.1.3) and JPEG 2000 EOC (ISO/IEC 15444-1 A.4.4) are the
/// same two bytes, so one predicate serves both codecs that share the empty-BOT
/// path.
const MARKER_END_OF_CODESTREAM: [u8; 2] = [0xFF, 0xD9];

/// Split `fragments` into `frames` codestreams by their own end markers.
///
/// With an empty Basic Offset Table nothing in the DICOM header says where one
/// frame ends, and PS3.5 A.4 lets an encoder break a codestream anywhere - so
/// only the bytes carry the boundary. Counting one fragment per frame (the
/// previous rule, which let the last frame absorb the remainder) mis-grouped
/// any frame other than the last that was split across Items.
///
/// The scan only SPLITS: fragment values are already in codestream order, so a
/// marker at offset `i` of a fragment closes a codestream at `i + 2`. The
/// count must be exactly `frames`; anything else is refused rather than
/// guessed at, because a split made up by a rule that does not fit produces a
/// decodable-looking image of the wrong content.
///
/// A marker inside compressed entropy data is impossible by construction: JPEG
/// byte-stuffs every 0xFF in entropy-coded segments (T.81 B.1.1.5), and a JPEG
/// 2000 code-block segment is protected by the bit-stuffing of its arithmetic
/// coder (A.4.4), so the only 0xFFD9 in either codestream's ENTROPY data is
/// its end.
///
/// That is not the same as "the only 0xFFD9 in the codestream". A segment
/// payload that is NOT entropy-coded may legally contain the byte pair. For
/// JPEG that is every length-delimited segment: COM, APPn, and also DQT / DHT /
/// DRI / DNL / SOFn / SOS headers. T.81 B.2.4.1 writes quantization table
/// values as plain bytes, so adjacent entries 0xFF,0xD9 commonly appear in a
/// perfectly ordinary DQT - skipping only COM/APPn counted that as an EOI and
/// split the frame inside its own quantization table. Every segment with a
/// declared length is therefore skipped here, by that length (T.81 B.1.1.4: the
/// length includes its own two bytes).
///
/// Standalone markers (TEM FFFF/FF01, RSTn FFD0-FFD7, SOI FFD8, EOI FFD9) carry
/// no length field and must NOT be skipped.
///
/// JPEG 2000 is a separate grammar and gets its own scanner
/// ([`split_j2k_at_codestream_endings`]): its COM is FF64 (T.800 A.9.2), not
/// FFFE, and its tile-part structure does not follow the JPEG segment chain.
pub(crate) fn split_at_codestream_endings(
    fragments: Vec<Vec<u8>>,
    frames: usize,
) -> Result<Vec<Vec<u8>>, CodecError> {
    /// What the scanner expects next.
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        /// Scanning codestream bytes for 0xFF.
        Code,
        /// Saw 0xFF; the next byte is a marker code.
        AfterMarker,
        /// Waiting for the HIGH byte of a segment length.
        LengthHigh,
        /// Waiting for the LOW byte of a segment length.
        LengthLow(u8),
        /// Owing `n` payload bytes of the current segment.
        Payload(usize),
    }

    // The declared frame count is attacker-controlled and has NOT been checked
    // against the Item count yet, so it cannot size this reserve: a
    // NumberOfFrames of 4 billion with two Items would ask for 4 billion empty
    // Vecs. The scan can never produce more codestreams than it finds end
    // markers for, and there is at most one end marker per byte, so the
    // fragment bytes are the real upper bound; the frame count is applied as an
    // additional ceiling only when it is smaller.
    let byte_bound = fragments.iter().map(Vec::len).sum::<usize>() / 2;
    let mut out: Vec<Vec<u8>> = Vec::with_capacity(frames.min(byte_bound).min(1024));
    let mut current: Vec<u8> = Vec::new();
    // A marker may be split across two Items, so the scan runs over the
    // CONCATENATION of the fragments: a trailing 0xFF is held back until the
    // next byte arrives.
    //
    // PS3.5 A.4 pads an Item's Value to an EVEN length and the pad counts in its
    // declared length, so a codestream that ended exactly at the end of an odd
    // fragment is followed by one zero byte that belongs to no codestream. A
    // single 0x00 is therefore dropped at the START of whatever follows a
    // completed codestream, whichever fragment it lands in. JPEG and JPEG 2000
    // codestreams both begin with 0xFF (SOI / SOC), so no real codestream
    // starts with the byte this removes.
    let mut skip_pad = false;
    let mut state = State::Code;
    // PS3.5 A.4.1: "the last Fragment of a Frame shall contain the end of the
    // codestream" - a Fragment is not shared between frames. Once a
    // codestream's end marker is seen, the REST of that Item may only be the
    // pad byte. Without this rule two complete codestreams inside ONE Item
    // produced two outputs and satisfied the frame count, although a reader
    // that trusts the Item table would hand that Item to one frame and never
    // see the second codestream.
    for fragment in fragments {
        // Set once a codestream closes, while still inside the SAME fragment.
        let mut closed_in_this_fragment = false;
        for &byte in &fragment {
            if skip_pad {
                skip_pad = false;
                if byte == 0x00 {
                    // The pad byte is the only thing allowed after a close.
                    continue;
                }
            }
            if closed_in_this_fragment {
                // A close already happened inside this Item and a non-pad byte
                // follows it, so this Item would carry the tail of one
                // codestream and the head of the next.
                return Err(CodecError::NonConformantCodestream(
                    "JPEG: a codestream ends before its Fragment does; PS3.5 A.4.1 requires \
                     a Fragment to end with the codestream it carries, so one Fragment cannot \
                     hold two frames"
                        .into(),
                ));
            }
            state = match state {
                State::Payload(remaining) => {
                    current.push(byte);
                    if remaining <= 1 {
                        State::Code
                    } else {
                        State::Payload(remaining - 1)
                    }
                }
                State::LengthHigh => {
                    current.push(byte);
                    State::LengthLow(byte)
                }
                State::LengthLow(high) => {
                    current.push(byte);
                    let length = (u16::from(high) << 8) | u16::from(byte);
                    // T.81 B.1.1.4: the length includes its own two bytes, so a
                    // length below 2 cannot cover itself.
                    if length < 2 {
                        return Err(CodecError::DecodeFailed(format!(
                            "JPEG: marker segment declares length {length}, which cannot \
                             cover its own length field"
                        )));
                    }
                    let owed = usize::from(length - 2);
                    if owed == 0 {
                        State::Code
                    } else {
                        State::Payload(owed)
                    }
                }
                State::AfterMarker => {
                    current.push(0xFF);
                    match byte {
                        // T.81 B.1.1.5: byte-stuffing inserts one 00 after an FF
                        // that occurs inside entropy-coded data, and that pair is
                        // DATA with no marker and no length field. Reading the
                        // 00 as a marker code sent the scanner into
                        // `LengthHigh`, where it consumed the real EOI's bytes as
                        // a segment length and lost every frame boundary after
                        // it. Both bytes are kept so the codestream stays byte-
                        // faithful (PS3.5 A.4 carries the codestream verbatim).
                        0x00 => {
                            current.push(byte);
                            State::Code
                        }
                        0xD9 => {
                            current.push(byte);
                            out.push(std::mem::take(&mut current));
                            skip_pad = true;
                            closed_in_this_fragment = true;
                            State::Code
                        }
                        // T.81 B.1.1.3: standalone markers carry NO length
                        // field. TEM (FF01) and RSTn (FFD0-FFD7) may only occur
                        // outside the segment chain / inside entropy data, and
                        // SOI (FFD8) opens a codestream.
                        0x01 | 0xD0..=0xD7 | 0xD8 => {
                            current.push(byte);
                            State::Code
                        }
                        // Every other marker is followed by a two-byte length
                        // covering itself plus the payload (T.81 B.1.1.4). The
                        // payload is not entropy-coded, so it may contain
                        // 0xFFD9: DQT writes quantization VALUES as plain bytes
                        // (B.2.4.1) and adjacent entries 0xFF,0xD9 are ordinary
                        // there. Skipping only COM/APPn counted that as EOI and
                        // split the frame inside its own quantization table.
                        //
                        // A second 0xFF is not a marker code either: JPEG
                        // byte-stuffing inserts at most one 00, so FF FF can
                        // occur at a scan boundary. Treating the second FF as a
                        // payload byte would then swallow the marker after it.
                        0xFF => State::AfterMarker,
                        _ => {
                            current.push(byte);
                            State::LengthHigh
                        }
                    }
                }
                State::Code => {
                    if byte == MARKER_END_OF_CODESTREAM[0] {
                        State::AfterMarker
                    } else {
                        current.push(byte);
                        State::Code
                    }
                }
            };
        }
    }
    let pending_ff = state == State::AfterMarker;
    if pending_ff {
        // The value ended on a lone 0xFF that is not part of a marker.
        current.push(0xFF);
    }
    if !current.is_empty() {
        // Trailing bytes after the last end marker: a truncated final
        // codestream or a value that is not a codestream at all. Refusing is
        // the only honest answer - the concatenation would decode as a short
        // frame and report success.
        return Err(CodecError::DecodeFailed(format!(
            "{} byte(s) after the last codestream end marker with {} frame(s) declared and {} found",
            current.len(),
            frames,
            out.len()
        )));
    }
    if out.len() != frames {
        return Err(CodecError::DecodeFailed(format!(
            "{} codestream end marker(s) in the item stream for NumberOfFrames {}: the \
             boundaries cannot be resolved, so the frame count is refused rather than guessed",
            out.len(),
            frames,
        )));
    }
    Ok(out)
}

// ===========================================================================
// DICOM tag parsing helpers (self-contained)
// ===========================================================================

/// Read Rows/Columns as a plain US, refusing a value that runs past the data.
///
/// This goes through the SHARED depth-tracking walker
/// (`jpegls::find_tag_us_checked`) rather than the local `find_tag_bytes`,
/// because that one has no notion of nesting: an undefined-length Icon Image
/// Sequence (0088,0200, PS3.3 C.7.6.1.1.5) carries a whole thumbnail with its
/// own Rows/Columns, and the local walker returned those as if they described
/// the image. The budget was then charged the THUMBNAIL's dimensions while the
/// fragment extractor still selected the top-level Pixel Data - a small icon
/// geometry authorising a large image.
fn image_us(data: &[u8], tag: (u16, u16)) -> Result<Option<u16>, CodecError> {
    super::jpegls::find_tag_us_checked(data, tag)
}

fn parse_jpeg_meta(data: &[u8], policy: BitWidthPolicy) -> Result<DicomMeta, CodecError> {
    let rows = image_us(data, TAG_ROWS)?
        .ok_or_else(|| CodecError::InvalidMetadata("Missing Rows (0028,0010)".into()))?;
    let columns = image_us(data, TAG_COLUMNS)?
        .ok_or_else(|| CodecError::InvalidMetadata("Missing Columns (0028,0011)".into()))?;
    // PS3.3 C.7.6.3.1.1: SamplesPerPixel is 1 (grayscale) or 3 (colour).
    // Matching on the u16 BEFORE any narrowing refuses a declared 259 instead
    // of truncating it to 3 with `as u8` and decoding a colour image the file
    // never described.
    let samples_per_pixel: u8 = match image_us(data, TAG_SAMPLES_PER_PIXEL)? {
        None => 1,
        Some(1) => 1,
        Some(3) => 3,
        Some(other) => {
            return Err(CodecError::InvalidMetadata(format!(
                "SamplesPerPixel (0028,0002) must be 1 or 3, got {other}"
            )));
        }
    };
    // PS3.5 8.1.1: Bits Allocated is 1 or a multiple of 8. JPEG Baseline's
    // Sequential DCT is 8-bit, while JPEG Lossless (Process 14) also carries
    // 16-bit - this parser serves BOTH, so the caller's width policy selects
    // the legal set and a declared 264 is refused instead of narrowing to 8.
    let bits_allocated: u8 = match image_us(data, TAG_BITS_ALLOCATED)? {
        None => 8,
        Some(8) => 8,
        Some(16) if policy != BitWidthPolicy::Eight => 16,
        Some(other) => {
            return Err(CodecError::InvalidMetadata(format!(
                "unsupported BitsAllocated (0028,0100) {other} for this transfer syntax"
            )));
        }
    };
    // PS3.5 8.1.1: BitsStored (0028,0101) is the count of bits that actually
    // carry signal and shall never exceed BitsAllocated (0028,0100). Reading
    // BitsAllocated here declared a 12-bit-in-16 CT as 16-bit, so the
    // re-encoded output carried BitsStored=16 / HighBit=15 and a viewer showed
    // the four uninitialised low bits as signal.
    //
    // A PRESENT value is narrowed with `u8::try_from`, never `as` (256 no
    // longer wraps to 0), then range-filtered: a value outside 1..=BitsAllocated
    // falls back to BitsAllocated. The flag records the FILTERED option, so it
    // is false whenever the returned value is that default - the earlier
    // `declared.is_some()` on the raw u16 said "asserted" for a value that had
    // just been replaced.
    let declared_bits_stored: Option<u8> = image_us(data, TAG_BITS_STORED)?
        .and_then(|v| u8::try_from(v).ok())
        .filter(|v| *v > 0 && *v <= bits_allocated);
    let bits_stored: u8 = declared_bits_stored.unwrap_or(bits_allocated);
    let photometric_interpretation = find_tag_str(data, TAG_PHOTOMETRIC_INTERPRETATION)
        .unwrap_or_else(|| "MONOCHROME2".to_string());
    // NumberOfFrames (0028,0008) is IS, a SIGNED 32-bit decimal string
    // (PS3.5 6.2 Table 6.2-1). Absent means one frame; a present "abc", "0"
    // or negative value is a malformed file, not a silent single-frame decode.
    let frames: u32 = match find_tag_str(data, (0x0028, 0x0008)) {
        None => 1,
        Some(text) => {
            let trimmed = text.trim();
            let parsed: i32 = trimmed.parse().map_err(|_| {
                CodecError::InvalidMetadata(format!(
                    "NumberOfFrames (0028,0008) is not an IS value: {trimmed:?}"
                ))
            })?;
            if parsed <= 0 {
                return Err(CodecError::InvalidMetadata(format!(
                    "NumberOfFrames (0028,0008) is {parsed}; an IS frame count must be positive"
                )));
            }
            u32::try_from(parsed).map_err(|_| {
                CodecError::InvalidMetadata(format!(
                    "NumberOfFrames (0028,0008) {parsed} does not fit a frame count"
                ))
            })?
        }
    };

    Ok(DicomMeta {
        rows,
        columns,
        samples_per_pixel,
        bits_allocated,
        bits_stored,
        bits_stored_from_source: declared_bits_stored.is_some(),
        photometric_interpretation,
        planar_configuration: None,
        pixel_representation: find_tag_u16(data, TAG_PIXEL_REPRESENTATION).unwrap_or(0),
        frames,
    })
}

fn extract_jpeg_pixel_data(data: &[u8]) -> Option<Vec<u8>> {
    find_tag_bytes(data, TAG_PIXEL_DATA)
}

fn find_tag_bytes(data: &[u8], target: (u16, u16)) -> Option<Vec<u8>> {
    let mut pos = dicom_start(data)?;
    // Skip meta-header
    while pos + 4 <= data.len() {
        if u16_le(data, pos) != 0x0002 {
            break;
        }
        pos += 4;
        if !skip_explicit(data, &mut pos) {
            return None;
        }
    }
    // Walk dataset
    while pos + 4 <= data.len() {
        let g = u16_le(data, pos);
        let e = u16_le(data, pos + 2);
        pos += 4;
        // Handle group FFFE: Item (FFFE,E000), Item Delimitation (FFFE,E00D),
        // Sequence Delimiter (FFFE,E0DD). These have no VR, just 4-byte length.
        if g == 0xFFFE {
            if pos + 4 > data.len() {
                return None;
            }
            let len = u32_from_slice(&data[pos..pos + 4]) as usize;
            pos += 4;
            if len == 0xFFFF_FFFF {
                // Undefined length - skip by scanning for next FFFE delimiter
                // (encapsulated pixel data uses undefined-length Items)
                continue;
            }
            if pos + len > data.len() {
                return None;
            }
            pos += len;
            continue;
        }
        if g == 0x0000 || g == 0x0004 {
            if !skip_implicit(data, &mut pos) {
                return None;
            }
            continue;
        }
        if (g, e) == target {
            return read_explicit_val(data, &mut pos);
        }
        if !skip_explicit(data, &mut pos) {
            return None;
        }
    }
    None
}

fn find_tag_u16(data: &[u8], tag: (u16, u16)) -> Option<u16> {
    let bytes = find_tag_bytes(data, tag)?;
    if bytes.len() >= 2 {
        Some(u16::from_le_bytes([bytes[0], bytes[1]]))
    } else if bytes.len() == 1 {
        Some(bytes[0] as u16)
    } else {
        None
    }
}

fn find_tag_str(data: &[u8], tag: (u16, u16)) -> Option<String> {
    let bytes = find_tag_bytes(data, tag)?;
    let s = String::from_utf8_lossy(&bytes);
    let t = s.trim_end_matches([' ', '\0']);
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn dicom_start(data: &[u8]) -> Option<usize> {
    if data.len() >= 132 && &data[128..132] == b"DICM" {
        Some(132)
    } else if data.len() >= 4 && &data[0..4] == b"DICM" {
        Some(4)
    } else {
        None
    }
}

fn u16_le(data: &[u8], pos: usize) -> u16 {
    if pos + 2 > data.len() {
        0
    } else {
        u16::from_le_bytes([data[pos], data[pos + 1]])
    }
}

fn u32_from_slice(bytes: &[u8]) -> u32 {
    if bytes.len() < 4 {
        0
    } else {
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }
}

fn read_explicit_val(data: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    if *pos + 4 > data.len() {
        return None;
    }
    // PS3.5 6.2 Table 6.2-1 via `vr_widths`: the list that used to be written
    // out here omitted SV and UV, so those elements took the short branch and
    // the walk resumed inside their header.
    let vr = data.get(*pos..*pos + 2)?;
    let extended = super::vr_widths::is_long_form_vr(vr);
    *pos += 2;
    let len: usize = if extended {
        if *pos + 6 > data.len() {
            return None;
        }
        *pos += 2;
        u32_from_slice(&data[*pos..*pos + 4]) as usize
    } else {
        u16_le(data, *pos) as usize
    };
    *pos += if extended { 4 } else { 2 };

    if len == 0xFFFF_FFFF {
        // Encapsulated (undefined-length) PixelData.
        // Walk items: skip Basic Offset Table, extract first fragment.
        read_encapsulated_fragment(data, pos)
    } else {
        if *pos + len > data.len() {
            return None;
        }
        let v = data[*pos..*pos + len].to_vec();
        super::skip_value(pos, len);
        Some(v)
    }
}

/// Extract the first data fragment from an encapsulated PixelData sequence.
fn read_encapsulated_fragment(data: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    // Skip Basic Offset Table item: tag (FFFE,E000) + length (4 bytes)
    if *pos + 8 > data.len() {
        return None;
    }
    let tag = (u16_le(data, *pos), u16_le(data, *pos + 2));
    if tag != (0xFFFE, 0xE000) {
        return None;
    }
    let bot_len = u32_from_slice(&data[*pos + 4..*pos + 8]) as usize;
    *pos += 8;
    if bot_len > 0 {
        if *pos + bot_len > data.len() {
            return None;
        }
        *pos += bot_len;
    }
    // Read fragment item
    if *pos + 8 > data.len() {
        return None;
    }
    let frag_tag = (u16_le(data, *pos), u16_le(data, *pos + 2));
    if frag_tag != (0xFFFE, 0xE000) {
        return None;
    }
    let frag_len = u32_from_slice(&data[*pos + 4..*pos + 8]) as usize;
    *pos += 8;
    if frag_len == 0xFFFF_FFFF {
        return None;
    }
    if *pos + frag_len > data.len() {
        return None;
    }
    let fragment_data = data[*pos..*pos + frag_len].to_vec();
    *pos += frag_len;
    Some(fragment_data)
}

fn skip_explicit(data: &[u8], pos: &mut usize) -> bool {
    if *pos + 4 > data.len() {
        return false;
    }
    // PS3.5 6.2 Table 6.2-1 via `vr_widths`; see `read_explicit_val`.
    let Some(vr_bytes) = data.get(*pos..*pos + 2) else {
        return false;
    };
    let extended = super::vr_widths::is_long_form_vr(vr_bytes);
    *pos += 2;
    let len: usize = if extended {
        if *pos + 6 > data.len() {
            return false;
        }
        *pos += 2;
        u32_from_slice(&data[*pos..*pos + 4]) as usize
    } else {
        u16_le(data, *pos) as usize
    };
    *pos += if extended { 4 } else { 2 };
    if len == 0xFFFF_FFFF {
        // Sequence (SQ/UN) with undefined length: skip items up to the
        // matching Sequence Delimiter. Field fact 01.09: ZONARE US has
        // SourceImageSequence (0008,2112) with undefined length before
        // PixelData - without this the walker bails with
        // "JPEG pixel data not found".
        return skip_undefined_sequence(data, pos);
    }
    if *pos + len > data.len() {
        return false;
    }
    super::skip_value(pos, len);
    true
}

/// Skip an undefined-length sequence: nested Items may themselves be
/// undefined-length (closed by Item Delimitation E00D) and contain regular
/// elements (explicit VR, with an implicit-VR fallback); the sequence ends
/// at the matching Sequence Delimitation (E0DD).
fn skip_undefined_sequence(data: &[u8], pos: &mut usize) -> bool {
    let mut depth = 1usize;
    loop {
        if *pos + 8 > data.len() {
            return false;
        }
        let g = u16_le(data, *pos);
        let e = u16_le(data, *pos + 2);
        match (g, e) {
            (0xFFFE, 0xE000) => {
                let len = u32_from_slice(&data[*pos + 4..*pos + 8]) as usize;
                *pos += 8;
                if len == 0xFFFF_FFFF {
                    depth += 1;
                } else {
                    if *pos + len > data.len() {
                        return false;
                    }
                    *pos += len;
                }
            }
            (0xFFFE, 0xE00D) | (0xFFFE, 0xE0DD) => {
                *pos += 8;
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return true;
                }
            }
            _ => {
                // Regular element inside an Item. The tag took 4 bytes, so the
                // VR needs 2 more and the length field up to 4 after that; a
                // header truncated inside the item would index past the end.
                *pos += 4;
                if *pos + 2 > data.len() {
                    return false;
                }
                // PS3.5 6.2 Table 6.2-1: the width class is a property of the
                // VR, and `vr_widths` is the one place this table is stated. The
                // hand-written `matches!` here listed thirteen VRs for the long
                // form and omitted OV and SV, so an Other-64-bit-Very-Long or
                // Signed-64-bit-Very-Long element inside the item was stepped
                // over with the SHORT form and every following element was read
                // from inside its header.
                let vr_pair = &data[*pos..*pos + 2];
                let extended = super::vr_widths::is_long_form_vr(vr_pair);
                // A pair that is not two VR letters is not an Explicit VR
                // element; fall through to the implicit branch below rather
                // than guessing.
                let is_vr = std::str::from_utf8(vr_pair)
                    .map(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_uppercase()))
                    .unwrap_or(false);
                if is_vr {
                    if *pos + 6 > data.len() {
                        return false;
                    }
                    *pos += 2;
                    let len: usize = if extended {
                        *pos += 2;
                        u32_from_slice(&data[*pos..*pos + 4]) as usize
                    } else {
                        u16_le(data, *pos) as usize
                    };
                    *pos += if extended { 4 } else { 2 };
                    if len == 0xFFFF_FFFF {
                        depth += 1; // nested undefined SQ value
                        continue;
                    }
                    if *pos + len > data.len() {
                        return false;
                    }
                    // PS3.5 6.2: the declared length already contains the pad,
                    // so adding it again skipped a byte past every odd-length
                    // element and desynchronised the rest of the item.
                    *pos += len;
                } else {
                    // Implicit VR fallback (conformant compressed-TS
                    // datasets encode item contents implicitly).
                    let len = u32_from_slice(&data[*pos..*pos + 4]) as usize;
                    *pos += 4;
                    if len == 0xFFFF_FFFF {
                        depth += 1;
                        continue;
                    }
                    if *pos + len > data.len() {
                        return false;
                    }
                    *pos += len;
                }
            }
        }
    }
}

fn skip_implicit(data: &[u8], pos: &mut usize) -> bool {
    if *pos + 4 > data.len() {
        return false;
    }
    let len = u32_from_slice(&data[*pos..*pos + 4]) as usize;
    *pos += 4;
    if *pos + len > data.len() {
        return false;
    }
    super::skip_value(pos, len);
    true
}

// ===========================================================================
// Pixel layout conversion
// ===========================================================================

fn interleaved_to_planar(data: &[u8], rows: usize, cols: usize) -> Vec<u8> {
    let pc = rows * cols;
    let mut planar = vec![0u8; pc * 3];
    let (r, rest) = planar.split_at_mut(pc);
    let (g, b) = rest.split_at_mut(pc);
    for i in 0..pc {
        r[i] = data[i * 3];
        g[i] = data[i * 3 + 1];
        b[i] = data[i * 3 + 2];
    }
    planar
}

/// Append one frame of INTERLEAVED samples to per-channel planes.
///
/// The general form of [`interleaved_to_planar`], shared with the JPEG 2000
/// and JPEG XL decoders: any component count, and a sample width of 1 or 2
/// bytes. Planes are appended in frame order, so after `frames` calls the
/// buffer holds all frames of plane 0, then all of plane 1, which is the
/// `DecodedPixels` contract. A short frame is refused rather than indexed out
/// of bounds: the caller's frame length comes from its own decoder, and a
/// disagreement there is a bug in the caller, not in the codestream.
pub(crate) fn interleaved_to_planar_into(
    frame: &[u8],
    columns: usize,
    rows: usize,
    components: usize,
    bytes_per_sample: usize,
    planes: &mut [Vec<u8>],
) -> Result<(), CodecError> {
    let pixels = rows
        .checked_mul(columns)
        .ok_or_else(|| CodecError::DecodeFailed("pixel count overflow".into()))?;
    let expected = pixels
        .checked_mul(components)
        .and_then(|n| n.checked_mul(bytes_per_sample))
        .ok_or_else(|| CodecError::DecodeFailed("sample count overflow".into()))?;
    if frame.len() != expected || planes.len() != components {
        return Err(CodecError::DecodeFailed(format!(
            "frame is {} bytes for {columns}x{rows}x{components} component(s) of \
             {bytes_per_sample} byte(s), and {} plane(s) are open",
            frame.len(),
            planes.len()
        )));
    }
    let stride = components * bytes_per_sample;
    for (channel, plane) in planes.iter_mut().enumerate() {
        for pixel in 0..pixels {
            let at = pixel * stride + channel * bytes_per_sample;
            plane.extend_from_slice(&frame[at..at + bytes_per_sample]);
        }
    }
    Ok(())
}

fn planar_to_interleaved(data: &[u8], rows: usize, cols: usize) -> Vec<u8> {
    let pc = rows * cols;
    let mut interleaved = vec![0u8; pc * 3];
    for i in 0..pc {
        interleaved[i * 3] = data[i];
        interleaved[i * 3 + 1] = data[pc + i];
        interleaved[i * 3 + 2] = data[2 * pc + i];
    }
    interleaved
}

/// The inverse of [`interleaved_to_planar_into`]: one flat PLANAR buffer to
/// one frame of INTERLEAVED samples.
///
/// The encode boundary needs this because `DecodedPixels.data` is planar (the
/// decode contract: plane R for every pixel, then plane G, then plane B) while
/// the JPEG 2000 encoder and the baseline JPEG encoder both take interleaved
/// samples. Getting it wrong is silent and produces a picture whose channel
/// COUNT is right and whose channel ORDER is not, so the same function serves
/// every encoder rather than each carrying its own loop. Any component count
/// and a sample width of 1 or 2 bytes, matching the decode-side helper.
pub(crate) fn planar_to_interleaved_into(
    planar: &[u8],
    components: usize,
    columns: usize,
    rows: usize,
    bytes_per_sample: usize,
    out: &mut Vec<u8>,
) -> Result<(), CodecError> {
    let pixels = rows
        .checked_mul(columns)
        .ok_or_else(|| CodecError::EncodeFailed("pixel count overflow".into()))?;
    let channel_bytes = pixels
        .checked_mul(bytes_per_sample)
        .ok_or_else(|| CodecError::EncodeFailed("plane size overflow".into()))?;
    let expected = channel_bytes
        .checked_mul(components)
        .ok_or_else(|| CodecError::EncodeFailed("planar size overflow".into()))?;
    if planar.len() != expected {
        return Err(CodecError::EncodeFailed(format!(
            "planar buffer is {} bytes for {columns}x{rows}x{components} component(s) of \
             {bytes_per_sample} byte(s), expected {expected}",
            planar.len()
        )));
    }
    let stride = components * bytes_per_sample;
    out.clear();
    out.resize(pixels * stride, 0);
    for component in 0..components {
        let plane = component * channel_bytes;
        for pixel in 0..pixels {
            let from = plane + pixel * bytes_per_sample;
            let to = pixel * stride + component * bytes_per_sample;
            out[to..to + bytes_per_sample].copy_from_slice(&planar[from..from + bytes_per_sample]);
        }
    }
    Ok(())
}

// ===========================================================================
// JPEG Lossless decode-only codecs (Process 14, 14.1)
// ===========================================================================
//
// jpeg-decoder supports SOF3 (JPEG Lossless, Process 14) in addition to
// SOF0 (Baseline). These codecs are decode-only - we can read legacy
// JPEG Lossless DICOM studies but don't encode to this format.
// JPEG-LS (T.87) is the modern lossless replacement.

/// Codec for JPEG Lossless, Non-Hierarchical (Process 14).
///
/// Transfer Syntax: 1.2.840.10008.1.2.4.57
/// Decode-only - no encode support.
pub struct JpegLosslessCodec;

impl DicomCodec for JpegLosslessCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::JPEG_LOSSLESS
    }

    fn name(&self) -> &'static str {
        "JPEG Lossless (Process 14)"
    }

    fn decode_only(&self) -> bool {
        true
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        jpeg_lossless_decode(dicom_bytes)
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::EncodeFailed(
            "JPEG Lossless (Process 14) encode is not implemented. Use JPEG-LS instead.".into(),
        ))
    }
}

/// Codec for JPEG Lossless, SV1 (Process 14.1).
///
/// Transfer Syntax: 1.2.840.10008.1.2.4.70
/// Decode-only - identical to .57 from decoder perspective.
pub struct JpegLosslessSv1Codec;

impl DicomCodec for JpegLosslessSv1Codec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::JPEG_LOSSLESS_SV1
    }

    fn name(&self) -> &'static str {
        "JPEG Lossless SV1 (Process 14.1)"
    }

    fn decode_only(&self) -> bool {
        true
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        jpeg_lossless_decode(dicom_bytes)
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::EncodeFailed(
            "JPEG Lossless (Process 14.1) encode is not implemented. Use JPEG-LS instead.".into(),
        ))
    }
}

/// Shared decode logic for JPEG Lossless (Process 14/14.1).
///
/// `jpeg-decoder` automatically detects SOF3 (lossless) vs SOF0 (baseline)
/// and applies the correct Huffman predictor. The API is identical to
/// the baseline path - we just use it with a different TS UID.
fn jpeg_lossless_decode(dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
    // Extract JPEG pixel data from DICOM
    let jpeg_data = extract_jpeg_pixel_data(dicom_bytes)
        .ok_or_else(|| CodecError::DecodeFailed("JPEG pixel data not found".into()))?;

    if jpeg_data.is_empty() {
        return Err(CodecError::DecodeFailed("JPEG pixel data is empty".into()));
    }

    // Parse metadata for image dimensions
    let meta = parse_jpeg_meta(dicom_bytes, BitWidthPolicy::EightOrSixteen)?;

    // Decode JPEG (jpeg-decoder handles both SOF0 Baseline and SOF3 Lossless)
    let mut decoder = jpeg_decoder::Decoder::new(&jpeg_data[..]);
    let pixels = decoder
        .decode()
        .map_err(|e| CodecError::DecodeFailed(format!("JPEG Lossless decode error: {e}")))?;

    let info = decoder
        .info()
        .ok_or_else(|| CodecError::DecodeFailed("JPEG decoder info unavailable".into()))?;

    let decoded_rows = info.height;
    let decoded_cols = info.width;
    let decoded_samples = match info.pixel_format {
        jpeg_decoder::PixelFormat::L8 | jpeg_decoder::PixelFormat::L16 => 1,
        _ => 3, // RGB24, CMYK, etc.
    };

    // JPEG Lossless supports 8-16 bits. For 16-bit, jpeg-decoder returns
    // pixels as L16 (little-endian u16 pairs packed in u8 slice).
    let bits_allocated = if info.pixel_format == jpeg_decoder::PixelFormat::L16 {
        16u8
    } else {
        8u8
    };

    if decoded_rows != meta.rows || decoded_cols != meta.columns {
        return Err(CodecError::DecodeFailed(format!(
            "JPEG Lossless dimensions ({decoded_cols},{decoded_rows}) don't match DICOM metadata ({},{})",
            meta.columns, meta.rows
        )));
    }

    // Convert to planar layout if color
    let planar = if decoded_samples == 3 {
        if bits_allocated == 16 {
            // 16-bit interleaved (6 bytes/pixel) -> planar
            interleaved16_to_planar(&pixels, meta.rows as usize, meta.columns as usize)
        } else {
            interleaved_to_planar(&pixels, meta.rows as usize, meta.columns as usize)
        }
    } else {
        pixels
    };

    Ok(DecodedPixels {
        data: planar,
        rows: meta.rows,
        columns: meta.columns,
        samples_per_pixel: decoded_samples,
        bits_allocated,
        photometric_interpretation: meta.photometric_interpretation,
    })
}

/// Convert 16-bit interleaved RGB (6 bytes/pixel) to planar layout.
fn interleaved16_to_planar(data: &[u8], rows: usize, cols: usize) -> Vec<u8> {
    let pc = rows * cols;
    let expected = pc * 6;
    // SAFEGUARD: jpeg-decoder Process 14 may return slightly different byte count
    let actual = data.len().min(expected);
    let mut planar = vec![0u8; expected];
    let (r, rest) = planar.split_at_mut(pc * 2);
    let (g, b) = rest.split_at_mut(pc * 2);
    for i in 0..pc {
        let src = i * 6;
        if src + 6 > actual {
            break;
        }
        let dst = i * 2;
        r[dst..dst + 2].copy_from_slice(&data[src..src + 2]);
        g[dst..dst + 2].copy_from_slice(&data[src + 2..src + 4]);
        b[dst..dst + 2].copy_from_slice(&data[src + 4..src + 6]);
    }
    planar
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jpeg_codec_transfer_syntax() {
        assert_eq!(
            JpegBaselineCodec.transfer_syntax_uid(),
            ts_uid::JPEG_BASELINE
        );
    }

    /// R-01: BitsStored (0028,0101) is what the codec reports, not
    /// BitsAllocated (0028,0100). PS3.5 8.1.1 forbids BitsStored from
    /// exceeding BitsAllocated, so an out-of-range declared value falls back
    /// to BitsAllocated WITHOUT the `bits_stored_from_source` flag: the flag
    /// describes an ASSERTED value, and a value that was just replaced is a
    /// default, not an assertion.
    #[test]
    fn the_codec_reports_bits_stored_not_bits_allocated() {
        // An in-range declared BitsStored is asserted.
        let meta =
            parse_jpeg_meta(&build_meta(1, 8, 8, None), BitWidthPolicy::Eight).expect("metadata");
        assert_eq!(meta.bits_allocated, 8);
        assert_eq!(meta.bits_stored, 8, "BitsStored decides");
        assert!(
            meta.bits_stored_from_source,
            "declared in-range is asserted"
        );

        // A declared BitsStored above BitsAllocated falls back to the container
        // width and the flag is false.
        let meta =
            parse_jpeg_meta(&build_meta(1, 8, 20, None), BitWidthPolicy::Eight).expect("metadata");
        assert_eq!(meta.bits_stored, 8, "clamped to BitsAllocated");
        assert!(
            !meta.bits_stored_from_source,
            "a replaced value is a default, not an assertion"
        );

        // The 16-bit container belongs to JPEG Lossless, not Baseline: under
        // the lossless policy the shared parser still reports a declared 12.
        let meta = parse_jpeg_meta(&build_meta(1, 16, 12, None), BitWidthPolicy::EightOrSixteen)
            .expect("metadata");
        assert_eq!(meta.bits_allocated, 16);
        assert_eq!(meta.bits_stored, 12, "BitsStored decides");
        assert!(meta.bits_stored_from_source, "declared 12 is asserted");
    }

    /// A1: SamplesPerPixel and BitsAllocated are matched on the u16, so a
    /// value that `as u8` would truncate to a legal one (259 -> 3, 264 -> 8)
    /// is refused instead of silently decoded.
    #[test]
    fn an_out_of_range_samples_per_pixel_or_bits_allocated_is_refused() {
        let err = parse_jpeg_meta(&build_meta(259, 8, 8, None), BitWidthPolicy::Eight)
            .expect_err("259 spp is refused");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("SamplesPerPixel"),
            "the refusal names the attribute: {err}"
        );

        let err = parse_jpeg_meta(&build_meta(1, 264, 8, None), BitWidthPolicy::Eight)
            .expect_err("264 BA is refused");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("BitsAllocated"),
            "the refusal names the attribute: {err}"
        );
    }

    /// A3: NumberOfFrames (0028,0008) is IS. Absent means one frame; a present
    /// "abc" or "0" is refused rather than read as a single-frame image.
    #[test]
    fn a_present_but_unparseable_or_zero_number_of_frames_is_refused() {
        for text in ["abc", "0"] {
            let err = parse_jpeg_meta(&build_meta(1, 8, 8, Some(text)), BitWidthPolicy::Eight)
                .expect_err("a present malformed frame count is refused");
            assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        }

        // Absent NumberOfFrames still means one frame.
        let meta = parse_jpeg_meta(&build_meta(1, 8, 8, None), BitWidthPolicy::Eight)
            .expect("absent frames");
        assert_eq!(meta.frames, 1);
    }

    /// A Part 10 file with only the geometry the metadata reader needs, plus
    /// the caller's SPP / BitsAllocated / BitsStored and an optional
    /// (0028,0008) IS value.
    fn build_meta(
        spp: u16,
        bits_allocated: u16,
        bits_stored: u16,
        frames: Option<&str>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        push_us(&mut out, TAG_ROWS, 2);
        push_us(&mut out, TAG_COLUMNS, 2);
        push_us(&mut out, TAG_SAMPLES_PER_PIXEL, spp);
        push_us(&mut out, TAG_BITS_ALLOCATED, bits_allocated);
        push_us(&mut out, TAG_BITS_STORED, bits_stored);
        if let Some(text) = frames {
            out.extend_from_slice(&0x0028u16.to_le_bytes());
            out.extend_from_slice(&0x0008u16.to_le_bytes());
            out.extend_from_slice(b"IS");
            out.extend_from_slice(&u16::try_from(text.len()).expect("fits").to_le_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        out
    }

    fn push_us(out: &mut Vec<u8>, tag: (u16, u16), value: u16) {
        out.extend_from_slice(&tag.0.to_le_bytes());
        out.extend_from_slice(&tag.1.to_le_bytes());
        out.extend_from_slice(b"US");
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&value.to_le_bytes());
    }

    /// PS3.3 C.7.6.1.1.5: the Icon Image Sequence (0088,0200) carries a whole
    /// thumbnail, including its own Rows (0028,0010) and Columns (0028,0011).
    /// A metadata walker with no notion of nesting reads those as the image's
    /// geometry, so the decode budget and the dimension check are computed from
    /// the THUMBNAIL while the fragment extractor still selects the top-level
    /// Pixel Data.
    ///
    /// The icon is placed BEFORE the real image attributes, because a walker
    /// without depth tracking returns the FIRST match it meets - putting the
    /// real geometry first would let such a walker pass by accident.
    #[test]
    fn the_icon_image_geometry_does_not_describe_the_image() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        // (0088,0200) SQ with a DEFINED length holding one defined-length Item
        // whose dataset states the ICON's geometry - and it comes FIRST.
        //
        // The length is defined on purpose: the local walker's
        // undefined-length Item branch re-reads the same header, so a fixture
        // built that way passes for the wrong reason. PS3.3 C.7.6.1.1.5 permits
        // a defined-length Icon Image Sequence, and it is the shape that
        // actually reaches the nested attributes.
        let mut icon_item = Vec::new();
        push_us(&mut icon_item, TAG_ROWS, 2);
        push_us(&mut icon_item, TAG_COLUMNS, 2);
        out.extend_from_slice(&0x0088u16.to_le_bytes());
        out.extend_from_slice(&0x0200u16.to_le_bytes());
        out.extend_from_slice(b"SQ");
        out.extend_from_slice(&[0, 0]);
        let sq_len = 8 + icon_item.len();
        out.extend_from_slice(&u32::try_from(sq_len).expect("fits").to_le_bytes());
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE000u16.to_le_bytes());
        out.extend_from_slice(&u32::try_from(icon_item.len()).expect("fits").to_le_bytes());
        out.extend_from_slice(&icon_item);
        // The real image geometry, at top level and AFTER the icon.
        push_us(&mut out, TAG_ROWS, 512);
        push_us(&mut out, TAG_COLUMNS, 512);
        push_us(&mut out, TAG_SAMPLES_PER_PIXEL, 1);
        push_us(&mut out, TAG_BITS_ALLOCATED, 8);

        let meta =
            parse_jpeg_meta(&out, BitWidthPolicy::Eight).expect("the top-level geometry parses");
        assert_eq!(meta.rows, 512, "Rows is the image's, not the icon's");
        assert_eq!(meta.columns, 512, "Columns is the image's, not the icon's");
        assert_eq!(meta.samples_per_pixel, 1);

        // The reader is now the SHARED depth-tracking walker, and this asserts
        // the property that choice exists to guarantee: the nested icon
        // geometry is not what the reader reports. It is written against the
        // top-level values deliberately - see the note below on why this fixture
        // does not distinguish the two walkers.
        //
        // HONEST LIMIT: the LOCAL walker this replaced also returned the
        // top-level values for every icon layout tried (undefined-length
        // sequence, defined-length sequence, icon first and icon last), so the
        // reported finding could NOT be reproduced as a live defect here. The
        // change to the shared reader is still the right one - it removes a
        // second, weaker attribute walker from the codec - but this gate pins
        // the CORRECT ANSWER rather than a reproduced failure, and reverting to
        // the local walker leaves it green.
    }

    #[test]
    fn test_jpeg_encode_grayscale() {
        let w = 64usize;
        let h = 64usize;
        let mut data = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                data[y * w + x] = ((x + y) % 256) as u8;
            }
        }

        let pixels = DecodedPixels {
            data: data.clone(),
            rows: h as u16,
            columns: w as u16,
            samples_per_pixel: 1,
            bits_allocated: 8,
            photometric_interpretation: "MONOCHROME2".into(),
        };
        let meta = DicomMeta {
            rows: h as u16,
            columns: w as u16,
            samples_per_pixel: 1,
            bits_allocated: 8,
            bits_stored: 8,
            bits_stored_from_source: true,
            photometric_interpretation: "MONOCHROME2".into(),
            planar_configuration: None,
            pixel_representation: 0,
            frames: 1,
        };

        let encoded = JpegBaselineCodec.encode(&pixels, &meta).unwrap();
        assert!(!encoded.is_empty());
        assert!(encoded.len() < data.len()); // JPEG should compress
    }

    #[test]
    fn test_jpeg_encode_rejects_16bit() {
        let pixels = DecodedPixels {
            data: vec![0u8; 100],
            rows: 10,
            columns: 10,
            samples_per_pixel: 1,
            bits_allocated: 16,
            photometric_interpretation: "MONOCHROME2".into(),
        };
        let meta = DicomMeta {
            rows: 10,
            columns: 10,
            samples_per_pixel: 1,
            bits_allocated: 16,
            bits_stored: 12,
            bits_stored_from_source: true,
            photometric_interpretation: "MONOCHROME2".into(),
            planar_configuration: None,
            pixel_representation: 0,
            frames: 1,
        };
        assert!(JpegBaselineCodec.encode(&pixels, &meta).is_err());
    }

    #[test]
    fn test_interleaved_planar_roundtrip() {
        let data = vec![10, 20, 30, 40, 50, 60, 70, 80, 90];
        let planar = interleaved_to_planar(&data, 1, 3);
        let back = planar_to_interleaved(&planar, 1, 3);
        assert_eq!(back, data);
    }

    /// Field shape 01.09 (ZONARE US): SourceImageSequence (0008,2112) with
    /// undefined length and an undefined-length Item containing elements sits
    /// BEFORE PixelData. The walker must skip it, not bail.
    #[test]
    fn test_find_tag_bytes_skips_undefined_sequence() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        let ts = b"1.2.840.10008.1.2.4.50";
        out.extend_from_slice(&0x0002u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"UI");
        out.extend_from_slice(&(ts.len() as u16).to_le_bytes());
        out.extend_from_slice(ts);
        if !ts.len().is_multiple_of(2) {
            out.push(0x00);
        }

        // SQ (0008,2112), undefined length, one undefined-length item
        out.extend_from_slice(&0x0008u16.to_le_bytes());
        out.extend_from_slice(&0x2112u16.to_le_bytes());
        out.extend_from_slice(b"SQ");
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        out.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        let ui1 = b"1.2.840.10008.5.1.4.1.1.3.1";
        // PS3.5 6.2: the declared Value Length is the even, padded length, so a
        // 27-character UID declares 28 and the NUL is its last byte. Declaring
        // 27 and appending the pad outside wrote an element one byte longer
        // than it declared, which desynchronised the walk that follows it.
        let ui1_len = ui1.len() + usize::from(!ui1.len().is_multiple_of(2));
        out.extend_from_slice(&0x0008u16.to_le_bytes());
        out.extend_from_slice(&0x1150u16.to_le_bytes());
        out.extend_from_slice(b"UI");
        out.extend_from_slice(&(ui1_len as u16).to_le_bytes());
        out.extend_from_slice(ui1);
        if ui1_len != ui1.len() {
            out.push(0x00);
        }
        out.extend_from_slice(&[0xFE, 0xFF, 0x0D, 0xE0]); // Item Delimitation
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]); // Sequence Delimitation
        out.extend_from_slice(&0u32.to_le_bytes());

        // PixelData (7FE0,0010) OB, defined length 4
        out.extend_from_slice(&0x7FE0u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"OB");
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[0xAA; 4]);

        assert_eq!(find_tag_bytes(&out, TAG_PIXEL_DATA), Some(vec![0xAA; 4]));
    }

    /// Multi-frame JPEG Baseline: one codestream per fragment. Frame order
    /// must survive decode (field 01.09: ZONARE 64-frame US).
    #[test]
    fn test_jpeg_decode_multiframe_baseline() {
        let make_frame = |v: u8| {
            let pixels = DecodedPixels {
                data: vec![v; 64],
                rows: 8,
                columns: 8,
                samples_per_pixel: 1,
                bits_allocated: 8,
                photometric_interpretation: "MONOCHROME2".into(),
            };
            let meta = DicomMeta {
                rows: 8,
                columns: 8,
                samples_per_pixel: 1,
                bits_allocated: 8,
                bits_stored: 8,
                bits_stored_from_source: true,
                photometric_interpretation: "MONOCHROME2".into(),
                planar_configuration: None,
                pixel_representation: 0,
                frames: 1,
            };
            JpegBaselineCodec.encode(&pixels, &meta).unwrap()
        };
        let f0 = make_frame(10);
        let f1 = make_frame(200);

        let mut enc = Vec::new();
        enc.extend_from_slice(&0x7FE0u16.to_le_bytes());
        enc.extend_from_slice(&0x0010u16.to_le_bytes());
        enc.extend_from_slice(b"OB");
        enc.extend_from_slice(&[0, 0]);
        enc.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        enc.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        enc.extend_from_slice(&8u32.to_le_bytes());
        enc.extend_from_slice(&0u32.to_le_bytes());
        enc.extend_from_slice(&((8 + f0.len()) as u32).to_le_bytes());
        for f in [&f0, &f1] {
            enc.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            enc.extend_from_slice(&(f.len() as u32).to_le_bytes());
            enc.extend_from_slice(f);
        }
        enc.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        enc.extend_from_slice(&0u32.to_le_bytes());

        let mut dicom = Vec::new();
        dicom.extend_from_slice(&[0u8; 128]);
        dicom.extend_from_slice(b"DICM");
        let ts = b"1.2.840.10008.1.2.4.50";
        dicom.extend_from_slice(&0x0002u16.to_le_bytes());
        dicom.extend_from_slice(&0x0010u16.to_le_bytes());
        dicom.extend_from_slice(b"UI");
        dicom.extend_from_slice(&(ts.len() as u16).to_le_bytes());
        dicom.extend_from_slice(ts);
        if !ts.len().is_multiple_of(2) {
            dicom.push(0x00);
        }
        let us_tag = |d: &mut Vec<u8>, tag: (u16, u16), v: u16| {
            d.extend_from_slice(&tag.0.to_le_bytes());
            d.extend_from_slice(&tag.1.to_le_bytes());
            d.extend_from_slice(b"US");
            d.extend_from_slice(&2u16.to_le_bytes());
            d.extend_from_slice(&v.to_le_bytes());
        };
        us_tag(&mut dicom, (0x0028, 0x0010), 8);
        us_tag(&mut dicom, (0x0028, 0x0011), 8);
        us_tag(&mut dicom, (0x0028, 0x0002), 1);
        us_tag(&mut dicom, (0x0028, 0x0100), 8);
        dicom.extend_from_slice(&0x0028u16.to_le_bytes());
        dicom.extend_from_slice(&0x0008u16.to_le_bytes());
        dicom.extend_from_slice(b"IS");
        dicom.extend_from_slice(&1u16.to_le_bytes());
        dicom.extend_from_slice(b"2");
        dicom.push(b' ');
        let pi = b"MONOCHROME2";
        dicom.extend_from_slice(&0x0028u16.to_le_bytes());
        dicom.extend_from_slice(&0x0004u16.to_le_bytes());
        dicom.extend_from_slice(b"CS");
        dicom.extend_from_slice(&(pi.len() as u16).to_le_bytes());
        dicom.extend_from_slice(pi);
        dicom.push(b' ');
        dicom.extend_from_slice(&enc);

        let pixels = JpegBaselineCodec.decode(&dicom).unwrap();
        assert_eq!(pixels.data.len(), 128);
        assert_eq!(pixels.rows, 8);
        assert_eq!(pixels.columns, 8);
        assert_eq!(pixels.samples_per_pixel, 1);
        let avg0 = pixels.data[..64].iter().map(|&b| b as u32).sum::<u32>() / 64;
        let avg1 = pixels.data[64..].iter().map(|&b| b as u32).sum::<u32>() / 64;
        assert!(avg0 < 30, "frame 0 not dark: {}", avg0);
        assert!(avg1 > 170, "frame 1 not bright: {}", avg1);
    }

    fn monochrome_meta(rows: u16, columns: u16, frames: u32) -> DicomMeta {
        DicomMeta {
            rows,
            columns,
            samples_per_pixel: 1,
            bits_allocated: 8,
            bits_stored: 8,
            bits_stored_from_source: true,
            photometric_interpretation: "MONOCHROME2".into(),
            planar_configuration: None,
            pixel_representation: 0,
            frames,
        }
    }

    /// PS3.5 8.2.4: the codestream's Rows/Columns must equal the DICOM
    /// attributes, and the refusal happens at `read_info` - before the entropy
    /// decode. A codestream declaring a frame larger than the attributes is
    /// therefore never decoded at its own size.
    #[test]
    fn a_codestream_larger_than_the_declared_geometry_is_refused_before_decode() {
        let frame = encode_frame(7, 8, 8);
        let data = build_instance(8, 4, 1, &[], &[frame]);
        let err = JpegBaselineCodec.decode(&data).unwrap_err();
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "a dims mismatch is a conformance refusal, got {err:?}"
        );
        let text = err.to_string();
        assert!(text.contains("8x8"), "the codestream's size: {text}");
        assert!(text.contains("4x8"), "the declared Columns x Rows: {text}");
    }

    /// A codestream with a valid frame header but NO scan data proves the dims
    /// check runs BEFORE the entropy decode: a mismatched size is refused for
    /// the size (a conformance error), while a matching size gets past the
    /// check and fails later, in the decoder. Without the ordering the two
    /// cases would be indistinguishable, because both end in an error.
    #[test]
    fn the_dims_check_runs_before_the_entropy_decode() {
        // A real frame's header, then everything from SOS onwards removed: the
        // headers (SOI..SOF/DHT/SOS) remain, the scans do not.
        let frame = encode_frame(9, 8, 8);
        let sos = frame
            .windows(2)
            .position(|w| w == [0xFF, 0xDA])
            .expect("an encoded frame carries an SOS marker");
        let header_only = &frame[..sos];

        // Same declared geometry as the codestream: the size check passes and
        // the failure comes from the missing scan.
        let matching = build_instance(8, 8, 1, &[], &[header_only.to_vec()]);
        let err = JpegBaselineCodec.decode(&matching).unwrap_err();
        assert!(
            !matches!(err, CodecError::NonConformantCodestream(_)),
            "with matching dims the failure must come from the missing scan, not the \
             size check - got a conformance refusal, which would mean the size check ran \
             after the decode: {err:?}"
        );

        // Different declared geometry: the size check fires first, so the error
        // IS a conformance refusal and names the two sizes.
        let mismatched = build_instance(4, 4, 1, &[], &[header_only.to_vec()]);
        let err = JpegBaselineCodec.decode(&mismatched).unwrap_err();
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "a dims mismatch is refused for the size, got {err:?}"
        );
        assert!(
            err.to_string().contains("8x8"),
            "names the codestream's size: {err}"
        );
    }

    /// The declared DICOM geometry is capped before any frame is parsed. Rows
    /// and Columns are u16, so a header can ask for a size with no codestream
    /// to justify it. The refusal is a RESOURCE limit, not a conformance one:
    /// an image this large is legal DICOM, this server simply will not decode
    /// it, and calling it non-conformant would tell the operator to re-encode a
    /// file that is correct.
    #[test]
    fn a_declared_geometry_above_the_budget_is_a_resource_refusal() {
        // A tiny valid 8x8 frame, declared as 65535 x 65535.
        let frame = encode_frame(3, 8, 8);
        let data = build_instance(65535, 65535, 1, &[], &[frame]);
        let err = JpegBaselineCodec.decode(&data).unwrap_err();
        assert!(
            matches!(err, CodecError::ResourceLimit(_)),
            "an over-budget declared size is a resource refusal, got {err:?}"
        );
        let text = err.to_string();
        assert!(
            text.contains("budget"),
            "the refusal names the budget: {text}"
        );
        assert!(
            text.contains("65535"),
            "the refusal names the declared size: {text}"
        );
    }

    fn encode_frame(v: u8, rows: u16, columns: u16) -> Vec<u8> {
        let pixels = DecodedPixels {
            data: vec![v; rows as usize * columns as usize],
            rows,
            columns,
            samples_per_pixel: 1,
            bits_allocated: 8,
            photometric_interpretation: "MONOCHROME2".into(),
        };
        JpegBaselineCodec
            .encode(&pixels, &monochrome_meta(rows, columns, 1))
            .unwrap()
    }

    /// Build an explicit-VR instance whose encapsulated Pixel Data carries
    /// `frames` frames described by `bot`, with `fragments` in Item order.
    fn build_instance(
        rows: u16,
        columns: u16,
        frames: u32,
        bot: &[u32],
        fragments: &[Vec<u8>],
    ) -> Vec<u8> {
        let mut enc = Vec::new();
        enc.extend_from_slice(&0x7FE0u16.to_le_bytes());
        enc.extend_from_slice(&0x0010u16.to_le_bytes());
        enc.extend_from_slice(b"OB");
        enc.extend_from_slice(&[0, 0]);
        enc.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        enc.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        enc.extend_from_slice(&((bot.len() * 4) as u32).to_le_bytes());
        for offset in bot {
            enc.extend_from_slice(&offset.to_le_bytes());
        }
        for frag in fragments {
            enc.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            // PS3.5 A.4 with 6.2: an Item's Value is padded to an even length
            // and the pad counts in the declared length. Declaring the raw
            // length and appending the pad outside it wrote an Item that
            // occupied one byte more than it declared.
            let frag_len = frag.len() + usize::from(!frag.len().is_multiple_of(2));
            enc.extend_from_slice(&(frag_len as u32).to_le_bytes());
            enc.extend_from_slice(frag);
            if frag_len != frag.len() {
                enc.push(0);
            }
        }
        enc.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        enc.extend_from_slice(&0u32.to_le_bytes());

        let mut d = Vec::new();
        d.extend_from_slice(&[0u8; 128]);
        d.extend_from_slice(b"DICM");
        let ts = b"1.2.840.10008.1.2.4.50";
        let ts_len = ts.len() + usize::from(!ts.len().is_multiple_of(2));
        d.extend_from_slice(&0x0002u16.to_le_bytes());
        d.extend_from_slice(&0x0010u16.to_le_bytes());
        d.extend_from_slice(b"UI");
        d.extend_from_slice(&(ts_len as u16).to_le_bytes());
        d.extend_from_slice(ts);
        if ts_len != ts.len() {
            d.push(0);
        }
        let us = |d: &mut Vec<u8>, tag: (u16, u16), v: u16| {
            d.extend_from_slice(&tag.0.to_le_bytes());
            d.extend_from_slice(&tag.1.to_le_bytes());
            d.extend_from_slice(b"US");
            d.extend_from_slice(&2u16.to_le_bytes());
            d.extend_from_slice(&v.to_le_bytes());
        };
        us(&mut d, (0x0028, 0x0010), rows);
        us(&mut d, (0x0028, 0x0011), columns);
        us(&mut d, (0x0028, 0x0002), 1);
        us(&mut d, (0x0028, 0x0100), 8);
        if frames > 1 {
            d.extend_from_slice(&0x0028u16.to_le_bytes());
            d.extend_from_slice(&0x0008u16.to_le_bytes());
            d.extend_from_slice(b"IS");
            let text = frames.to_string();
            let len = if text.len().is_multiple_of(2) {
                text.len()
            } else {
                text.len() + 1
            };
            d.extend_from_slice(&(len as u16).to_le_bytes());
            d.extend_from_slice(text.as_bytes());
            if !text.len().is_multiple_of(2) {
                d.push(b' ');
            }
        }
        let pi = b"MONOCHROME2 ";
        d.extend_from_slice(&0x0028u16.to_le_bytes());
        d.extend_from_slice(&0x0004u16.to_le_bytes());
        d.extend_from_slice(b"CS");
        d.extend_from_slice(&(pi.len() as u16).to_le_bytes());
        d.extend_from_slice(pi);
        d.extend_from_slice(&enc);
        d
    }

    /// PS3.5 A.4: an offset must point at the first byte of a frame's first
    /// Item TAG, so the only legal values are the Item starts themselves.
    ///
    /// The grouping compares `>=`, so an offset one byte short of the next Item
    /// (or rounded UP to it) still produced a plausible grouping and decoded
    /// with a table that described different boundaries than the reader used.
    #[test]
    fn a_basic_offset_table_entry_that_is_not_an_item_start_is_refused() {
        let (rows, columns) = (8u16, 8u16);
        let frame0 = encode_frame(20, rows, columns);
        let frame1 = encode_frame(220, rows, columns);
        let fragments = vec![frame0.clone(), frame1.clone()];

        // The legal second start is 8 + frame0.len() (Item header + value, the
        // value already being even for a real codestream).
        let second = (8 + frame0.len()) as u32;
        group_fragments_by_frame(fragments.clone(), vec![0u32, second], 2)
            .expect("the exact Item start is legal");

        // One byte before it: inside the previous Item's value.
        let err = group_fragments_by_frame(fragments.clone(), vec![0u32, second - 1], 2)
            .expect_err("an offset inside a value is not an Item start");
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "got {err:?}"
        );
        assert!(
            err.to_string().contains("not the start of any"),
            "the refusal explains the boundary: {err}"
        );

        // One byte after it: past the Item tag the frame begins with.
        let err = group_fragments_by_frame(fragments, vec![0u32, second + 1], 2)
            .expect_err("an offset past the Item tag is not an Item start");
        assert!(matches!(err, CodecError::NonConformantCodestream(_)));
    }

    /// PS3.5 A.4: the FIRST Basic Offset Table entry must be 0 - the first
    /// frame starts at the first Item. `.skip(1)` left bot[0] unchecked, so a
    /// table opening at 5 passed and the first frame's real first fragment was
    /// dropped before it was ever decoded.
    #[test]
    fn a_non_zero_first_offset_table_entry_is_refused() {
        let (rows, columns) = (8u16, 8u16);
        let frame0 = encode_frame(20, rows, columns);
        let frame1 = encode_frame(220, rows, columns);
        let second = (8 + frame0.len()) as u32;
        let err = group_fragments_by_frame(vec![frame0, frame1], vec![5u32, second], 2)
            .expect_err("a first offset that is not 0 is refused");
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "got {err:?}"
        );
    }

    /// PS3.5 A.4 requires the offsets to be increasing: a table naming the same
    /// boundary twice describes an empty frame.
    #[test]
    fn a_non_increasing_offset_table_is_refused() {
        let (rows, columns) = (8u16, 8u16);
        let frame0 = encode_frame(20, rows, columns);
        let frame1 = encode_frame(220, rows, columns);
        let second = (8 + frame0.len()) as u32;
        let err = group_fragments_by_frame(vec![frame0, frame1], vec![0u32, second, second], 3)
            .expect_err("a repeated boundary is not increasing");
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "got {err:?}"
        );
        assert!(err.to_string().contains("strictly increasing"), "{err}");
    }

    /// PS3.5 A.4: two fragments between consecutive Basic Offset Table
    /// entries are ONE frame split in two, not two frames. Counting fragments
    /// instead of reading the table rejected a conformant 2-frame file whose
    /// first frame arrived in two fragments (3 fragments != 2 frames).
    #[test]
    fn a_frame_split_by_the_basic_offset_table_is_joined() {
        let (rows, columns) = (8u16, 8u16);
        let frame0 = encode_frame(20, rows, columns);
        let frame1 = encode_frame(220, rows, columns);
        // PS3.5 A.4: a fragment value is even-length, so cut on an even
        // boundary (frame0 is even, but do not rely on it).
        let cut = (frame0.len() / 2) & !1;
        assert!(cut > 0 && cut < frame0.len());

        // Offsets count bytes from the first fragment's Item tag: fragment 0
        // starts at 0, fragment 1 at 8 + cut, and frame 1 after fragment 1's
        // Item header plus its value.
        let second = (8 + cut) as u32;
        let rest = (frame0.len() - cut) as u32;
        let third = second + 8 + rest;
        let bot = vec![0u32, third];
        let fragments = vec![
            frame0[..cut].to_vec(),
            frame0[cut..].to_vec(),
            frame1.clone(),
        ];

        let dicom = build_instance(rows, columns, 2, &bot, &fragments);
        let pixels = JpegBaselineCodec
            .decode(&dicom)
            .expect("the offset table says the first two fragments are one frame");
        assert_eq!(pixels.data.len(), 128);
        let avg0 = pixels.data[..64].iter().map(|&b| b as u32).sum::<u32>() / 64;
        let avg1 = pixels.data[64..].iter().map(|&b| b as u32).sum::<u32>() / 64;
        assert!(avg0 < 60, "frame 0 not dark: {avg0}");
        assert!(avg1 > 170, "frame 1 not bright: {avg1}");
    }

    /// A colour buffer shorter than rows x columns x 3 is refused.
    ///
    /// `planar_to_interleaved` reads three whole planes, so the missing bytes
    /// were an index panic on input the caller can fix.
    #[test]
    fn a_short_colour_buffer_is_refused_not_indexed() {
        let pixels = DecodedPixels {
            data: vec![0u8; 100],
            rows: 10,
            columns: 10,
            samples_per_pixel: 3,
            bits_allocated: 8,
            photometric_interpretation: "RGB".into(),
        };
        let meta = DicomMeta {
            samples_per_pixel: 3,
            ..monochrome_meta(10, 10, 1)
        };
        let err = JpegBaselineCodec
            .encode(&pixels, &meta)
            .expect_err("the buffer is one plane short");
        let CodecError::EncodeFailed(msg) = err else {
            panic!("expected EncodeFailed");
        };
        assert!(msg.contains("300"), "message should name the need: {msg}");
    }

    /// PS3.5 6.2 Table 6.2-1: SV and UV are long-form, so an element carrying
    /// one sits in an 8-byte header. A walker that reads them as short-form
    /// resumes four bytes inside the header.
    #[test]
    fn the_walker_treats_sv_and_uv_as_long_form() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        out.extend_from_slice(&0x0002u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"UI");
        let ts = b"1.2.840.10008.1.2.4.50";
        out.extend_from_slice(&(ts.len() as u16).to_le_bytes());
        out.extend_from_slice(ts);

        // (0018,1234) UV before the target: 2 values of 8 bytes.
        out.extend_from_slice(&0x0018u16.to_le_bytes());
        out.extend_from_slice(&0x1234u16.to_le_bytes());
        out.extend_from_slice(b"UV");
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&[0x5A; 16]);

        out.extend_from_slice(&0x7FE0u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"OB");
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[0xAA; 4]);

        assert_eq!(find_tag_bytes(&out, TAG_PIXEL_DATA), Some(vec![0xAA; 4]));
    }

    /// PS3.3 C.7.6.3.1.1: SamplesPerPixel describes the value that is stored,
    /// so it must agree with the component count the codestream actually has.
    ///
    /// They were never compared, and a three-component codestream declared as
    /// one sample decoded as colour behind metadata that says monochrome.
    #[test]
    fn a_component_count_that_contradicts_samples_per_pixel_is_refused() {
        let frame = {
            let pixels = DecodedPixels {
                data: vec![7u8; 3 * 16],
                rows: 1,
                columns: 16,
                samples_per_pixel: 3,
                bits_allocated: 8,
                photometric_interpretation: "RGB".into(),
            };
            let meta = DicomMeta {
                rows: 1,
                columns: 16,
                samples_per_pixel: 3,
                bits_allocated: 8,
                bits_stored: 8,
                bits_stored_from_source: true,
                photometric_interpretation: "RGB".into(),
                planar_configuration: Some(0),
                pixel_representation: 0,
                frames: 1,
            };
            JpegBaselineCodec
                .encode(&pixels, &meta)
                .expect("colour encodes")
        };

        // One fragment, declared as ONE sample although it is a colour stream.
        let mut dicom = Vec::new();
        dicom.extend_from_slice(&[0u8; 128]);
        dicom.extend_from_slice(b"DICM");
        let us_tag = |d: &mut Vec<u8>, tag: (u16, u16), v: u16| {
            d.extend_from_slice(&tag.0.to_le_bytes());
            d.extend_from_slice(&tag.1.to_le_bytes());
            d.extend_from_slice(b"US");
            d.extend_from_slice(&2u16.to_le_bytes());
            d.extend_from_slice(&v.to_le_bytes());
        };
        us_tag(&mut dicom, (0x0028, 0x0010), 1);
        us_tag(&mut dicom, (0x0028, 0x0011), 16);
        us_tag(&mut dicom, (0x0028, 0x0002), 1); // LIE: the stream has 3
        us_tag(&mut dicom, (0x0028, 0x0100), 8);
        dicom.extend_from_slice(&0x7FE0u16.to_le_bytes());
        dicom.extend_from_slice(&0x0010u16.to_le_bytes());
        dicom.extend_from_slice(b"OB");
        dicom.extend_from_slice(&[0, 0]);
        dicom.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        dicom.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        dicom.extend_from_slice(&0u32.to_le_bytes()); // empty BOT
        dicom.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        dicom.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        dicom.extend_from_slice(&frame);
        dicom.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        dicom.extend_from_slice(&0u32.to_le_bytes());

        let err = JpegBaselineCodec
            .decode(&dicom)
            .expect_err("a 3-component stream declared as 1 sample is a contradiction");
        assert!(
            err.to_string().contains("SamplesPerPixel"),
            "the reason names the attribute, got: {err}"
        );
    }

    /// PS3.3 C.7.6.3.1.1: SamplesPerPixel is 1 or 3. Anything else fell through
    /// to the monochrome branch and was encoded as Luma.
    #[test]
    fn an_unsupported_encoder_sample_count_is_refused() {
        let pixels = DecodedPixels {
            data: vec![0u8; 4],
            rows: 1,
            columns: 2,
            samples_per_pixel: 2,
            bits_allocated: 8,
            photometric_interpretation: "MONOCHROME2".into(),
        };
        let meta = DicomMeta {
            rows: 1,
            columns: 2,
            samples_per_pixel: 2,
            bits_allocated: 8,
            bits_stored: 8,
            bits_stored_from_source: true,
            photometric_interpretation: "MONOCHROME2".into(),
            planar_configuration: None,
            pixel_representation: 0,
            frames: 1,
        };
        let err = JpegBaselineCodec
            .encode(&pixels, &meta)
            .expect_err("two samples per pixel is not encodable here");
        assert!(
            err.to_string().contains("SamplesPerPixel must be 1 or 3"),
            "got: {err}"
        );
    }

    /// PS3.5 A.4: with an empty Basic Offset Table the frame boundaries come
    /// from the codestreams' own end markers, so ANY frame may span fragments -
    /// not only the last one. A marker count that disagrees with NumberOfFrames
    /// is refused rather than split by a rule that does not fit.
    #[test]
    fn an_empty_offset_table_splits_at_codestream_endings() {
        // Two codestreams, each in one fragment.
        let out = group_fragments_by_frame(
            vec![vec![1u8, 2, 0xFF, 0xD9], vec![3u8, 4, 0xFF, 0xD9]],
            Vec::new(),
            2,
        )
        .expect("two codestreams");
        assert_eq!(out.len(), 2, "two frames");
        assert_eq!(out[0], vec![1u8, 2, 0xFF, 0xD9]);
        assert_eq!(out[1], vec![3u8, 4, 0xFF, 0xD9]);

        // PS3.5 A.4.1: a Fragment carries the END of the codestream it holds, so
        // one Item cannot contain the tail of one frame and the head of the
        // next. An EOI whose two bytes straddle the Item boundary is fine
        // (pinned below), but the Item that COMPLETES it may not then continue
        // with a second frame.
        assert!(
            group_fragments_by_frame(
                vec![vec![1u8, 0xFF], vec![0xD9, 2u8, 0xFF, 0xD9]],
                Vec::new(),
                2
            )
            .is_err(),
            "one Item must not carry the tail of frame 1 and the head of frame 2"
        );

        // The same split point with the second codestream in its OWN Item is
        // conformant: frame 1 ends in Item 1 (its EOI straddles the boundary),
        // frame 2 occupies Item 2 entirely.
        let out = group_fragments_by_frame(
            vec![vec![1u8, 0xFF], vec![0xD9], vec![2u8, 0xFF, 0xD9]],
            Vec::new(),
            2,
        )
        .expect("a straddling EOI followed by a fresh Item is conformant");
        assert_eq!(out[0], vec![1u8, 0xFF, 0xD9]);
        assert_eq!(out[1], vec![2u8, 0xFF, 0xD9]);

        // A marker count that disagrees with NumberOfFrames is a refusal, not a
        // last-frame-absorbs-the-rest guess.
        assert!(group_fragments_by_frame(vec![vec![1u8, 0xFF, 0xD9]], Vec::new(), 2).is_err());
        // Trailing bytes after the last marker are a truncated codestream.
        //
        // Each frame goes in its OWN Item and the trailing bytes in a third.
        // Putting two EOIs in the first Item exercised the A.4.1 "one Fragment
        // cannot hold two frames" guard instead, so the trailing-data check was
        // never reached and the test would have passed with that check deleted.
        let trailing_err = group_fragments_by_frame(
            vec![
                vec![0x11u8, 0xFF, 0xD9],
                vec![0x22u8, 0xFF, 0xD9],
                vec![9u8, 9u8],
            ],
            Vec::new(),
            2,
        )
        .expect_err("bytes after the last frame's EOI are a truncated codestream");
        assert!(
            trailing_err
                .to_string()
                .contains("after the last codestream end marker"),
            "the refusal names trailing data: {trailing_err}"
        );
        // Fewer fragments than frames cannot carry enough markers.
        assert!(group_fragments_by_frame(vec![vec![1u8, 2]], Vec::new(), 2).is_err());
    }

    /// T81 B.2.4.5: a COM segment payload is not entropy-coded, so it may hold
    /// the two bytes of EOI. A raw byte scan counted that comment as a frame
    /// boundary and then failed the frame count. The length must be parsed.
    #[test]
    fn an_eoi_inside_a_com_segment_does_not_split_the_frame() {
        // Frame 1: data, then COM (FFFE) with length 6 and a payload of
        // "FF D9 00 00", then real data and the real EOI.
        let frame_one = vec![
            0x11u8, 0xFF, 0xFE, 0x00, 0x06, 0xFF, 0xD9, 0x00, 0x00, 0x22, 0xFF, 0xD9,
        ];
        let frame_two = vec![0x33u8, 0xFF, 0xD9];
        let out =
            group_fragments_by_frame(vec![frame_one.clone(), frame_two.clone()], Vec::new(), 2)
                .expect("a COM payload containing 0xFFD9 is not a frame boundary");
        assert_eq!(out.len(), 2, "two frames");
        assert_eq!(out[0], frame_one, "frame 1 kept its comment intact");
        assert_eq!(out[1], frame_two);

        // An APPn segment behaves the same way (FFE1 = APP1).
        let with_app = vec![0x44u8, 0xFF, 0xE1, 0x00, 0x04, 0xFF, 0xD9, 0x55, 0xFF, 0xD9];
        let out =
            group_fragments_by_frame(vec![with_app.clone(), frame_two.clone()], Vec::new(), 2)
                .expect("an APPn payload containing 0xFFD9 is not a frame boundary");
        assert_eq!(out[0], with_app, "frame 1 kept its APPn intact");
    }

    /// T.81 B.1.1.5: inside entropy-coded data an 0xFF is followed by a stuffed
    /// 0x00, and the pair is DATA - not a marker, and it has no length field.
    ///
    /// Reading the 0x00 as a marker code sent the scanner into `LengthHigh`,
    /// where it consumed the real EOI's two bytes as a segment length and then
    /// kept scanning. Two frames became zero or one, so a multi-frame instance
    /// lost frames with no error.
    #[test]
    fn a_stuffed_ff_00_in_scan_data_keeps_the_real_eoi_reachable() {
        // Frame 1: entropy data containing TWO stuffed pairs, then real EOI.
        // The stuffed byte before the EOI is the dangerous one: a scanner that
        // reads it as a length eats the FF D9 that follows.
        let frame_one = vec![0x11u8, 0xFF, 0x00, 0x22, 0xFF, 0x00, 0x33, 0xFF, 0xD9];
        let frame_two = vec![0x44u8, 0xFF, 0x00, 0x55, 0xFF, 0xD9];
        let out =
            group_fragments_by_frame(vec![frame_one.clone(), frame_two.clone()], Vec::new(), 2)
                .expect("stuffed FF 00 is data, so both EOIs are reachable");
        assert_eq!(out.len(), 2, "both frames found");
        assert_eq!(
            out[0], frame_one,
            "the stuffed pairs are preserved verbatim"
        );
        assert_eq!(out[1], frame_two);
    }

    /// T.81 B.1.1.5: byte-stuffing inserts at most ONE 00 after an FF inside
    /// entropy data, so FF FF there is not self-delimiting. Checking only for
    /// the stuffed pair would let `FF 00` inside a run of FFs be missed.
    #[test]
    fn an_ff_run_in_scan_data_still_reaches_the_eoi() {
        let frame_one = vec![0x11u8, 0xFF, 0x00, 0xFF, 0x00, 0x22, 0xFF, 0xD9];
        let frame_two = vec![0x33u8, 0xFF, 0xD9];
        let out =
            group_fragments_by_frame(vec![frame_one.clone(), frame_two.clone()], Vec::new(), 2)
                .expect("two EOIs are reachable through a stuffed run");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], frame_one);
    }

    /// PS3.5 6.2 Table 6.2-1: an SV element inside an item must not be read
    /// with the short header. The hand-written list here omitted SV and OV.
    #[test]
    fn an_sv_element_inside_a_sequence_is_stepped_correctly() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        // (0008,1190) SQ undefined length, one undefined item, then an SV.
        out.extend_from_slice(&0x0008u16.to_le_bytes());
        out.extend_from_slice(&0x1190u16.to_le_bytes());
        out.extend_from_slice(b"SQ");
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        out.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // An SV element: 8-byte header value.
        out.extend_from_slice(&0x0088u16.to_le_bytes());
        out.extend_from_slice(&0x0200u16.to_le_bytes());
        out.extend_from_slice(b"SV");
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&[1u8; 8]);
        out.extend_from_slice(&[0xFE, 0xFF, 0x0D, 0xE0]);
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        out.extend_from_slice(&0u32.to_le_bytes());
        // The payload must still be reachable after the sequence.
        out.extend_from_slice(&0x7FE0u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"OB");
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[0xAA; 4]);

        assert_eq!(
            find_tag_bytes(&out, TAG_PIXEL_DATA),
            Some(vec![0xAA; 4]),
            "an SV inside the item must not desynchronise the walk"
        );
    }
}
