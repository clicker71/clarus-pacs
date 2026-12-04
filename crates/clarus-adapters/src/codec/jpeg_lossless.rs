// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! JPEG Lossless DECODE (Process 14 / SOF3) via the `jpeg-decoder` crate.
//!
//! Transfer Syntaxes:
//! - 1.2.840.10008.1.2.4.57 (Process 14, Non-Hierarchical)
//! - 1.2.840.10008.1.2.4.70 (Process 14.1, Selection Value 1)
//!
//! Both codec types are DECODE-ONLY: `encode` returns `EncodeFailed` and
//! `decode_only` reports true. Lossless writes go through JPEG-LS
//! (1.2.840.10008.1.2.4.80/81).
//!
//! # References
//! - ISO/IEC 10918-1 Annex H - Lossless JPEG
//! - ITU-T T.81 Annex H

#![forbid(unsafe_code)]

use super::{CodecError, DecodedPixels, DicomCodec, DicomMeta, ts_uid};

// -- Codec structs -----------------------------------------------------

/// Codec for JPEG Lossless, Non-Hierarchical (Process 14).
/// Transfer Syntax: 1.2.840.10008.1.2.4.57
pub struct JpegLosslessCodec;

impl DicomCodec for JpegLosslessCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::JPEG_LOSSLESS
    }

    fn name(&self) -> &'static str {
        "JPEG Lossless (Process 14)"
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        jpeg_lossless_decode(dicom_bytes, ts_uid::JPEG_LOSSLESS)
    }

    fn decode_only(&self) -> bool {
        true
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::EncodeFailed(
            "JPEG Lossless encode removed in v0.4.0 — use JPEG-LS".into(),
        ))
    }
}

/// Codec for JPEG Lossless, SV1 (Process 14.1).
/// Transfer Syntax: 1.2.840.10008.1.2.4.70
pub struct JpegLosslessSv1Codec;

impl DicomCodec for JpegLosslessSv1Codec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::JPEG_LOSSLESS_SV1
    }

    fn name(&self) -> &'static str {
        "JPEG Lossless SV1 (Process 14.1)"
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        jpeg_lossless_decode(dicom_bytes, ts_uid::JPEG_LOSSLESS_SV1)
    }

    fn decode_only(&self) -> bool {
        true
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::EncodeFailed(
            "JPEG Lossless encode removed in v0.4.0 — use JPEG-LS".into(),
        ))
    }
}

// -- Decode (delegates to jpeg-decoder) --------------------------------

