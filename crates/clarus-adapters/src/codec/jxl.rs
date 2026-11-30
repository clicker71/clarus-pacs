// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! JPEG XL codec (ISO/IEC 18181) via `jxl-oxide`.
//!
//! Transfer Syntaxes (decode-only):
//! - 1.2.840.10008.1.2.4.110 (JPEG XL Lossless, Modular)
//! - 1.2.840.10008.1.2.4.111 (JPEG XL JPEG Recompression)
//! - 1.2.840.10008.1.2.4.112 (JPEG XL, VarDCT)
//!
//! Decode-only: no JPEG XL encoder exists in this build, so none of the three
//! is ever announced as an encode target (`decode_only` keeps them out of
//! transferCapabilities). jxl-oxide renders VarDCT, Modular and
//! JPEG-recompression codestreams through the one [`JxlImage`] entry point, so
//! the decode path below is shared verbatim and only the advertised UID
//! differs - exactly the HTJ2K/J2K split in `jpeg2000_native.rs`.
//!
//! BitsAllocated=1 (bit-packed) is not supported; such instances are refused at
//! decode. The DICOM side has no bit-packed output to put the result in:
//! [`DecodedPixels`] validates BitsAllocated 8 or 16 because every consumer -
//! the transcode pipeline, the render path and the SEG builder - reads whole
//! bytes.

#![forbid(unsafe_code)]

use jxl_oxide::{AllocTracker, JxlImage};

use super::{CodecError, DecodedPixels, DicomCodec, DicomMeta, ts_uid};

/// Budget for the buffers `JxlImage::builder().read()` opens while parsing the
/// codestream header, in bytes (256 MiB).
///
/// The header declares the image size, and jxl-oxide allocates the frame
/// grids from it - so without a bound, a 65535 x 65535 codestream makes the
/// parse allocate 4 GiB before the Rows/Columns check (which needs a parsed
/// header) can refuse it. 256 MiB covers a full 16-bit RGB 4096 x 4096 frame
/// (100 MiB of samples plus decode scratch) and refuses anything that could
/// only be a lie about the geometry: DICOM's own Rows/Columns are u16, so the
/// output is bounded separately and only this transient needs a number.
const JXL_READ_ALLOC_LIMIT_BYTES: usize = 256 * 1024 * 1024;

/// Budget for the DECODED output of one instance, in bytes (1 GiB).
///
/// The per-frame reserve is `rows * columns * samples * 2`, and Rows/Columns
/// are u16: a conformant 65535 x 65535 8-bit RGB study declares ~12 GiB of
/// output, which is far past anything this pipeline can hand to a consumer and
/// past what the decode is willing to allocate. The budget is checked from the
/// VERIFIED geometry (after the codestream dimensions agree with the metadata),
/// so it bounds real geometry rather than a metadata lie - the lie itself is
/// refused by `verify_codestream_dims`. 1 GiB holds a 16-bit RGB 8192 x 8192
/// study, well past any clinical single frame.
const JXL_OUTPUT_LIMIT_BYTES: usize = 1024 * 1024 * 1024;

/// Budget for ONE compressed fragment, in bytes (64 MiB).
///
/// `JXL_READ_ALLOC_LIMIT_BYTES` bounds the buffers jxl-oxide opens through its
/// allocation tracker, but the auxiliary metadata boxes do NOT go through that
/// tracker: a box may carry brotli-compressed XML/Exif, and jxl-oxide decodes it
/// with a plain `DecompressorWriter<Vec<u8>>` (`aux_box.rs:72`) that has no
/// output cap. A few kilobytes of brotli can therefore expand into hundreds of
/// megabytes while the geometric budgets above are still untouched, because the
/// expansion happens inside `read()` and is not output the decoder allocates on
/// its own behalf.
///
/// Bounding the COMPRESSED input is the only place the bound can be placed
/// without patching the dependency: no fragment this server accepts at 64 MiB
/// can expand past the 1 GiB output budget by a factor the process cannot
/// survive, and a real JPEG XL frame of clinical size is far under it (a
/// 4096 x 4096 16-bit RGB frame compresses to a few MB).
const JXL_MAX_FRAGMENT_BYTES: usize = 64 * 1024 * 1024;

