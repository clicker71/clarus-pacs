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

use super::meta::BitWidthPolicy;
use super::{CodecError, DecodedPixels, DicomCodec, DicomMeta, ts_uid};
// The pixel-module tag constants are only referenced by the test fixtures now
// that `parse_jpeg_meta` delegates to the shared reader and the legacy
// lossless extractor is gone.
#[cfg(test)]
use super::{TAG_BITS_ALLOCATED, TAG_BITS_STORED, TAG_COLUMNS, TAG_ROWS, TAG_SAMPLES_PER_PIXEL};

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
        let fragments = super::jpegls::extract_encapsulated_fragments(dicom_bytes, usize::MAX)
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

        // P1: the colour transform is chosen from the SOURCE's Photometric
        // Interpretation, not from whatever JFIF/Adobe markers the codestream
        // happens to carry. jpeg-decoder defaults to YCbCr for the generic
        // component ids (1,2,3), so an RGB codestream without those markers
        // would be YCbCr-converted; the transform is set explicitly per frame.
        let source_pi =
            super::photometric::normalize_pi(meta.photometric_interpretation.as_bytes())
                .ok_or_else(|| {
                    CodecError::NonConformantCodestream(format!(
                        "PhotometricInterpretation {:?} is not one of the defined terms of \
                         PS3.3 Table C.7-11.4",
                        meta.photometric_interpretation
                    ))
                })?;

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
            // T.81 B.2.2 with PS3.5 Table 8.2.1-1: the syntax is SOF0 only.
            // `coding_process == DctSequential` also admits SOF1 (extended
            // sequential), which the baseline row does not define; the marker
            // itself is the only thing that tells the two apart.
            if first_sof_marker(&frag[..]) != Some(0xC0) {
                return Err(CodecError::NonConformantCodestream(
                    "JPEG Baseline: the frame's Start-of-Frame marker is not SOF0; PS3.5 \
                     Table 8.2.1-1 defines this syntax as baseline (SOF0) only"
                        .into(),
                ));
            }
            // P2: the component count is a HEADER fact, read before the
            // entropy decode. The aggregate budget above is charged on the
            // declared SamplesPerPixel, but the decoder limit admitted three
            // components unconditionally - a metadata declaration of one
            // sample with a three-component codestream decoded the colour
            // frame before the old post-decode check refused it. Classify
            // `info.pixel_format` and compare it with SamplesPerPixel NOW.
            let s = match info.pixel_format {
                jpeg_decoder::PixelFormat::L8 => 1,
                // PS3.3 C.7.6.3.1.1: DICOM has no four-component photometric
                // interpretation, and `jpeg-decoder` performs no CMYK->RGB
                // conversion, so a 4-component frame has no representation
                // here.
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
            // agree. Checked BEFORE `decode()` so a lying header never reaches
            // the entropy decoder.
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
            // P1: set the colour transform from the SOURCE PI before the
            // entropy decode. jpeg-decoder's default picks YCbCr for generic
            // component ids, which silently recolours an RGB codestream that
            // carries no JFIF/Adobe markers; the source's Photometric
            // Interpretation is authoritative. Monochrome needs no transform
            // (`compute_image` returns the single plane untouched).
            match source_pi {
                "RGB" => decoder.set_color_transform(jpeg_decoder::ColorTransform::RGB),
                "YBR_FULL_422" => decoder.set_color_transform(jpeg_decoder::ColorTransform::YCbCr),
                _ => {}
            }
            super::verify_codestream_dims(
                u32::from(info.width),
                u32::from(info.height),
                meta.columns,
                meta.rows,
            )?;
            // Second bound, with the declared geometry and component count
            // verified: the decoder refuses a buffer larger than this before it
            // allocates the interleaved output. The limit is expressed in
            // SAMPLES (components x width x height), so it uses the verified
            // count, not a flat three.
            let pixels = meta.rows as usize * meta.columns as usize;
            decoder.set_max_decoding_buffer_size(
                pixels
                    .saturating_mul(s)
                    .saturating_add(DECODE_BUFFER_SLACK_BYTES),
            );

            let frame_pixels = decoder
                .decode()
                .map_err(|e| CodecError::DecodeFailed(format!("JPEG decode error: {e}")))?;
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
    // Item. The membership loop below cannot express that: bot[0] == 8 (the
    // second fragment's start) passes a binary search, so the first entry is
    // checked explicitly here.
    if bot[0] != 0 {
        return Err(CodecError::NonConformantCodestream(format!(
            "Basic Offset Table entry 0 is {}, but PS3.5 A.4 requires the first offset to be 0 \
             (the first frame starts at the first Fragment Item)",
            bot[0]
        )));
    }
    // The grouping loop below only compares `>=`, so an offset one byte past a
    // real boundary - or rounded UP to the next Item start - still produced a
    // plausible grouping and decoded: the table was wrong and nothing said so.
    //
    // Validated here, before the loop consumes `starts`. `starts` is built by
    // accumulation and therefore sorted, so membership is a binary search
    // rather than a linear rescan per frame; entry 0 was already checked, so
    // only the remaining entries need the membership test.
    for (index, offset) in bot.iter().enumerate().skip(1) {
        if starts.binary_search(offset).is_err() {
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

/// The first Start-of-Frame marker code (0xC0..=0xCF) in a JPEG codestream.
///
/// PS3.5 Table 8.2.1-1 defines the JPEG Baseline syntax as SOF0 only.
/// `jpeg_decoder` folds SOF0 and SOF1 (extended sequential) into the one
/// `DctSequential` process, so the coding process alone cannot tell them apart;
/// the SOF marker code is the only distinction. The scan skips the
/// length-delimited segments between SOI and the frame header (APPn/COM/DQT/
/// DHT/DRI), which is exactly where a stray 0xFFC0 could otherwise appear.
fn first_sof_marker(codestream: &[u8]) -> Option<u8> {
    if codestream.get(..2) != Some(&[0xFF, 0xD8]) {
        return None;
    }
    let mut i = 2;
    while i + 2 <= codestream.len() {
        if codestream[i] != 0xFF {
            return None;
        }
        // T.81 B.1.1.2: any marker may be preceded by any number of fill bytes,
        // which are bytes assigned code 0xFF and carry NO length field. Reading
        // a fill byte as the marker code and the next two bytes as a segment
        // length advanced the scan by a bogus length and skipped a valid SOF0
        // that sat behind the fill, refusing a conformant frame.
        while i + 2 <= codestream.len() && codestream[i + 1] == 0xFF {
            i += 1;
        }
        // The stream ends in fill bytes: no marker code follows, so the frame
        // is truncated (the contract is `None`, never a panic).
        if i + 1 >= codestream.len() {
            return None;
        }
        let marker = codestream[i + 1];
        // Byte-stuffing (FF 00) and the standalone SOI/EOI markers do not
        // appear between SOI and the frame header.
        if marker == 0x00 || marker == 0xD8 || marker == 0xD9 {
            return None;
        }
        if (0xC0..=0xCF).contains(&marker)
            && marker != 0xC4 // DHT
            && marker != 0xC8 // JPG (reserved)
            && marker != 0xCC
        // DAC
        {
            // A SOF marker still carries a two-byte length (T.81 B.1.1.4), so
            // a codestream ending inside that length is not a readable frame.
            if i + 4 > codestream.len() {
                return None;
            }
            return Some(marker);
        }
        // T.81 B.1.1.4: the segment length includes its own two bytes.
        if i + 4 > codestream.len() {
            return None;
        }
        let len = u16::from_be_bytes([codestream[i + 2], codestream[i + 3]]) as usize;
        if len < 2 {
            return None;
        }
        i += 2 + len;
    }
    None
}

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
// DICOM tag parsing helpers
// ===========================================================================

/// JPEG Baseline / JPEG Lossless metadata, parsed by the SHARED reader.
///
/// `meta::parse_meta_with_policy` is the one source of truth for "tag absent
/// -> default; present but blank/unparseable -> reject; present out-of-range ->
/// reject" (BitsStored, NumberOfFrames, Photometric Interpretation). The
/// private walker this replaced drifted from it in two places: a PRESENT
/// BitsStored outside 1..=BitsAllocated was silently clamped to BitsAllocated
/// instead of being refused, and a present-blank NumberOfFrames was read as
/// absent (one frame). The caller's width policy - `Eight` for Baseline,
/// `EightOrSixteen` for Lossless - is passed straight through.
fn parse_jpeg_meta(data: &[u8], policy: BitWidthPolicy) -> Result<DicomMeta, CodecError> {
    super::meta::parse_meta_with_policy(data, policy)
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

    /// T.81 B.1.1.2: any marker may be preceded by fill bytes (0xFF), which
    /// carry no length. Reading a fill byte as the marker code and the next
    /// two bytes as a segment length skipped past a valid SOF0 and returned
    /// `None`, so a conformant frame was refused.
    #[test]
    fn a_sof0_behind_fill_bytes_is_found() {
        // SOI, two fill bytes, then a SOF0 whose length field is 8 (an empty
        // frame header: precision 8, 0x0 x 0x0, one component).
        let codestream = [
            0xFF, 0xD8, // SOI
            0xFF, 0xFF, // fill bytes (T.81 B.1.1.2)
            0xFF, 0xC0, // SOF0
            0x00, 0x08, // Lf
        ];
        assert_eq!(first_sof_marker(&codestream), Some(0xC0));
    }

    /// The fill-byte skip must not change the MARKER read: an extended
    /// sequential (SOF1) frame behind fill bytes still answers SOF1, so the
    /// caller's `!= Some(0xC0)` refusal stays in force.
    #[test]
    fn a_sof1_behind_fill_bytes_is_still_sof1() {
        let codestream = [
            0xFF, 0xD8, // SOI
            0xFF, 0xFF, 0xFF, // fill bytes
            0xFF, 0xC1, // SOF1 (extended sequential, PS3.5 Table 8.2.1-1)
            0x00, 0x08, // Lf
        ];
        assert_eq!(first_sof_marker(&codestream), Some(0xC1));
    }

    /// A stream that ends in fill bytes has no marker code to read; the scan
    /// must return `None` (truncated), never index past the slice.
    #[test]
    fn a_stream_ending_in_fill_bytes_is_truncated_not_a_panic() {
        let codestream = [
            0xFF, 0xD8, // SOI
            0xFF, 0xFF, // fill bytes, then EOF
        ];
        assert_eq!(first_sof_marker(&codestream), None);
    }

    /// End-to-end: a real encoded frame with fill bytes inserted before its
    /// SOF0 marker must decode, not be refused as "not SOF0". `jpeg-decoder`
    /// itself skips fill bytes (decoder.rs `read_marker`, B.1.1.2), so the
    /// only thing that rejected the frame was this scanner's fill handling.
    #[test]
    fn a_frame_with_fill_before_its_sof0_decodes() {
        let (rows, columns) = (8u16, 8u16);
        let frame = encode_frame(42, rows, columns);
        let sof = frame
            .windows(2)
            .position(|w| w == [0xFF, 0xC0])
            .expect("the encoded frame carries a SOF0 marker");
        let mut filled = Vec::with_capacity(frame.len() + 2);
        filled.extend_from_slice(&frame[..sof]);
        filled.extend_from_slice(&[0xFF, 0xFF]); // fill bytes before SOF0
        filled.extend_from_slice(&frame[sof..]);

        let data = build_instance(rows, columns, 1, &[], &[filled]);
        let pixels = JpegBaselineCodec
            .decode(&data)
            .expect("a conformant frame with fill bytes decodes");
        assert_eq!(pixels.data.len(), (rows as usize) * (columns as usize));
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

        // A PRESENT BitsStored above BitsAllocated is refused, not silently
        // clamped to the container width.
        let err = parse_jpeg_meta(&build_meta(1, 8, 20, None), BitWidthPolicy::Eight)
            .expect_err("out-of-range BitsStored is refused");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("BitsStored"),
            "the refusal names the attribute: {err}"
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
            crate::codec::append_explicit_le_element(&mut out, (0x0028, 0x0008), text.as_bytes());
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
        dicom.extend_from_slice(&0x0004u16.to_le_bytes());
        dicom.extend_from_slice(b"CS");
        let pi = b"MONOCHROME2";
        dicom.extend_from_slice(&(pi.len() as u16).to_le_bytes());
        dicom.extend_from_slice(pi);
        dicom.push(b' ');
        crate::codec::append_explicit_le_element(&mut dicom, (0x0028, 0x0008), b"2");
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
            crate::codec::append_explicit_le_element(
                &mut d,
                (0x0028, 0x0008),
                frames.to_string().as_bytes(),
            );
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

    /// Encode one SOF0 colour frame whose samples are the solid colour
    /// (200, 80, 40). `Ycbcr` passes the bytes through as components 1,2,3 -
    /// the "RGB samples with generic component ids and no JFIF/Adobe markers"
    /// shape the P1 finding describes - while `Rgb` converts to real YCbCr.
    fn encode_colour_frame(rows: u16, columns: u16, colour: jpeg_encoder::ColorType) -> Vec<u8> {
        let n = rows as usize * columns as usize;
        let mut data = Vec::with_capacity(n * 3);
        for _ in 0..n {
            data.extend_from_slice(&[200u8, 80, 40]);
        }
        let mut output = Vec::new();
        jpeg_encoder::Encoder::new(&mut output, 95)
            .encode(&data, columns, rows, colour)
            .expect("colour encode");
        output
    }

    /// A SOF0 header declaring three components and no Start-of-Scan segment:
    /// enough for `read_info` to report `RGB24`, and enough for the P2
    /// component check to fire before any entropy data is parsed.
    fn sofo_colour_header(rows: u16, columns: u16) -> Vec<u8> {
        let mut jpeg = vec![0xFF, 0xD8]; // SOI
        jpeg.extend_from_slice(&[0xFF, 0xC0]); // SOF0
        jpeg.extend_from_slice(&17u16.to_be_bytes()); // Lf = 8 + 3 * 3
        jpeg.push(8); // precision
        jpeg.extend_from_slice(&rows.to_be_bytes()); // Y
        jpeg.extend_from_slice(&columns.to_be_bytes()); // X
        jpeg.push(3); // Nf = 3
        for id in 1u8..=3 {
            jpeg.push(id);
            jpeg.push(0x11);
            jpeg.push(0);
        }
        jpeg
    }

    /// `build_instance` hardcodes a monochrome Image Pixel Module; the P1 test
    /// needs SamplesPerPixel 3 and a caller-chosen Photometric Interpretation.
    fn build_colour_instance(rows: u16, columns: u16, pi: &str, codestream: &[u8]) -> Vec<u8> {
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
        us(&mut d, (0x0028, 0x0002), 3);
        let mut pi_buf = pi.as_bytes().to_vec();
        if !pi_buf.len().is_multiple_of(2) {
            pi_buf.push(b' ');
        }
        d.extend_from_slice(&0x0028u16.to_le_bytes());
        d.extend_from_slice(&0x0004u16.to_le_bytes());
        d.extend_from_slice(b"CS");
        d.extend_from_slice(&(pi_buf.len() as u16).to_le_bytes());
        d.extend_from_slice(&pi_buf);
        us(&mut d, (0x0028, 0x0010), rows);
        us(&mut d, (0x0028, 0x0011), columns);
        us(&mut d, (0x0028, 0x0100), 8);
        // Encapsulated Pixel Data: empty BOT, one fragment.
        d.extend_from_slice(&0x7FE0u16.to_le_bytes());
        d.extend_from_slice(&0x0010u16.to_le_bytes());
        d.extend_from_slice(b"OB");
        d.extend_from_slice(&[0, 0]);
        d.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        d.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        d.extend_from_slice(&0u32.to_le_bytes());
        d.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        d.extend_from_slice(&(codestream.len() as u32).to_le_bytes());
        d.extend_from_slice(codestream);
        d.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        d.extend_from_slice(&0u32.to_le_bytes());
        d
    }

    /// P1: the colour transform follows the SOURCE's Photometric
    /// Interpretation. A codestream whose samples are RGB but whose component
    /// ids are the generic (1,2,3) defaults to YCbCr inside jpeg-decoder and
    /// comes back recoloured; the source says RGB, so the decode must apply no
    /// YCbCr conversion. The YCbCr transform on (200,80,40) lands far from the
    /// original, so the plane averages below are a real gate, not a tolerance
    /// that both paths satisfy.
    #[test]
    fn an_rgb_codestream_without_colour_markers_is_decoded_as_rgb() {
        let frame = encode_colour_frame(8, 8, jpeg_encoder::ColorType::Ycbcr);
        let data = build_colour_instance(8, 8, "RGB", &frame);
        let pixels = JpegBaselineCodec
            .decode(&data)
            .expect("an RGB source decodes");
        assert_eq!(pixels.samples_per_pixel, 3);
        assert_eq!(pixels.photometric_interpretation, "RGB");
        let pc = 8 * 8;
        let (r, rest) = pixels.data.split_at(pc);
        let (g, b) = rest.split_at(pc);
        let avg = |plane: &[u8]| plane.iter().map(|&v| v as u32).sum::<u32>() / plane.len() as u32;
        assert!((150..=230).contains(&avg(r)), "R stays R: {}", avg(r));
        assert!((50..=110).contains(&avg(g)), "G stays G: {}", avg(g));
        assert!((10..=70).contains(&avg(b)), "B stays B: {}", avg(b));
    }

    /// P2: a three-component codestream behind SamplesPerPixel=1 is refused
    /// from the HEADER, before the entropy decode. The header-only codestream
    /// has no scan data, so the OLD post-decode check never ran - the decode
    /// failed on the missing scan first - while the new check refuses on the
    /// component/SamplesPerPixel contradiction without touching the entropy
    /// data.
    #[test]
    fn a_colour_codestream_declared_as_one_sample_is_refused_before_decode() {
        let header_only = sofo_colour_header(8, 8);
        let data = build_instance(8, 8, 1, &[], &[header_only]);
        let err = JpegBaselineCodec.decode(&data).unwrap_err();
        assert!(matches!(err, CodecError::DecodeFailed(_)), "got {err:?}");
        assert!(
            err.to_string().contains("SamplesPerPixel"),
            "the refusal comes from the component check, before the entropy decode: {err}"
        );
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
    /// frame starts at the first Item. Every entry in the table below names a
    /// REAL Item start, so the membership loop would accept it and group the
    /// fragments into a plausible pair of frames; only the explicit bot[0] == 0
    /// check refuses it. The table opens at the second fragment's start - a
    /// legal boundary, just not the first.
    #[test]
    fn a_non_zero_first_offset_table_entry_is_refused() {
        let (rows, columns) = (8u16, 8u16);
        let frame0 = encode_frame(20, rows, columns);
        let frame1 = encode_frame(220, rows, columns);
        let frame2 = encode_frame(90, rows, columns);
        // PS3.5 A.4: an offset counts bytes from the first fragment's Item
        // tag; fragment k starts at 8 (Item header) + the padded value before
        // it. Both entries are therefore real Item starts.
        let first = (8 + frame0.len()) as u32;
        let second = first + 8 + frame1.len() as u32;
        let err = group_fragments_by_frame(vec![frame0, frame1, frame2], vec![first, second], 2)
            .expect_err("a first offset that is a real but non-zero Item start is refused");
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "got {err:?}"
        );
        assert!(
            err.to_string().contains("entry 0"),
            "the refusal must name entry 0, the first offset: {err}"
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
}