fn jpeg_lossless_decode(dicom_bytes: &[u8], uid: &str) -> Result<DecodedPixels, CodecError> {
    // PS3.3 C.7.6.3.1.1: NumberOfFrames > 1 means one encapsulated value holds
    // several codestreams. `extract_jpeg_data` concatenates the item stream,
    // and `jpeg-decoder` stops at the first EOI marker - so the remaining
    // frames were dropped with no error at all. Refusing is the only honest
    // answer until this decoder walks frames.
    if number_of_frames(dicom_bytes)? > 1 {
        return Err(CodecError::DecodeFailed(
            "JPEG Lossless multi-frame decode is not supported".into(),
        ));
    }

    let jpeg_data = extract_jpeg_data(dicom_bytes)
        .ok_or_else(|| CodecError::DecodeFailed("JPEG pixel data not found".into()))?;

    // Read PhotometricInterpretation from DICOM - not all JPEG is MONOCHROME2.
    //
    // The value comes from the CHECKED walker (`meta::find_tag_str`), which
    // tracks undefined-length sequences and reads the attribute after them.
    // The local `extract_pi` walker drifted from it: an undefined-length
    // sequence before the attribute made it return `None`, and that `None` was
    // then defaulted to MONOCHROME2 - so a MONOCHROME1 image (inverted
    // polarity) decoded behind metadata that said the opposite. `Ok(None)` is
    // the ABSENT case only (PS3.3 C.7.6.3.1.2 makes the attribute Type 1, but
    // absence is still defaultable); a malformed or truncated header is an
    // `Err`, which is propagated rather than swallowed as a default.
    let pi = match super::meta::find_tag_str(dicom_bytes, super::TAG_PHOTOMETRIC_INTERPRETATION)? {
        None => "MONOCHROME2".to_string(),
        Some(text) if text.trim().is_empty() => {
            return Err(CodecError::InvalidMetadata(
                "PhotometricInterpretation (0028,0004) is present but empty".into(),
            ));
        }
        Some(text) => text,
    };

    let mut decoder = jpeg_decoder::Decoder::new(&jpeg_data[..]);
    // `Decoder::new` parses nothing; `read_info` parses the headers and stops.
    // PS3.5 8.2.4: the codestream's dimensions must agree with the DICOM
    // Rows/Columns - checked here, BEFORE the entropy decode. This path had no
    // such check at all and simply reported the codestream's own size as the
    // image geometry.
    decoder
        .read_info()
        .map_err(|e| CodecError::DecodeFailed(format!("JPEG header: {e}")))?;
    let header = decoder
        .info()
        .ok_or_else(|| CodecError::DecodeFailed("JPEG info unavailable".into()))?;
    // PS3.5 Table 8.2.1-2: the JPEG Lossless syntax is the SOF3 lossless
    // process only. `read_info` reports the coding process; a SOF0/DCT stream
    // decodes on this path (jpeg-decoder serves both) and would come back
    // labelled lossless, so the process is checked before any decode.
    if header.coding_process != jpeg_decoder::CodingProcess::Lossless {
        return Err(CodecError::NonConformantCodestream(format!(
            "JPEG Lossless: coding process {:?} is not Lossless (SOF3); PS3.5 Table 8.2.1-2 \
             defines this syntax as lossless only",
            header.coding_process
        )));
    }
    // PS3.5 Table 8.2.1-2: .70 (Process 14.1, Selection Value 1) fixes the
    // scan predictor at 1; predictors 2..=7 are legal only under .57. The
    // check runs on the raw SOS, before the entropy decode, so a predictor-2
    // .70 stream is refused for the predictor rather than decoded and then
    // mislabelled.
    if uid == ts_uid::JPEG_LOSSLESS_SV1
        && let Some(predictor) = lossless_sos_predictor(&jpeg_data)
        && predictor != 1
    {
        return Err(CodecError::NonConformantCodestream(format!(
            "JPEG Lossless SV1 (.70): the scan predictor is {predictor}, but PS3.5 \
             Table 8.2.1-2 restricts .70 to Selection Value 1 (predictor 1)"
        )));
    }
    let (meta_columns, meta_rows, meta_spp) = parse_lossless_meta(dicom_bytes)?;
    // PS3.3 C.7.6.3.1.1: the component count and the colour format are header
    // facts, so both refusals below run on the PRE-decode `header` and neither
    // costs an entropy decode.
    //
    // CMYK32 is FOUR 8-bit channels. Matching it with `_ => 3` classified it as
    // three samples and handed its interleaved CMYK bytes to a three-channel
    // de-interleave: every pixel boundary after the first shifted by one sample
    // and a quarter of the data was dropped, while the call returned success.
    // DICOM has no CMYK photometric interpretation for JPEG Lossless and no
    // conversion from CMYK exists here, so the honest answer is to refuse it
    // rather than mis-split it - and the fact is known before decoding, so a
    // hostile 4-component stream never reaches the entropy decoder.
    if header.pixel_format == jpeg_decoder::PixelFormat::CMYK32 {
        return Err(CodecError::NonConformantCodestream(
            "JPEG Lossless: four-component (CMYK) codestream has no DICOM photometric \
             interpretation and no CMYK conversion exists in this decoder"
                .into(),
        ));
    }
    let samples = match header.pixel_format {
        jpeg_decoder::PixelFormat::L8 | jpeg_decoder::PixelFormat::L16 => 1,
        _ => 3,
    };
    // PS3.3 C.7.6.3.1.1: SamplesPerPixel describes the value that is stored, so
    // the codestream's component count must agree with it. A three-component
    // codestream declared as one sample used to come back with the DECODED
    // count silently substituted for the declared one, so the output's
    // SamplesPerPixel contradicted the source's.
    if samples != usize::from(meta_spp) {
        return Err(CodecError::NonConformantCodestream(format!(
            "JPEG Lossless: codestream has {samples} component(s) but SamplesPerPixel (0028,0002) \
             declares {meta_spp}"
        )));
    }
    super::verify_codestream_dims(
        u32::from(header.width),
        u32::from(header.height),
        meta_columns,
        meta_rows,
    )?;
    // Second bound, with the geometry verified. `set_max_decoding_buffer_size`
    // counts SAMPLES, not bytes (jpeg-decoder 0.3.2 decoder.rs:636 multiplies
    // components x width x height and compares that number directly), so the
    // limit has to be the DECODED sample count. Two bytes per pixel assumed
    // monochrome-16-bit and rejected every valid 3-component frame: a 512x512
    // 8-bit RGB frame is 786432 samples against a `rows*cols*2` limit of
    // 589824.
    // Server budget, checked BEFORE the entropy decode and from the DECLARED
    // geometry. The crate's own limit (set below) is expressed in SAMPLES and
    // carries slack, so a matching 24000 x 24000 grayscale frame passed it while
    // its 16-bit output alone is 1.15 GiB - the limit bounded the sample count,
    // not the memory. This bound is the output in BYTES at the widest legal
    // sample (2 bytes), so it refuses an image this server will not hold rather
    // than one whose sample count looks large.
    //
    // `ImageInfo` reports no precision, so the width is taken from the pixel
    // FORMAT: L16 is two bytes per sample and every `RGB24`/`CMYK32` output is
    // one, but a 3-component frame with precision > 8 widens to two bytes during
    // `compute_image_lossless` while still being reported as RGB24. Charging the
    // declared sample count two bytes therefore covers both cases without
    // needing the precision this API does not expose.
    let declared_samples = usize::from(meta_rows)
        .checked_mul(usize::from(meta_columns))
        .and_then(|n| n.checked_mul(decoded_sample_count_per_pixel(header.pixel_format)))
        .ok_or_else(|| CodecError::ResourceLimit("JPEG Lossless: size overflow".into()))?;
    // Peak memory, not just the final output. For a colour frame the decoder's
    // interleaved buffer stays live while the per-channel planes fill and the
    // flattened result is collected, so three full buffers can coexist;
    // monochrome moves the decode straight into the output, so one buffer is
    // the peak. Charged at the widest sample (2 bytes) because the precision
    // is not exposed before the decode.
    let live_buffers = if samples == 3 { 3usize } else { 1usize };
    let peak_bytes = declared_samples
        .checked_mul(2)
        .and_then(|n| n.checked_mul(live_buffers))
        .ok_or_else(|| CodecError::ResourceLimit("JPEG Lossless: size overflow".into()))?;
    if peak_bytes > super::jpeg_baseline::JPEG_DECODE_BUDGET_BYTES {
        // ResourceLimit, not NonConformantCodestream: the frame is legal and the
        // answer is about this server's capacity.
        return Err(CodecError::ResourceLimit(format!(
            "JPEG Lossless: {}x{}x{} needs up to {peak_bytes} bytes at peak (decoded frame, \
             channel planes, flattened output), above the {}-byte decode budget",
            meta_columns,
            meta_rows,
            decoded_sample_count_per_pixel(header.pixel_format),
            super::jpeg_baseline::JPEG_DECODE_BUDGET_BYTES
        )));
    }

    let components = decoded_sample_count_per_pixel(header.pixel_format);
    let samples_limit = usize::from(meta_rows)
        .saturating_mul(usize::from(meta_columns))
        .saturating_mul(components);
    decoder.set_max_decoding_buffer_size(samples_limit.saturating_add(64 * 1024));

    let pixels = decoder
        .decode()
        .map_err(|e| CodecError::DecodeFailed(format!("JPEG decode: {e}")))?;

    // No post-decode `info()` re-fetch: the geometry comes from `header`, whose
    // dimensions `verify_codestream_dims` has already proved equal to the DICOM
    // Rows/Columns, and the sample width comes from the DECODED LENGTH below.
    // Re-reading the same fields after the decode added nothing but a second
    // "info unavailable" arm.
    let rows = header.height;
    let columns = header.width;
    // PS3.3 C.7.6.3.1.1 with the JPEG Lossless process. The byte width is derived
    // from the DECODED LENGTH, never from `pixel_format`.
    //
    // `jpeg-decoder` 0.3.2 reports `RGB24` for ANY three-component frame
    // regardless of precision (decoder.rs:180), while
    // `compute_image_lossless` interleaves the components and then widens each
    // sample to TWO bytes whenever `frame.precision != 8`
    // (lossless.rs:252-262 `convert_to_u8`). So a 12-bit RGB frame is legal
    // (PS3.5 Table 8.2.1-2 allows BitsAllocated 16) and comes back at 6 bytes
    // per pixel, which `pixel_bytes()/components` (= 1) mis-reported as 8-bit -
    // the buffer was then de-interleaved at the wrong stride.
    //
    // The only defensible rule is the one the data satisfies: the buffer is
    // exactly rows*columns*components*bps bytes for bps in {1,2}. If neither
    // fits, this decoder has no layout for the output and must say so.
    let pixels_per_frame = usize::from(rows)
        .checked_mul(usize::from(columns))
        .ok_or_else(|| CodecError::DecodeFailed("JPEG Lossless: geometry overflow".into()))?;
    let sample_count = pixels_per_frame
        .checked_mul(samples)
        .ok_or_else(|| CodecError::DecodeFailed("JPEG Lossless: sample count overflow".into()))?;
    let bps = bytes_per_sample_from_len(sample_count, pixels.len()).ok_or_else(|| {
        CodecError::DecodeFailed(format!(
            "JPEG Lossless: decoded {} bytes for {pixels_per_frame}x{samples} samples is not \
             a whole number of 1- or 2-byte samples",
            pixels.len()
        ))
    })?;
    let bits = if bps == 1 { 8u8 } else { 16 };

    let planar = if samples == 3 {
        // The de-interleave uses the MEASURED width, so a 6-bytes-per-pixel
        // 12-bit colour frame is split on 16-bit sample boundaries instead of
        // being read as an 8-bit triple. `interleaved_to_planar_into` is the
        // shared helper the JPEG 2000 and JPEG XL decoders already use, so the
        // stride rule lives in one place.
        let mut planes: Vec<Vec<u8>> = (0..samples).map(|_| Vec::new()).collect();
        super::jpeg_baseline::interleaved_to_planar_into(
            &pixels,
            usize::from(columns),
            usize::from(rows),
            samples,
            bps,
            &mut planes,
        )?;
        planes.into_iter().flatten().collect::<Vec<u8>>()
    } else {
        pixels
    };

    Ok(DecodedPixels {
        data: planar,
        rows,
        columns,
        // `samples` is 1 or 3, which fits u8 by construction (see the match
        // above that derives it from the pixel format).
        samples_per_pixel: u8::try_from(samples).map_err(|_| {
            CodecError::DecodeFailed("JPEG Lossless: sample count exceeds u8".into())
        })?,
        bits_allocated: bits,
        // PS3.5 Table 8.2.1-2 with the JPEG Lossless process: the decoder
        // applies NO component transform (`compute_image_lossless` returns the
        // components exactly as stored), so a YBR_FULL object yields raw Y,Cb,Cr
        // and must stay labelled YBR_FULL. Relabelling RGB here would put Cb in
        // green and Cr in blue; the pipeline's colour-space step is what
        // converts an 8-bit YBR_FULL.
        photometric_interpretation: super::photometric::resolve_pi_untransformed(
            super::photometric::CodecFamily::JpegLossless,
            uid,
            &pi,
            samples as u8,
        )?
        .to_string(),
    })
}