/// Decode an encapsulated DICOM object whose fragments are JPEG XL codestreams.
///
/// PS3.5 A.4.12: "For JPEG XL encoding, each Frame shall be encoded separately
/// as a single Fragment." A multi-frame image therefore arrives as one
/// Fragment per frame, each Fragment a complete single-frame JPEG XL
/// codestream, so the frame count equals the fragment count. (JPEG 2000 is
/// the opposite: it MAY split one frame across fragments, which is why that
/// codec joins fragments - joining them here would fuse independent
/// codestreams.)
fn decode_jxl_codestream(dicom_bytes: &[u8], uid: &str) -> Result<DecodedPixels, CodecError> {
    let meta = super::jpegls::parse_jpegls_meta(dicom_bytes)?;
    let fragments = super::jpegls::extract_encapsulated_fragments(dicom_bytes)?;
    let frames = meta.frames.max(1) as usize;

    // PS3.5 A.4.12: one Fragment per Frame. The fragment count IS the frame
    // count; a mismatch means the value contradicts its own NumberOfFrames.
    if fragments.len() != frames {
        return Err(CodecError::NonConformantCodestream(format!(
            "JXL: {} fragment(s) for NumberOfFrames {}: PS3.5 A.4.12 requires one fragment per frame",
            fragments.len(),
            frames
        )));
    }

    let spp = meta.samples_per_pixel as usize;
    let rows = meta.rows as usize;
    let columns = meta.columns as usize;
    // PS3.5 8.2.15-1: Pixel Representation (0028,0103) 1 means the samples are
    // two's complement. Only the 16-bit container can carry a signed range, so
    // a signed 8-bit request is refused rather than silently written unsigned.
    let signed = meta.pixel_representation == 1;
    if signed && spp != 1 {
        return Err(CodecError::NonConformantCodestream(
            "JXL: signed samples with SamplesPerPixel > 1 are not supported by this \
             decoder's sample writers"
                .into(),
        ));
    }
    let pixels = rows
        .checked_mul(columns)
        .ok_or_else(|| CodecError::DecodeFailed("JXL dimensions overflow".into()))?;

    let mut bps: Option<usize> = None;
    let mut precision: Option<u32> = None;
    // DecodedPixels is planar, whole-image, frame-major: all frames of plane
    // R, then all frames of plane G... Each Fragment decodes into one frame's
    // planes, appended here in frame order (the jpegls layout).
    //
    // Created EMPTY on purpose. Rows/Columns are u16, so a metadata lie
    // (65535 x 65535) asks for ~4 GiB per plane in one `with_capacity` call -
    // and that call would run BEFORE the codestream dimensions are checked, so
    // no later refusal could undo it. The reserve happens once the first
    // codestream has been verified against the metadata (see below), which is
    // the allocate-after-validate rule `rle.rs` applies to its output buffer.
    let mut planes: Vec<Vec<u8>> = (0..spp).map(|_| Vec::new()).collect();

    for (frame, fragment) in fragments.iter().enumerate() {
        // The auxiliary-box expansion is not allocation-tracked (see
        // `JXL_MAX_FRAGMENT_BYTES`), so the compressed size is bounded before it
        // is handed to the parser that would expand it.
        if fragment.len() > JXL_MAX_FRAGMENT_BYTES {
            // ResourceLimit, not a conformance refusal: the file may well be
            // conformant and merely enormous.
            return Err(CodecError::ResourceLimit(format!(
                "JXL frame {frame}: fragment is {} bytes, above the {JXL_MAX_FRAGMENT_BYTES}-byte \
                 per-fragment limit",
                fragment.len()
            )));
        }
        // The header parse allocates for whatever size the codestream declares,
        // so the budget is applied to the BUILDER: `read` checks its allocation
        // tracker on every buffer it opens and fails once the cap is spent. The
        // output size itself is already bounded by the Rows/Columns check; only
        // this transient needs a bound of its own.
        let image = JxlImage::builder()
            .alloc_tracker(AllocTracker::with_limit(JXL_READ_ALLOC_LIMIT_BYTES))
            .read(fragment.as_slice())
            .map_err(|e| CodecError::DecodeFailed(format!("jxl parse: {e}")))?;

        // PS3.5 A.4.12: "each Frame shall be encoded separately as a single
        // Fragment". A fragment therefore holds EXACTLY ONE displayed frame.
        // jxl-oxide happily parses an animation and renders only the first
        // keyframe, so a fragment carrying two keyframes used to pass and have
        // its second image silently dropped - the frame count still matched
        // because the count is the FRAGMENT count. Requiring completion plus
        // exactly one displayed keyframe makes that refusal explicit.
        //
        // Keyframes, not frames: a codestream may contain internal reference
        // frames that are never displayed, and those are legal, so counting
        // `num_loaded_frames` would reject conformant streams.
        if !image.is_loading_done() {
            return Err(CodecError::NonConformantCodestream(format!(
                "JXL frame {frame}: the codestream is incomplete (is_loading_done is false); \
                 PS3.5 A.4.12 requires one complete encoded frame per fragment"
            )));
        }
        let keyframes = image.num_loaded_keyframes();
        if keyframes != 1 {
            return Err(CodecError::NonConformantCodestream(format!(
                "JXL frame {frame}: the fragment holds {keyframes} displayed keyframe(s); \
                 PS3.5 A.4.12 requires one separately encoded frame per fragment, so the \
                 remaining frames would be silently dropped"
            )));
        }

        // PS3.5 8.2.15: the Pixel Data attributes (Rows, Columns) "shall
        // contain Values that are consistent with the characteristics of the
        // compressed data stream". Checking the codestream's own size against
        // the (u16) DICOM metadata BEFORE rendering makes the u16 dimensions
        // authoritative, so the values returned below cannot be a truncated
        // reading of a larger codestream.
        super::verify_codestream_dims(image.width(), image.height(), meta.columns, meta.rows)?;

        // The dimensions are now known to agree with the DICOM metadata, so the
        // per-frame output size is bounded by the u16 Rows/Columns and the
        // reserve is safe to make. Checked against an explicit budget anyway:
        // the reserve is `pixels * spp * bytes` for EVERY frame, so a legitimate
        // 65535x65535 8-bit RGB study would still be 12 GiB of output, and an
        // allocation that large is a refusal rather than a decode.
        let frame_bytes = pixels
            .checked_mul(spp)
            .and_then(|n| n.checked_mul(2))
            .ok_or_else(|| CodecError::DecodeFailed("JXL output size overflow".into()))?;
        let total_bytes = frame_bytes
            .checked_mul(frames)
            .ok_or_else(|| CodecError::DecodeFailed("JXL output size overflow".into()))?;
        if total_bytes > JXL_OUTPUT_LIMIT_BYTES {
            // ResourceLimit, not NonConformantCodestream: a 513 x 1024 x 1024
            // study is a perfectly conformant DICOM object, and calling it
            // non-conformant tells the operator to re-encode a file that is not
            // broken. The caller answers a resource limit with 413 and a
            // conformance refusal with 406, so the class decides the status.
            return Err(CodecError::ResourceLimit(format!(
                "JXL: {columns}x{rows}x{spp} x {frames} frame(s) needs {total_bytes} bytes, \
                 above the {JXL_OUTPUT_LIMIT_BYTES}-byte decode budget"
            )));
        }
        if planes[0].capacity() < pixels {
            for plane in &mut planes {
                plane.reserve_exact(pixels);
            }
        }

        // The codestream's own colour bit depth decides the container width,
        // the same rule the JPEG 2000 codec applies: DICOM BitsAllocated
        // (0028,0100) is the CONTAINER width - PS3.5 7.1 - so a 10-bit
        // codestream decodes into 16-bit samples and must be reported as 16,
        // not 10.
        let bits = image.image_header().metadata.bit_depth.bits_per_sample();
        // A floating-point codestream has no DICOM representation: the integer
        // path below normalises to a full-scale range and the writer would
        // scale and clamp values whose contract is a float exponent and
        // mantissa. Refusing is the only honest answer until a float DICOM
        // container exists.
        if matches!(
            image.image_header().metadata.bit_depth,
            jxl_oxide::image::BitDepth::FloatSample { .. }
        ) {
            return Err(CodecError::NonConformantCodestream(format!(
                "JXL frame {frame} carries floating-point samples ({bits} bits/sample): \
                 DICOM has no float pixel container"
            )));
        }
        let frame_bps = (bits.max(8) as usize).div_ceil(8);
        if frame_bps > 2 {
            return Err(CodecError::DecodeFailed(format!(
                "Unsupported JXL bit depth: {bits} bits/sample"
            )));
        }
        // PS3.5 8.1.1: one BitsStored for the whole image, so every frame must
        // carry the SAME precision. Comparing container widths is not that
        // check - 10-bit and 12-bit samples both live in two bytes.
        match precision {
            None => precision = Some(bits),
            Some(first) if first != bits => {
                // A frame that changes the precision cannot be described by a
                // single BitsStored / HighBit pair (PS3.5 8.1.1).
                return Err(CodecError::NonConformantCodestream(format!(
                    "JXL frame {frame} precision {bits} bits differs from the first frame's {first}"
                )));
            }
            Some(_) => {}
        }
        bps.get_or_insert(frame_bps);

        // PS3.5 8.1.1 / 8.2.15: Bits Stored (0028,0101) is the number of bits
        // that carry the sample, and the codestream precision "shall be
        // consistent with" it. Comparing frames to each other (above) says
        // nothing about the DICOM attribute: a 12-bit codestream laboured
        // under BitsStored=10 decodes fine here and is then written out with
        // HighBit=9, which silently reinterprets the top two bits as padding.
        // A source that declares MORE precision than the codestream carries is
        // a different fault - the sample would be up-shifted into a container
        // whose padding bits the source claimed held data - so the two
        // directions are both refused, and only when the attribute is PRESENT.
        if let Some(stored) = super::bits_stored_of(dicom_bytes)
            && stored as u32 != bits
        {
            return Err(CodecError::NonConformantCodestream(format!(
                "JXL codestream is {bits} bits/sample but BitsStored is {stored}: \
                 PS3.5 8.2.15 requires the stream to be consistent with the attribute"
            )));
        }

        let render = image
            .render_frame(0)
            .map_err(|e| CodecError::DecodeFailed(format!("jxl render: {e}")))?;
        // stream_no_alpha drops a stored alpha channel (DICOM has no alpha) but
        // keeps the black channel of a CMYK codestream, which the channel-count
        // check below then refuses.
        let mut stream = render.stream_no_alpha();
        let channels = stream.channels() as usize;

        // Conformance gate: every codestream channel must be described by
        // Samples per Pixel (0028,0002). A mismatch has no legal DICOM
        // representation (PS3.3 C.7.6.3.1.1/C.7.6.3.1.2, PS3.5 8.2.15), so any
        // channel selection would be arbitrary -> refuse, never guess a plane.
        if channels != spp {
            return Err(CodecError::NonConformantCodestream(format!(
                "JXL codestream has {channels} channels but SamplesPerPixel={spp}: non-conformant DICOM"
            )));
        }

        let samples = pixels
            .checked_mul(channels)
            .ok_or_else(|| CodecError::DecodeFailed("JXL sample count overflow".into()))?;

        // DecodedPixels is planar (RRR...GGG...BBB...). jxl-oxide streams
        // interleaved (RGBRGB...), so colour is de-interleaved; monochrome is a
        // single plane and passes through unchanged.
        if frame_bps == 1 {
            let mut interleaved = vec![0u8; samples];
            let written = stream.write_to_buffer::<u8>(&mut interleaved);
            if written != samples {
                return Err(CodecError::DecodeFailed(format!(
                    "JXL stream short: {written} of {samples} samples"
                )));
            }
            // jxl-oxide scales a sub-8-bit source to the FULL 8-bit range,
            // exactly as the u16 writer does: a 4-bit 15 comes back as 255.
            // DICOM stores the sample in a byte with BitsStored<8 (PS3.5
            // 8.1.1), so the value inside the container is what the source
            // held - downshift by 8 - bits. Lossless preserves the original
            // bits (PS3.5 8.2.15), so this is the inverse of the upscale.
            if (1..8).contains(&bits) {
                let shift = 8 - bits;
                for v in &mut interleaved {
                    *v >>= shift;
                }
            }
            super::jpeg_baseline::interleaved_to_planar_into(
                &interleaved,
                columns,
                rows,
                channels,
                1,
                &mut planes,
            )?;
        } else if signed {
            // A signed monochrome codestream cannot go through the integer
            // writers: `write_to_buffer::<u16>` maps [0,1] onto 0..=65535 and
            // clamps negatives to 0, so a -1 would decode as 0 and every
            // negative sample would be lost. PS3.5 8.2.15-1 permits signed
            // monochrome samples (Pixel Representation 1), so the value has to
            // survive as a two's-complement 16-bit integer: read the samples as
            // f32 in [-1,1] and scale into [-32768, 32767] before writing the
            // bytes. The f32 path is the only writer jxl-oxide offers for a
            // range that is not [0,1].
            let mut interleaved = vec![0f32; samples];
            let written = stream.write_to_buffer::<f32>(&mut interleaved);
            if written != samples {
                return Err(CodecError::DecodeFailed(format!(
                    "JXL stream short: {written} of {samples} samples"
                )));
            }
            let mut frame = Vec::with_capacity(samples * 2);
            for value in &interleaved {
                // jxl-oxide normalises an integer sample of precision `bits` as
                // `sample / (2^bits - 1)` (`BitDepth::parse_integer_sample`,
                // jxl-image lib.rs:457-461); the divisor is the UNSIGNED
                // full-scale, so the same expression serves a signed source.
                // Scaling by 32767 therefore round-trips only a 16-bit sample:
                // every shallower depth came back shrunk by
                // (2^bits-1)/32767, silently.
                let full_scale = ((1u32 << bits.min(16)) - 1) as f32;
                let scaled = value * full_scale;
                // NaN cannot be ordered, so it is refused rather than clamped
                // (f32::clamp would panic on it).
                if !scaled.is_finite() {
                    return Err(CodecError::DecodeFailed(format!(
                        "JXL: non-finite signed sample {value}"
                    )));
                }
                // A sample outside the declared precision has no reading; the
                // clamp keeps it from wrapping into a plausible-looking value.
                let clamped = scaled.round().clamp(-32768.0, 32767.0);
                let signed_value = clamped as i16;
                frame.extend_from_slice(&signed_value.to_le_bytes());
            }
            super::jpeg_baseline::interleaved_to_planar_into(
                &frame,
                columns,
                rows,
                channels,
                2,
                &mut planes,
            )?;
        } else {
            let mut interleaved = vec![0u16; samples];
            let written = stream.write_to_buffer::<u16>(&mut interleaved);
            if written != samples {
                return Err(CodecError::DecodeFailed(format!(
                    "JXL stream short: {written} of {samples} samples"
                )));
            }
            // jxl-oxide write_to_buffer::<u16> scales integer samples to the
            // FULL u16 range: parse_integer_sample normalises a 12-bit sample
            // to [0,1] and the u16 writer then multiplies by 65535, so the
            // original 4095 comes back as 65535. DICOM stores the sample in a
            // 16-bit container with BitsStored=12 (PS3.5 8.1.1), so the low 12
            // bits must carry the original value: downshift by 16 - bits.
            // Lossless must preserve the original bits (PS3.5 8.2.15).
            if (9..16).contains(&bits) {
                let shift = 16 - bits;
                for v in &mut interleaved {
                    *v >>= shift;
                }
            }
            let mut frame = Vec::with_capacity(samples * 2);
            for value in &interleaved {
                frame.extend_from_slice(&value.to_le_bytes());
            }
            super::jpeg_baseline::interleaved_to_planar_into(
                &frame,
                columns,
                rows,
                channels,
                2,
                &mut planes,
            )?;
        }
    }

    let bps = bps.ok_or_else(|| CodecError::DecodeFailed("JXL: no frame decoded".into()))?;
    let data: Vec<u8> = planes.into_iter().flatten().collect();
    // PS3.3 C.7.6.3.1.1: the interpretation is decided by the shared PS3.5 8.2.15
    // table, not by a branch here. The samples above are what jxl-oxide
    // RENDERED, and rendering performs the codestream's colour conversion (XYB
    // for VarDCT, the JPEG RECONSTRUCTION transform for .111, the declared
    // colour encoding otherwise), so a colour codestream whose source says XYB,
    // YBR_RCT or (for .111) YBR_FULL_422 legitimately yields display RGB.
    //
    // The table carries what no branch on the interpretation alone can express:
    // .111 is the narrow row (MONOCHROME2 only, no YBR_RCT) while .110 and .112
    // list MONOCHROME1 as well, and NO JPEG XL UID permits PALETTE COLOR or
    // plain YBR_FULL. A one-channel codestream declared colour still fails, but
    // as the contradiction it is rather than as a JEI rule.
    let source_pi = super::jpeg2000_native::photometric_interpretation_of(dicom_bytes)
        .unwrap_or_else(|| "MONOCHROME2".to_string());
    let photometric_interpretation: String = super::photometric::resolve_pi(
        super::photometric::CodecFamily::Jxl,
        uid,
        &source_pi,
        meta.samples_per_pixel,
    )?
    .to_string();
    Ok(DecodedPixels {
        data,
        rows: meta.rows,
        columns: meta.columns,
        samples_per_pixel: meta.samples_per_pixel,
        bits_allocated: (bps * 8) as u8,
        photometric_interpretation,
    })
}

