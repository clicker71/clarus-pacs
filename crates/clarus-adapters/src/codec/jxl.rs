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

#![forbid(unsafe_code)]

use jxl_oxide::JxlImage;

use super::{CodecError, DecodedPixels, DicomCodec, DicomMeta, ts_uid};

/// Decode an encapsulated DICOM object whose fragment is a JPEG XL codestream.
///
/// The fragment is the full codestream (the empty Basic Offset Table carries
/// no frame boundaries for a single-frame image, and JPEG XL permits a frame
/// split across fragments - PS3.5 A.4), so it is joined before the decoder
/// sees it, by the same walk the JPEG 2000 codec uses.
fn decode_jxl_codestream(dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
    let codestream = super::jpeg2000_native::extract_codestream(dicom_bytes)?;
    let image = JxlImage::builder()
        .read(codestream.as_slice())
        .map_err(|e| CodecError::DecodeFailed(format!("jxl parse: {e}")))?;

    let w = image.width() as usize;
    let h = image.height() as usize;
    // The codestream's own colour bit depth decides the container width, the
    // same rule the JPEG 2000 codec applies: DICOM BitsAllocated (0028,0100)
    // is the CONTAINER width - PS3.5 7.1 - so a 10-bit codestream decodes
    // into 16-bit samples and must be reported as 16, not 10.
    let bits = image.image_header().metadata.bit_depth.bits_per_sample();
    let bps = (bits.max(8) as usize).div_ceil(8);
    if bps > 2 {
        return Err(CodecError::DecodeFailed(format!(
            "Unsupported JXL bit depth: {bits} bits/sample"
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
    // representation (PS3.3 C.7.6.3.1.1/C.7.6.3.1.2, PS3.5 A.4.4), so any
    // channel selection would be arbitrary -> refuse, never guess a plane.
    let spp = super::jpeg2000_native::samples_per_pixel_of(dicom_bytes) as usize;
    if channels != spp {
        return Err(CodecError::NonConformantCodestream(format!(
            "JXL codestream has {channels} channels but SamplesPerPixel={spp}: non-conformant DICOM"
        )));
    }

    let pixels = w
        .checked_mul(h)
        .ok_or_else(|| CodecError::DecodeFailed("JXL dimensions overflow".into()))?;
    let samples = pixels
        .checked_mul(channels)
        .ok_or_else(|| CodecError::DecodeFailed("JXL sample count overflow".into()))?;

    // DecodedPixels is planar (RRR...GGG...BBB...). jxl-oxide streams
    // interleaved (RGBRGB...), so colour is de-interleaved; monochrome is a
    // single plane and passes through unchanged.
    let mut data = Vec::with_capacity(
        samples
            .checked_mul(bps)
            .ok_or_else(|| CodecError::DecodeFailed("JXL byte count overflow".into()))?,
    );
    if bps == 1 {
        let mut interleaved = vec![0u8; samples];
        let written = stream.write_to_buffer::<u8>(&mut interleaved);
        if written != samples {
            return Err(CodecError::DecodeFailed(format!(
                "JXL stream short: {written} of {samples} samples"
            )));
        }
        for c in 0..channels {
            for p in 0..pixels {
                data.push(interleaved[p * channels + c]);
            }
        }
    } else {
        let mut interleaved = vec![0u16; samples];
        let written = stream.write_to_buffer::<u16>(&mut interleaved);
        if written != samples {
            return Err(CodecError::DecodeFailed(format!(
                "JXL stream short: {written} of {samples} samples"
            )));
        }
        for c in 0..channels {
            for p in 0..pixels {
                data.extend_from_slice(&interleaved[p * channels + c].to_le_bytes());
            }
        }
    }

    Ok(DecodedPixels {
        data,
        rows: h as u16,
        columns: w as u16,
        samples_per_pixel: channels as u8,
        bits_allocated: (bps * 8) as u8,
        // PS3.3 C.7.6.3.1.1: the colour interpretation is fixed by the channel
        // count, but the grayscale polarity is NOT - a MONOCHROME1 source
        // keeps its polarity through the decode (same rule as the JPEG 2000
        // codec).
        photometric_interpretation: if channels == 3 {
            "RGB".into()
        } else {
            super::jpeg2000_native::photometric_interpretation_of(dicom_bytes)
                .filter(|pi| pi == "MONOCHROME1")
                .unwrap_or_else(|| "MONOCHROME2".into())
        },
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
        decode_jxl_codestream(dicom_bytes)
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
        decode_jxl_codestream(dicom_bytes)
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
        decode_jxl_codestream(dicom_bytes)
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::UnsupportedTransferSyntax(
            ts_uid::JXL.to_string(),
        ))
    }
}