/// The per-sample byte width that makes `len` exactly `samples * bps`.
///
/// Returns `None` when neither one nor two bytes fits, which means the decoded
/// buffer is not a whole number of samples and this decoder has no layout for
/// it. Split out so the width rule is testable on its own instead of being
/// re-derived inside a test that then cannot fail.
pub(crate) fn bytes_per_sample_from_len(samples: usize, len: usize) -> Option<usize> {
    if samples == 0 {
        return None;
    }
    [1usize, 2]
        .into_iter()
        .find(|&bps| samples.checked_mul(bps) == Some(len))
}

/// How many SAMPLES one output pixel carries for a jpeg-decoder pixel format.
///
/// This is the unit `set_max_decoding_buffer_size` is expressed in: the crate
/// multiplies components x width x height and compares the product against the
/// limit (decoder.rs:636), so the limit must be a sample count, not a byte
/// count. A three-component format therefore needs three samples per pixel
/// even though an 8-bit sample is a single byte.
fn decoded_sample_count_per_pixel(format: jpeg_decoder::PixelFormat) -> usize {
    match format {
        jpeg_decoder::PixelFormat::L8 | jpeg_decoder::PixelFormat::L16 => 1,
        jpeg_decoder::PixelFormat::RGB24 => 3,
        jpeg_decoder::PixelFormat::CMYK32 => 4,
    }
}