/// JPEG XL Lossless (1.2.840.10008.1.2.4.110) - decode-only.
pub struct JxlLosslessCodec;

impl DicomCodec for JxlLosslessCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::JXL_LOSSLESS
    }

    fn name(&self) -> &'static str {
        "JPEG XL Lossless (jxl-oxide)"
    }

    fn decode_only(&self) -> bool {
        true
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        decode_jxl_codestream(dicom_bytes, ts_uid::JXL_LOSSLESS)
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::UnsupportedTransferSyntax(
            ts_uid::JXL_LOSSLESS.to_string(),
        ))
    }
}

/// JPEG XL JPEG Recompression (1.2.840.10008.1.2.4.111) - decode-only.
///
/// The codestream carries a VarDCT frame plus JPEG reconstruction data; the
/// pixel decode is the same `JxlImage` render path as the other two (the
/// reconstruction data is only needed to recover the ORIGINAL JPEG bytes,
/// which this archive never does).
pub struct JxlJpegRecompressionCodec;

impl DicomCodec for JxlJpegRecompressionCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::JXL_JPEG_RECOMPRESSION
    }

    fn name(&self) -> &'static str {
        "JPEG XL JPEG Recompression (jxl-oxide)"
    }

    fn decode_only(&self) -> bool {
        true
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        decode_jxl_codestream(dicom_bytes, ts_uid::JXL_JPEG_RECOMPRESSION)
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::UnsupportedTransferSyntax(
            ts_uid::JXL_JPEG_RECOMPRESSION.to_string(),
        ))
    }
}

/// JPEG XL (1.2.840.10008.1.2.4.112, VarDCT) - decode-only.
pub struct JxlCodec;

impl DicomCodec for JxlCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::JXL
    }

    fn name(&self) -> &'static str {
        "JPEG XL (jxl-oxide)"
    }

    fn decode_only(&self) -> bool {
        true
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        decode_jxl_codestream(dicom_bytes, ts_uid::JXL)
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::UnsupportedTransferSyntax(
            ts_uid::JXL.to_string(),
        ))
    }
}