/// The predictor byte of a lossless JPEG's Start-of-Scan segment, or `None`
/// when the codestream has no readable SOS.
///
/// T.81 B.1.1.4: the SOS segment length covers itself, so after the two-byte
/// length come Ns, then two bytes per component (identifier + table selector),
/// then Ss - which in a lossless scan IS the predictor - then Se and Ah/Al
/// (both 0). The scan walks the marker chain from SOI, skipping each
/// length-delimited segment by its declared length, exactly like
/// `first_sof_marker` does for the SOF.
fn lossless_sos_predictor(codestream: &[u8]) -> Option<u8> {
    if codestream.get(..2) != Some(&[0xFF, 0xD8]) {
        return None;
    }
    let mut i = 2;
    while i + 2 <= codestream.len() {
        if codestream[i] != 0xFF {
            return None;
        }
        // T.81 B.1.1.2: fill bytes (0xFF) carry no length field.
        while i + 2 <= codestream.len() && codestream[i + 1] == 0xFF {
            i += 1;
        }
        if i + 1 >= codestream.len() {
            return None;
        }
        let marker = codestream[i + 1];
        if marker == 0x00 || marker == 0xD8 || marker == 0xD9 {
            return None;
        }
        if marker == 0xDA {
            if i + 4 > codestream.len() {
                return None;
            }
            let len = u16::from_be_bytes([codestream[i + 2], codestream[i + 3]]) as usize;
            if len < 2 {
                return None;
            }
            let ns = codestream[i + 4] as usize;
            let predictor_at = i + 5 + 2 * ns;
            if predictor_at >= codestream.len() {
                return None;
            }
            return Some(codestream[predictor_at]);
        }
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

// -- Helpers -----------------------------------------------------------

/// Read NumberOfFrames (0028,0008).
///
/// PS3.3 C.7.6.3.1.1 makes the attribute optional with a default of 1, so an
/// absent value is one frame. A PRESENT but unparsable value is not evidence
/// of one frame either; it is reported as 0 so the caller refuses the input
/// rather than reading a multi-frame value as a single image.
fn number_of_frames(dicom_bytes: &[u8]) -> Result<u32, CodecError> {
    let Some(raw) = extract_is_string(dicom_bytes, (0x0028, 0x0008)) else {
        // PS3.3 C.7.6.3.1.4: an ABSENT NumberOfFrames means one frame.
        return Ok(1);
    };
    // A PRESENT value that will not parse, or that names zero frames, is a
    // malformed file. `unwrap_or(0)` returned 0 for both, and the `> 1`
    // multi-frame guard happily admitted it - so a file declaring "xx" was
    // decoded as a single frame with no complaint at all.
    let frames: u32 = raw.trim().parse().map_err(|_| {
        CodecError::InvalidMetadata(format!(
            "JPEG Lossless: NumberOfFrames (0028,0008) is not a number: {raw:?}"
        ))
    })?;
    if frames == 0 {
        return Err(CodecError::InvalidMetadata(
            "JPEG Lossless: NumberOfFrames (0028,0008) is present but 0".into(),
        ));
    }
    Ok(frames)
}

/// Rows (0028,0010) and Columns (0028,0011) of the instance, as
/// `(columns, rows)`. Both are Type 1 in the Image Pixel Module (PS3.3
/// C.7.6.3.1.3), so a file that declares neither has no geometry to check a
/// codestream against - and decoding it would report the codestream's own size
/// as the image geometry, which is how this path behaved before the check
/// existed. A missing value is therefore a metadata error, not a default.
///
/// The read goes through `meta::find_tag_us_checked`, the depth-tracking
/// walker that handles undefined-length sequences and validates the VR. This
/// file used to carry its own [`extract_us`], which did neither: an
/// undefined-length sequence BEFORE Rows made the walker step into the item
/// stream and report Rows "missing", and an SS-VR element was read as an
/// unsigned count. Two walkers for one job is how they drifted apart.
fn parse_lossless_meta(dicom_bytes: &[u8]) -> Result<(u16, u16, u8), CodecError> {
    let rows = super::meta::find_tag_us_checked(dicom_bytes, super::TAG_ROWS)?
        .ok_or_else(|| CodecError::InvalidMetadata("Missing Rows (0028,0010)".into()))?;
    let columns = super::meta::find_tag_us_checked(dicom_bytes, super::TAG_COLUMNS)?
        .ok_or_else(|| CodecError::InvalidMetadata("Missing Columns (0028,0011)".into()))?;
    // PS3.3 C.7.6.3.1.1: SamplesPerPixel is 1 or 3. The decoded component count
    // is compared against it below, so it is read with the same checked reader
    // and narrowed on the u16 BEFORE truncation.
    let spp: u8 = match super::meta::find_tag_us_checked(dicom_bytes, super::TAG_SAMPLES_PER_PIXEL)?
    {
        None => 1,
        Some(1) => 1,
        Some(3) => 3,
        Some(other) => {
            return Err(CodecError::InvalidMetadata(format!(
                "JPEG Lossless: SamplesPerPixel must be 1 or 3, got {other}"
            )));
        }
    };
    Ok((columns, rows, spp))
}

/// Read the text of a SHORT-form text element (IS/DS/CS/LO/SH) by tag.
fn extract_is_string(dicom_bytes: &[u8], (target_g, target_e): (u16, u16)) -> Option<String> {
    let mut pos = if dicom_bytes.len() >= 132 && &dicom_bytes[128..132] == b"DICM" {
        132
    } else {
        0
    };
    while pos + 4 <= dicom_bytes.len() && u16_le(dicom_bytes, pos) == 0x0002 {
        pos += 4;
        let vr = dicom_bytes.get(pos..pos + 2)?;
        let long = super::vr_widths::is_long_form_vr(vr);
        pos += 2;
        let len = if long {
            pos += 2;
            let l = u32_from_slice(dicom_bytes.get(pos..pos + 4)?) as usize;
            pos += 4;
            l
        } else {
            let l = u16_le(dicom_bytes, pos) as usize;
            pos += 2;
            l
        };
        pos = pos.checked_add(len)?;
    }
    while pos + 8 <= dicom_bytes.len() {
        let g = u16_le(dicom_bytes, pos);
        let e = u16_le(dicom_bytes, pos + 2);
        pos += 4;
        let vr = dicom_bytes.get(pos..pos + 2)?;
        let long = super::vr_widths::is_long_form_vr(vr);
        pos += 2;
        let len = if long {
            pos += 2;
            let l = u32_from_slice(dicom_bytes.get(pos..pos + 4)?) as usize;
            pos += 4;
            l
        } else {
            let l = u16_le(dicom_bytes, pos) as usize;
            pos += 2;
            l
        };
        if len == 0xFFFF_FFFF {
            if !skip_undefined_sequence(dicom_bytes, &mut pos) {
                return None;
            }
            continue;
        }
        let value = dicom_bytes.get(pos..pos + len)?;
        pos += len;
        if (g, e) == (target_g, target_e) {
            let text = String::from_utf8_lossy(value);
            return Some(text.trim_end_matches([' ', '\0']).to_string());
        }
    }
    None
}

fn extract_jpeg_data(dicom_bytes: &[u8]) -> Option<Vec<u8>> {
    // Walk DICOM dataset looking for (7FE0,0010) PixelData.
    // Encapsulated (undefined-length) - extract first fragment.
    let mut pos = if dicom_bytes.len() >= 132 && &dicom_bytes[128..132] == b"DICM" {
        132
    } else {
        0
    };

    // Skip meta header if present
    while pos + 4 <= dicom_bytes.len() {
        if u16_le(dicom_bytes, pos) != 0x0002 {
            break;
        }
        pos += 4;
        if pos + 6 > dicom_bytes.len() {
            return None;
        }
        let vr = dicom_bytes.get(pos..pos + 2)?;
        let ob_like = super::vr_widths::is_long_form_vr(vr);
        pos += 2;
        if ob_like {
            pos += 2;
            let len = u32_from_slice(dicom_bytes.get(pos..pos + 4)?) as usize;
            pos += 4 + len;
        } else {
            let len = u16_le(dicom_bytes, pos) as usize;
            pos += 2 + len;
        }
    }

    // Walk dataset looking for PixelData
    while pos + 4 <= dicom_bytes.len() {
        let g = u16_le(dicom_bytes, pos);
        let e = u16_le(dicom_bytes, pos + 2);
        pos += 4;

        if g == 0xFFFE {
            if pos + 4 > dicom_bytes.len() {
                return None;
            }
            let len = u32_from_slice(&dicom_bytes[pos..pos + 4]) as usize;
            pos += 4;
            if len == 0xFFFF_FFFF {
                continue;
            }
            pos += len;
            continue;
        }

        if pos + 4 > dicom_bytes.len() {
            return None;
        }

        if (g, e) == (0x7FE0, 0x0010) {
            // Found PixelData - extract value
            let vr = dicom_bytes.get(pos..pos + 2)?;
            let ob_like = super::vr_widths::is_long_form_vr(vr);
            pos += 2;
            let len = if ob_like {
                if pos + 6 > dicom_bytes.len() {
                    return None;
                }
                pos += 2;
                u32_from_slice(&dicom_bytes[pos..pos + 4]) as usize
            } else {
                u16_le(dicom_bytes, pos) as usize
            };
            pos += if ob_like { 4 } else { 2 };

            if len == 0xFFFF_FFFF {
                // Encapsulated: coalesce ALL non-empty fragments. A JPEG
                // codestream may be split across multiple Items (PS3.5 A.4),
                // and a decoder fed only the FIRST fragment sees a truncated
                // stream. The fragments are concatenated in item order.
                //
                // That is only correct for ONE frame. With several frames the
                // concatenation chain-runs the codestreams, the decoder stops
                // at the first EOI and the remaining frames are dropped
                // silently - so a multi-frame value is refused rather than
                // decoded as its first frame alone.
                // BOT handling (01.09 field, ATLAS 4.70 slices): the
                // Basic Offset Table, when present, is the FIRST item - an
                // empty item (len 0) or N u32 offsets (len = 4*N, first
                // offset always 0). A 1-entry BOT is disambiguated by its
                // zero prefix: a JPEG stream never starts with 00 00 00 00.
                let mut is_first_item = true;
                let mut jpeg = Vec::new();
                let mut terminated = false;
                while pos + 8 <= dicom_bytes.len() {
                    let ig = u16_le(dicom_bytes, pos);
                    let ie = u16_le(dicom_bytes, pos + 2);
                    pos += 4;
                    let ilen = u32_from_slice(&dicom_bytes[pos..pos + 4]) as usize;
                    pos += 4;
                    if (ig, ie) == (0xFFFE, 0xE000) {
                        if is_first_item {
                            is_first_item = false;
                            let is_bot = ilen == 0
                                || (ilen.is_multiple_of(4)
                                    && pos + 4 <= dicom_bytes.len()
                                    && dicom_bytes[pos..pos + 4] == [0, 0, 0, 0]);
                            if is_bot {
                                pos = pos.saturating_add(ilen); // skip the offsets
                                continue;
                            }
                        }
                        if ilen == 0 {
                            continue;
                        }
                        if ilen == 0xFFFF_FFFF || pos + ilen > dicom_bytes.len() {
                            return None;
                        }
                        jpeg.extend_from_slice(&dicom_bytes[pos..pos + ilen]);
                        pos += ilen;
                        continue;
                    }
                    if (ig, ie) == (0xFFFE, 0xE0DD) {
                        terminated = true;
                        break;
                    }
                    pos += ilen;
                }
                // PS3.5 Table A.4-1: an encapsulated value is closed by a
                // Sequence Delimitation Item. Reaching the end of the buffer
                // without one means the value is truncated, and returning the
                // fragments in hand reported a short codestream as a whole
                // frame.
                if !terminated {
                    return None;
                }
                if jpeg.is_empty() {
                    return None;
                }
                return Some(jpeg);
            } else {
                if pos + len > dicom_bytes.len() {
                    return None;
                }
                return Some(dicom_bytes[pos..pos + len].to_vec());
            }
        }

        // Skip this element
        let vr = dicom_bytes.get(pos..pos + 2)?;
        let ob_like = super::vr_widths::is_long_form_vr(vr);
        pos += 2;
        let len = if ob_like {
            if pos + 6 > dicom_bytes.len() {
                return None;
            }
            pos += 2;
            u32_from_slice(&dicom_bytes[pos..pos + 4]) as usize
        } else {
            u16_le(dicom_bytes, pos) as usize
        };
        pos += if ob_like { 4 } else { 2 };
        if len == 0xFFFF_FFFF {
            // Undefined-length sequence (SQ/UN): skip items up to the
            // matching Sequence Delimiter. Field fact 01.09: ZONARE US has
            // SourceImageSequence (0008,2112) before PixelData.
            if !skip_undefined_sequence(dicom_bytes, &mut pos) {
                return None;
            }
            continue;
        }
        pos += len;
    }
    None
}

/// Skip an undefined-length sequence: nested Items may themselves be
/// undefined-length (closed by Item Delimitation E00D) and contain regular
/// elements (explicit VR, with an implicit-VR fallback); the sequence ends
/// at the matching Sequence Delimitation (E0DD).
fn skip_undefined_sequence(data: &[u8], pos: &mut usize) -> bool {
    // PS3.5 7.5: an Item closes at (FFFE,E00D) and a Sequence at
    // (FFFE,E0DD). The kind of every open level is tracked, so a mismatched
    // delimiter is refused instead of silently unwinding the wrong level - a
    // bare `saturating_sub` counter let one delimiter close the other kind.
    #[derive(Clone, Copy, PartialEq)]
    enum OpenKind {
        Item,
        Sequence,
    }
    let mut open_kinds: Vec<OpenKind> = vec![OpenKind::Sequence];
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
                    open_kinds.push(OpenKind::Item);
                } else {
                    if *pos + len > data.len() {
                        return false;
                    }
                    *pos += len;
                }
            }
            (0xFFFE, 0xE00D) | (0xFFFE, 0xE0DD) => {
                *pos += 8;
                let expected = if e == 0xE00D {
                    OpenKind::Item
                } else {
                    OpenKind::Sequence
                };
                match open_kinds.pop() {
                    Some(kind) if kind == expected => {}
                    _ => return false,
                }
                if open_kinds.is_empty() {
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
                // PS3.5 6.2 Table 6.2-1: the width class follows from the VR,
                // and `vr_widths` states that table once. The hand-written
                // `matches!` here listed thirteen long-form VRs and omitted OV
                // and SV, so a 64-bit element inside the item was stepped over
                // with the short header and the rest of the item was read from
                // inside its value.
                let vr_pair = &data[*pos..*pos + 2];
                let extended = super::vr_widths::is_long_form_vr(vr_pair);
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
                        open_kinds.push(OpenKind::Sequence); // nested undefined SQ
                        continue;
                    }
                    if *pos + len > data.len() {
                        return false;
                    }
                    // PS3.5 6.2: the declared length already includes the pad.
                    *pos += len;
                } else {
                    // Implicit VR fallback (conformant compressed-TS
                    // datasets encode item contents implicitly).
                    let len = u32_from_slice(&data[*pos..*pos + 4]) as usize;
                    *pos += 4;
                    if len == 0xFFFF_FFFF {
                        open_kinds.push(OpenKind::Sequence);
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

// -- Tests -----------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn build_pixeldata(items: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        out.extend_from_slice(&0x7FE0u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"OB");
        out.extend_from_slice(&[0x00, 0x00]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        for item in items {
            out.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            out.extend_from_slice(&(item.len() as u32).to_le_bytes());
            out.extend_from_slice(item);
        }
        out.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }

    /// `build_pixeldata` plus the Image Pixel Module attributes a decode needs.
    ///
    /// `parse_lossless_meta` requires Rows and Columns before any codestream is
    /// examined, so a fixture without them is refused for "Missing Rows" and
    /// never reaches the check under test.
    fn build_pixeldata_with_geometry(
        items: &[Vec<u8>],
        rows: u16,
        columns: u16,
        spp: u16,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        // PS3.5 7.1 ascending tag order: 0028,0002 / 0010 / 0011 precede 7FE0,0010.
        for (tag, value) in [(0x0002u16, spp), (0x0010, rows), (0x0011, columns)] {
            out.extend_from_slice(&0x0028u16.to_le_bytes());
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(b"US");
            out.extend_from_slice(&2u16.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes());
        }
        let rest = build_pixeldata(items);
        // Skip the 128-byte preamble and "DICM" written by `build_pixeldata`.
        out.extend_from_slice(&rest[132..]);
        out
    }

    /// A SOF3 (lossless) header of `components` components at `rows` x `cols`,
    /// with a Start-of-Scan segment carrying the chosen predictor and NO scan
    /// data. The predictor and budget gates both run on the header, so a
    /// header-only codestream is enough to exercise them.
    fn lossless_header_with_predictor(predictor: u8) -> Vec<u8> {
        let mut jpeg = vec![0xFF, 0xD8]; // SOI
        // SOF3: lossless, one component, 4x4, 8-bit.
        jpeg.extend_from_slice(&[0xFF, 0xC3]);
        jpeg.extend_from_slice(&11u16.to_be_bytes()); // Lf = 8 + 3 * 1
        jpeg.push(8); // precision
        jpeg.extend_from_slice(&4u16.to_be_bytes()); // Y
        jpeg.extend_from_slice(&4u16.to_be_bytes()); // X
        jpeg.push(1); // Nf = 1
        jpeg.push(1); // component id
        jpeg.push(0x11); // sampling factors
        jpeg.push(0); // Tq
        // SOS: Ls = 6 + 2 * 1 = 8, Ns = 1, one component, then Ss/Se/AhAl.
        jpeg.extend_from_slice(&[0xFF, 0xDA]);
        jpeg.extend_from_slice(&8u16.to_be_bytes());
        jpeg.push(1); // Ns
        jpeg.push(1); // component id
        jpeg.push(0x00); // table selectors
        jpeg.push(predictor); // Ss = predictor (T.81 B.1.1.4, lossless)
        jpeg.push(0); // Se
        jpeg.push(0); // Ah/Al
        jpeg
    }

    /// P5: the predictor is read from the SOS segment the standard defines.
    #[test]
    fn lossless_sos_predictor_reads_the_predictor_byte() {
        assert_eq!(
            lossless_sos_predictor(&lossless_header_with_predictor(1)),
            Some(1)
        );
        assert_eq!(
            lossless_sos_predictor(&lossless_header_with_predictor(2)),
            Some(2)
        );
        assert_eq!(
            lossless_sos_predictor(&lossless_header_with_predictor(7)),
            Some(7)
        );
        // A codestream with no SOS answers None, never a panic.
        assert_eq!(lossless_sos_predictor(&[0xFF, 0xD8]), None);
    }

    /// P5: a predictor-2 lossless codestream is refused under .70 (SV1), which
    /// fixes the predictor at 1, and the SAME bytes are not refused by the
    /// predictor gate under .57 (Process 14 permits predictors 1..=7). The
    /// header has no scan data, so .57 fails later on the missing scan - the
    /// assertion is the error CLASS, not a successful decode.
    #[test]
    fn a_predictor_2_codestream_is_refused_for_sv1_and_not_for_57() {
        let data = build_pixeldata_with_geometry(&[lossless_header_with_predictor(2)], 4, 4, 1);

        // .70: the predictor check fires first and is a conformance refusal.
        let err = JpegLosslessSv1Codec.decode(&data).unwrap_err();
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            ".70 must refuse predictor 2 as non-conformant, got {err:?}"
        );
        assert!(
            err.to_string().contains("predictor"),
            "the refusal names the predictor: {err}"
        );

        // .57: no predictor restriction, so the gate must not fire.
        let err = JpegLosslessCodec.decode(&data).unwrap_err();
        assert!(
            !matches!(err, CodecError::NonConformantCodestream(_)),
            ".57 must not apply the SV1 predictor gate, got {err:?}"
        );
    }

    /// P2: the colour-assembly buffers are charged to the decode budget, not
    /// just the final output. A 12000x12000 three-component 16-bit frame is
    /// 864 MB decoded once - under the 1 GiB budget - but three such buffers
    /// coexist during colour assembly, so the peak is over budget and the frame
    /// is refused before the entropy decode.
    #[test]
    fn a_colour_frame_whose_assembly_buffers_exceed_the_budget_is_refused() {
        // SOF3, three components, 12000x12000, header only: the budget check
        // runs on the DECLARED geometry before any scan is parsed.
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend_from_slice(&[0xFF, 0xC3]);
        jpeg.extend_from_slice(&17u16.to_be_bytes()); // Lf = 8 + 3 * 3
        jpeg.push(8); // precision
        jpeg.extend_from_slice(&12000u16.to_be_bytes()); // Y
        jpeg.extend_from_slice(&12000u16.to_be_bytes()); // X
        jpeg.push(3); // Nf = 3
        for id in 1u8..=3 {
            jpeg.push(id);
            jpeg.push(0x11);
            jpeg.push(0);
        }
        let data = build_pixeldata_with_geometry(&[jpeg], 12000, 12000, 3);
        let err = JpegLosslessCodec.decode(&data).unwrap_err();
        assert!(
            matches!(err, CodecError::ResourceLimit(_)),
            "a colour frame whose peak exceeds the budget is a resource limit, got {err:?}"
        );
        assert!(
            err.to_string().contains("peak"),
            "the refusal explains the peak, not just the final output: {err}"
        );
    }

    /// The decoded-sample budget must be sized from the header's COMPONENT
    /// count, not from an assumed two bytes per pixel. The old `rows*cols*2`
    /// formula rejected a valid 512x512 8-bit RGB frame before its first scan
    /// was read: 786432 samples against a 589824 limit.
    ///
    /// LIMIT OF THIS GATE: it pins the arithmetic, not the wiring. Producing a
    /// real 3-component JPEG Lossless codestream needs an encoder this crate
    /// does not have, so there is no fixture that would make the decode path
    /// itself fail with a byte-count limit. The call site reads the component
    /// count from the header through this function (`decode` above), and the
    /// comment there states the crate contract; this test keeps the function
    /// from silently reverting to a constant 2, which is the value that caused
    /// the rejection.
    #[test]
    fn the_decoding_limit_counts_samples_not_bytes() {
        let (rows, columns) = (512usize, 512usize);
        let pixels = rows * columns;
        for (format, expected_components) in [
            (jpeg_decoder::PixelFormat::L8, 1usize),
            (jpeg_decoder::PixelFormat::L16, 1),
            (jpeg_decoder::PixelFormat::RGB24, 3),
            (jpeg_decoder::PixelFormat::CMYK32, 4),
        ] {
            let components = decoded_sample_count_per_pixel(format);
            assert_eq!(components, expected_components, "{format:?}");
            let limit = rows * columns * components + 64 * 1024;
            assert!(
                limit >= pixels * expected_components,
                "the limit for {format:?} admits its own sample count"
            );
        }

        // The counterexample the fix removes: two samples per pixel is below
        // what a three-component frame needs, so such a frame was refused.
        let old_limit = pixels * 2 + 64 * 1024;
        assert!(
            old_limit < pixels * 3,
            "the previous limit was below what a colour frame needs"
        );
        assert_ne!(
            decoded_sample_count_per_pixel(jpeg_decoder::PixelFormat::RGB24),
            2,
            "colour must not collapse to the monochrome-16-bit assumption"
        );
    }

    /// A four-component codestream is refused from the HEADER, before the
    /// entropy decode runs.
    ///
    /// The codestream below is a well-formed SOF3 header followed by NO scan
    /// data at all. That is deliberate: a post-decode check would first hit
    /// `jpeg-decoder`'s truncated-data error and only then look at the component
    /// count, so the error class would be `DecodeFailed` instead of the CMYK
    /// conformance refusal. The test asserts the CLASS and the wording, which is
    /// only reachable if the check runs on `read_info`'s header.
    #[test]
    fn a_four_component_codestream_is_refused_before_the_entropy_decode() {
        // SOI, then a SOF3 (lossless, 0xC3) frame header declaring 4 components
        // at 8-bit precision, then the component specs, then NO SOS.
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend_from_slice(&[0xFF, 0xC3]);
        // Lf = 8 + 3*Nf = 8 + 12 = 20, so the segment is 2 + 20 bytes.
        jpeg.extend_from_slice(&20u16.to_be_bytes());
        jpeg.push(8); // precision
        jpeg.extend_from_slice(&4u16.to_be_bytes()); // Y
        jpeg.extend_from_slice(&4u16.to_be_bytes()); // X
        jpeg.push(4); // Nf = 4 -> CMYK32
        for id in 1u8..=4 {
            jpeg.push(id); // component id
            jpeg.push(0x11); // sampling factors
            jpeg.push(0); // Tq
        }
        // No SOS and no scan data.
        // SamplesPerPixel is declared 3: the metadata reader refuses a declared
        // 4 before any codestream is examined, so declaring 4 would make the SPP
        // parser the verdict rather than the CMYK check under test.
        let data = build_pixeldata_with_geometry(&[jpeg], 4, 4, 3);
        let err = JpegLosslessCodec
            .decode(&data)
            .expect_err("a 4-component lossless codestream has no DICOM interpretation");
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "the refusal must be the CMYK conformance verdict, not a decode failure: {err:?}"
        );
        assert!(
            err.to_string().contains("four-component (CMYK)"),
            "the refusal names CMYK: {err}"
        );
    }

    #[test]
    fn extract_skips_filled_one_entry_bot() {
        // 01.09 field (ATLAS 4.70 slice): the Basic Offset Table is a
        // non-empty FIRST item (len=4, one u32 offset = 0). It must be
        // skipped - a JPEG stream never starts with 00 00 00 00.
        let frag = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let data = build_pixeldata(&[vec![0, 0, 0, 0], frag.clone()]);
        assert_eq!(extract_jpeg_data(&data).unwrap(), frag);
    }

    #[test]
    fn extract_skips_empty_bot() {
        let frag = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let data = build_pixeldata(&[vec![], frag.clone()]);
        assert_eq!(extract_jpeg_data(&data).unwrap(), frag);
    }

    #[test]
    fn extract_fragment_first_without_bot() {
        let frag = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let data = build_pixeldata(std::slice::from_ref(&frag));
        assert_eq!(extract_jpeg_data(&data).unwrap(), frag);
    }

    /// A codestream split across multiple fragments (PS3.5 A.4) must be
    /// coalesced in item order - returning only the first fragment fed the
    /// decoder a truncated stream.
    #[test]
    fn extract_coalesces_multiple_fragments() {
        let frag1 = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let frag2 = vec![0xFF, 0xDA, 0x00, 0x0C, 0x03, 0x01, 0x00, 0x02];
        let data = build_pixeldata(&[frag1.clone(), frag2.clone()]);
        let mut expected = frag1.clone();
        expected.extend_from_slice(&frag2);
        assert_eq!(extract_jpeg_data(&data).unwrap(), expected);
    }

    fn push_is(out: &mut Vec<u8>, tag: (u16, u16), text: &str) {
        out.extend_from_slice(&tag.0.to_le_bytes());
        out.extend_from_slice(&tag.1.to_le_bytes());
        out.extend_from_slice(b"IS");
        let len = if text.len().is_multiple_of(2) {
            text.len()
        } else {
            text.len() + 1
        };
        out.extend_from_slice(&(len as u16).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
        if !text.len().is_multiple_of(2) {
            out.push(b' ');
        }
    }

    /// PS3.3 C.7.6.3.1.1 lets NumberOfFrames default to 1 when absent, but a
    /// value of 3 is a statement about the file. Concatenating the item
    /// stream hands the decoder three codestreams; it stops at the first EOI
    /// and the other two are lost with no error.
    #[test]
    fn a_multiframe_value_is_refused_not_decoded_as_one_frame() {
        let frag = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let mut data = Vec::new();
        data.extend_from_slice(&[0u8; 128]);
        data.extend_from_slice(b"DICM");
        push_is(&mut data, (0x0028, 0x0002), "1 ");
        push_is(&mut data, (0x0028, 0x0008), "3");
        data.extend_from_slice(&build_pixeldata(&[frag])[132..]);

        assert_eq!(number_of_frames(&data).expect("three parses"), 3);
        let err = JpegLosslessCodec
            .decode(&data)
            .expect_err("three frames are not one image");
        let CodecError::DecodeFailed(msg) = err else {
            panic!("expected DecodeFailed");
        };
        assert!(msg.contains("multi-frame"), "{msg}");
    }

    /// An absent NumberOfFrames means one frame; a present but unparsable one
    /// does not - it is refused rather than guessed as a single image.
    ///
    /// `unwrap_or(0)` used to answer 0 for both "xx" and "0", and the `> 1`
    /// multi-frame guard admitted 0 - so a file whose own attribute is garbage
    /// decoded as a single frame with no complaint at all.
    #[test]
    fn an_unparsable_frame_count_is_not_read_as_one() {
        let mut data = Vec::new();
        data.extend_from_slice(&[0u8; 128]);
        data.extend_from_slice(b"DICM");
        push_is(&mut data, (0x0028, 0x0008), "xx");
        let err = number_of_frames(&data).expect_err("not a number is refused");
        assert!(err.to_string().contains("not a number"), "got: {err}");

        // A present "0" names no frames and is refused for its own reason.
        let mut zero = Vec::new();
        zero.extend_from_slice(&[0u8; 128]);
        zero.extend_from_slice(b"DICM");
        push_is(&mut zero, (0x0028, 0x0008), "0 ");
        let err = number_of_frames(&zero).expect_err("zero frames is malformed");
        assert!(err.to_string().contains("present but 0"), "got: {err}");

        let mut absent = Vec::new();
        absent.extend_from_slice(&[0u8; 128]);
        absent.extend_from_slice(b"DICM");
        assert_eq!(
            number_of_frames(&absent).expect("absent defaults"),
            1,
            "the PS3.3 default"
        );
    }

    /// PS3.5 7.5.1: an undefined-length sequence ends at its Sequence
    /// Delimitation Item. The local `extract_pi` walker added the 0xFFFFFFFF
    /// sentinel as a length and left the buffer, so a Photometric
    /// Interpretation placed AFTER such a sequence was reported as absent -
    /// and then defaulted to MONOCHROME2 by the caller. The shared reader
    /// tracks the sequence depth and finds the attribute.
    #[test]
    fn a_photometric_interpretation_after_an_undefined_sequence_is_found() {
        let mut data = Vec::new();
        data.extend_from_slice(&[0u8; 128]);
        data.extend_from_slice(b"DICM");
        // (0008,2112) SQ, undefined length, one defined-length item.
        data.extend_from_slice(&0x0008u16.to_le_bytes());
        data.extend_from_slice(&0x2112u16.to_le_bytes());
        data.extend_from_slice(b"SQ");
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        data.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        data.extend_from_slice(&0u32.to_le_bytes());
        // (0028,0004) CS
        data.extend_from_slice(&0x0028u16.to_le_bytes());
        data.extend_from_slice(&0x0004u16.to_le_bytes());
        data.extend_from_slice(b"CS");
        data.extend_from_slice(&8u16.to_le_bytes());
        data.extend_from_slice(b"RGB     ");

        assert_eq!(
            crate::codec::meta::find_tag_str(&data, crate::codec::TAG_PHOTOMETRIC_INTERPRETATION)
                .unwrap()
                .as_deref(),
            Some("RGB")
        );
    }

    /// The M4 regression: a MONOCHROME1 instance whose Photometric
    /// Interpretation follows an undefined-length sequence. The local walker
    /// answered `None`, and the caller's `unwrap_or` then relabelled the image
    /// MONOCHROME2 - inverting the polarity silently. The shared reader
    /// returns the declared value.
    #[test]
    fn a_monochrome1_after_an_undefined_sequence_is_not_defaulted() {
        let mut data = Vec::new();
        data.extend_from_slice(&[0u8; 128]);
        data.extend_from_slice(b"DICM");
        data.extend_from_slice(&0x0008u16.to_le_bytes());
        data.extend_from_slice(&0x2112u16.to_le_bytes());
        data.extend_from_slice(b"SQ");
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        data.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&0x0028u16.to_le_bytes());
        data.extend_from_slice(&0x0004u16.to_le_bytes());
        data.extend_from_slice(b"CS");
        data.extend_from_slice(&12u16.to_le_bytes());
        data.extend_from_slice(b"MONOCHROME1 ");

        assert_eq!(
            crate::codec::meta::find_tag_str(&data, crate::codec::TAG_PHOTOMETRIC_INTERPRETATION)
                .unwrap()
                .as_deref(),
            Some("MONOCHROME1")
        );
    }

    /// PS3.5 6.2 Table 6.2-1: UV is long-form. A walker that reads it as
    /// short-form resumes four bytes inside the header. The shared reader uses
    /// the one width-class table, so UV before the attribute cannot drift.
    #[test]
    fn the_pi_walker_treats_uv_as_long_form() {
        let mut data = Vec::new();
        data.extend_from_slice(&[0u8; 128]);
        data.extend_from_slice(b"DICM");
        data.extend_from_slice(&0x0018u16.to_le_bytes());
        data.extend_from_slice(&0x1234u16.to_le_bytes());
        data.extend_from_slice(b"UV");
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(&16u32.to_le_bytes());
        data.extend_from_slice(&[0x5A; 16]);
        data.extend_from_slice(&0x0028u16.to_le_bytes());
        data.extend_from_slice(&0x0004u16.to_le_bytes());
        data.extend_from_slice(b"CS");
        data.extend_from_slice(&8u16.to_le_bytes());
        data.extend_from_slice(b"YBR_FUL ");

        assert_eq!(
            crate::codec::meta::find_tag_str(&data, crate::codec::TAG_PHOTOMETRIC_INTERPRETATION)
                .unwrap()
                .as_deref(),
            Some("YBR_FUL")
        );
    }

    /// A header truncated inside the extended length field is a PARSE ERROR,
    /// not an absent attribute. The caller propagates `Err` rather than
    /// defaulting it to MONOCHROME2, so a broken header cannot relabel a
    /// MONOCHROME1 image.
    #[test]
    fn a_truncated_extended_header_is_not_indexed() {
        let mut data = Vec::new();
        data.extend_from_slice(&[0u8; 128]);
        data.extend_from_slice(b"DICM");
        data.extend_from_slice(&0x0028u16.to_le_bytes());
        data.extend_from_slice(&0x0004u16.to_le_bytes());
        data.extend_from_slice(b"UT");
        data.extend_from_slice(&[0, 0]); // reserved, then nothing
        assert!(
            crate::codec::meta::find_tag_str(&data, crate::codec::TAG_PHOTOMETRIC_INTERPRETATION)
                .is_err(),
            "a truncated header must be a parse error, not an absent attribute"
        );
    }

    /// M4 at the decode level: a Photometric Interpretation whose header is
    /// truncated is a PARSE ERROR, propagated as `InvalidMetadata` - the old
    /// `extract_pi().unwrap_or(MONOCHROME2)` turned the same file into a
    /// defaulted MONOCHROME2 and only failed later, in the JPEG decoder, with
    /// an unrelated reason. PixelData is placed FIRST so `extract_jpeg_data`
    /// succeeds and the PI error is the one that decides the verdict.
    #[test]
    fn a_truncated_pi_header_is_refused_not_defaulted() {
        let frag = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let mut data = build_pixeldata_with_geometry(&[frag], 4, 4, 1);
        // (0028,0004) UT header truncated inside its length field, after the
        // encapsulated PixelData so the fragment extractor succeeds first.
        data.extend_from_slice(&0x0028u16.to_le_bytes());
        data.extend_from_slice(&0x0004u16.to_le_bytes());
        data.extend_from_slice(b"UT");
        data.extend_from_slice(&[0, 0]); // reserved, then end of buffer

        let err = JpegLosslessCodec
            .decode(&data)
            .expect_err("a broken PI header is refused, not defaulted");
        assert!(
            matches!(err, CodecError::InvalidMetadata(_)),
            "the verdict must be the metadata error, got {err:?}"
        );
    }

    /// A mismatched delimiter must refuse the sequence, not unwind the wrong
    /// level.
    ///
    /// PS3.5 7.5: an Item closes at (FFFE,E00D) and a Sequence at
    /// (FFFE,E0DD). The stream here is the outer Sequence's item stream: one
    /// undefined Item, then an (FFFE,E0DD) where the Item's (FFFE,E00D)
    /// belongs. A bare `saturating_sub` counter reads that E0DD as closing the
    /// Item and the next E0DD as closing the Sequence - `true`; tracking the
    /// kind refuses the first E0DD because the level it would close is an Item.
    #[test]
    fn skip_undefined_sequence_refuses_a_mismatched_delimiter() {
        let mut buf = Vec::new();
        // (FFFE,E000) undefined-length Item.
        buf.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        buf.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // (FFFE,E0DD) - a Sequence delimiter where the Item's is required.
        buf.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        buf.extend_from_slice(&0u32.to_le_bytes());
        // A second E0DD that a bare counter would read as closing the Sequence.
        buf.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        buf.extend_from_slice(&0u32.to_le_bytes());

        let mut pos = 0;
        assert!(
            !skip_undefined_sequence(&buf, &mut pos),
            "an E0DD that would close an open Item must be refused"
        );
    }
}
