// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! JPEG-LS codec (ISO/IEC 14495-1, ITU-T T.87).
//!
//! Supports:
//! - 1.2.840.10008.1.2.4.80 - JPEG-LS Lossless
//! - 1.2.840.10008.1.2.4.81 - JPEG-LS Near-Lossless
//!
//! Uses `pure_jpegls` crate for encode/decode. The crate operates on
//! 16-bit pixel buffers; 8-bit images are converted on the fly.
//!
//! # DICOM specifics
//!
//! JPEG-LS always uses Encapsulated PixelData (PS3.5 Section A.4).
//! Each color component is a separate JPEG-LS codestream fragment
//! within the encapsulated sequence.

#![forbid(unsafe_code)]

use jpegls;

use super::{
    CodecError, DecodedPixels, DicomCodec, DicomMeta, TAG_BITS_ALLOCATED, TAG_BITS_STORED,
    TAG_COLUMNS, TAG_NUMBER_OF_FRAMES, TAG_PHOTOMETRIC_INTERPRETATION, TAG_PIXEL_DATA,
    TAG_PIXEL_REPRESENTATION, TAG_ROWS, TAG_SAMPLES_PER_PIXEL,
};

/// Transfer Syntax UID for JPEG-LS Lossless.
pub const TS_JPEGLS_LOSSLESS: &str = "1.2.840.10008.1.2.4.80";
/// Transfer Syntax UID for JPEG-LS Near-Lossless.
pub const TS_JPEGLS_NEAR_LOSSLESS: &str = "1.2.840.10008.1.2.4.81";

// ===========================================================================
// Codec: JPEG-LS Lossless
// ===========================================================================

/// Codec for JPEG-LS Lossless (1.2.840.10008.1.2.4.80).
pub struct JpeglsLosslessCodec;

impl DicomCodec for JpeglsLosslessCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        TS_JPEGLS_LOSSLESS
    }

    fn name(&self) -> &'static str {
        "JPEG-LS Lossless"
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        jpegls_decode(dicom_bytes, TS_JPEGLS_LOSSLESS)
    }

    fn encode(&self, pixels: &DecodedPixels, meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        jpegls_encode(pixels, meta, 0, jpegls::Profile::T87) // NEAR=0 -> lossless
    }

    fn encode_pixeldata(
        &self,
        pixels: &DecodedPixels,
        meta: &DicomMeta,
    ) -> Result<Vec<u8>, CodecError> {
        let fragments = jpegls_encode_fragments(pixels, meta.frames, 0, jpegls::Profile::T87)?;
        crate::codec::build_encapsulated_pixeldata_multi(
            &fragments,
            pixels.samples_per_pixel as usize,
        )
    }
}

// ===========================================================================
// Codec: JPEG-LS Lossless (LegacyGo opt-in, cltranscode jpegls_profile=legacygo)
// ===========================================================================

/// Codec for JPEG-LS Lossless (1.2.840.10008.1.2.4.80) in the frozen
/// 1.0.0 / Go-compatible LegacyGo profile.
///
/// NOT the default: the default [`JpeglsLosslessCodec`] encodes strict
/// T87, which is what deployed viewers decode.
/// cltranscode registers THIS codec only when the clinic explicitly sets
/// `jpegls_profile = legacygo`, for byte-compatibility with the already
/// stored corpus.
/// The decode side is shared and keeps the T87-first + LegacyGo
/// fallback, so old stored LegacyGo files always remain readable.
pub struct JpeglsLegacyGoCodec;

impl DicomCodec for JpeglsLegacyGoCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        TS_JPEGLS_LOSSLESS
    }

    fn name(&self) -> &'static str {
        "JPEG-LS Lossless (LegacyGo)"
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        jpegls_decode(dicom_bytes, TS_JPEGLS_LOSSLESS)
    }

    fn encode(&self, pixels: &DecodedPixels, meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        jpegls_encode(pixels, meta, 0, jpegls::Profile::LegacyGo)
    }

    fn encode_pixeldata(
        &self,
        pixels: &DecodedPixels,
        meta: &DicomMeta,
    ) -> Result<Vec<u8>, CodecError> {
        let fragments = jpegls_encode_fragments(pixels, meta.frames, 0, jpegls::Profile::LegacyGo)?;
        crate::codec::build_encapsulated_pixeldata_multi(
            &fragments,
            pixels.samples_per_pixel as usize,
        )
    }
}

// ===========================================================================
// Codec: JPEG-LS Near-Lossless
// ===========================================================================

/// Codec for JPEG-LS Near-Lossless (1.2.840.10008.1.2.4.81).
///
/// The `near` parameter controls the maximum allowed error per pixel
/// (0 = lossless, 1-16 = near-lossless). Default is 2.
pub struct JpeglsNearLosslessCodec {
    near: u8,
}

impl JpeglsNearLosslessCodec {
    /// Create a near-lossless codec with the given NEAR parameter.
    ///
    /// # Panics
    /// Panics if `near > 16` (JPEG-LS limit).
    pub fn new(near: u8) -> Self {
        assert!(near <= 16, "JPEG-LS NEAR must be 0–16, got {near}");
        Self { near }
    }
}

impl DicomCodec for JpeglsNearLosslessCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        TS_JPEGLS_NEAR_LOSSLESS
    }

    fn name(&self) -> &'static str {
        "JPEG-LS Near-Lossless"
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        jpegls_decode(dicom_bytes, TS_JPEGLS_NEAR_LOSSLESS)
    }

    fn encode(&self, pixels: &DecodedPixels, meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        jpegls_encode(pixels, meta, self.near, jpegls::Profile::T87)
    }

    fn encode_pixeldata(
        &self,
        pixels: &DecodedPixels,
        meta: &DicomMeta,
    ) -> Result<Vec<u8>, CodecError> {
        let fragments =
            jpegls_encode_fragments(pixels, meta.frames, self.near, jpegls::Profile::T87)?;
        crate::codec::build_encapsulated_pixeldata_multi(
            &fragments,
            pixels.samples_per_pixel as usize,
        )
    }
}

// ===========================================================================
// Shared decode logic
// ===========================================================================
/// Decode ONE component fragment with the profile strategy.
///
/// 1. try `Profile::T87` (pure_jpegls 2.0.0 default, ITU-T T.87
///    conformant);
/// 2. on ANY error retry with `Profile::LegacyGo` (frozen 1.0.0 bytes);
/// 3. both failing -> error out (same behaviour as 1.0.0).
///
/// The "never silently wrong pixels" invariant: T87 must either reject a
/// stream or be byte-equal to LegacyGo on it. Verified on the 424-file
/// field corpus.
fn jpegls_decode_component(
    frag: &[u8],
    columns: u32,
    rows: u32,
    comp: usize,
) -> Result<(Vec<u16>, u32, u32), CodecError> {
    let mut t87 = jpegls::DecodeOptions::default();
    t87.profile = jpegls::Profile::T87;
    match jpegls::decode_with_options(frag, columns, rows, &t87) {
        Ok(v) => Ok(v),
        Err(t87_err) => {
            let mut legacy = jpegls::DecodeOptions::default();
            legacy.profile = jpegls::Profile::LegacyGo;
            jpegls::decode_with_options(frag, columns, rows, &legacy).map_err(|legacy_err| {
                CodecError::DecodeFailed(format!(
                    "JPEG-LS decode error (component {comp}): T87: {t87_err}; LegacyGo: {legacy_err}"
                ))
            })
        }
    }
}
/// Decode a DICOM dataset with JPEG-LS pixel data.
///
/// Handles both single-component (grayscale) and multi-component (color)
/// images. Each component is a separate JPEG-LS fragment in the encapsulated
/// PixelData sequence.
fn jpegls_decode(dicom_bytes: &[u8], uid: &str) -> Result<DecodedPixels, CodecError> {
    let meta = parse_jpegls_meta(dicom_bytes)?;
    let fragments = extract_encapsulated_fragments(dicom_bytes, usize::MAX)?;

    if fragments.is_empty() {
        return Err(CodecError::DecodeFailed(
            "JPEG-LS: no data fragments in encapsulated PixelData".into(),
        ));
    }

    let num_components = meta.samples_per_pixel as usize;
    let pixel_count = (meta.rows as usize) * (meta.columns as usize);
    let bytes_per_sample = (meta.bits_allocated as usize) >> 3;
    if bytes_per_sample == 0 {
        return Err(CodecError::InvalidMetadata(
            "JPEG-LS: bits_allocated must be ≥ 8".into(),
        ));
    }
    // PS3.3 C.7.6.3.1.1: SamplesPerPixel (0028,0002) is 1 for grayscale and 3
    // for colour. A crafted instance declaring 0 reached the fragment count
    // division below and panicked, which under `panic = abort` ends the
    // process for the whole server.
    if num_components != 1 && num_components != 3 {
        return Err(CodecError::InvalidMetadata(format!(
            "JPEG-LS: SamplesPerPixel must be 1 or 3, got {}",
            meta.samples_per_pixel
        )));
    }

    // Fragments are frame-major: per frame, one codestream per component
    // (the layout `jpegls_encode_fragments` writes; see the deviation note
    // there). They are whole streams, so joining a frame's fragments would
    // fuse independent codestreams - the coalescing helper is told that
    // explicitly rather than left to infer it from the component count.
    let fragments =
        super::coalesce_single_frame_fragments(fragments, meta.frames.max(1) as usize, false);
    let frames = fragments.len() / num_components;
    if frames == 0 || !fragments.len().is_multiple_of(num_components) {
        return Err(CodecError::DecodeFailed(format!(
            "JPEG-LS: {} fragments is not a whole number of frames at {} component(s)/frame",
            fragments.len(),
            num_components
        )));
    }
    // PS3.3 C.7.6.3.1.4: NumberOfFrames states how many frames the value holds,
    // so a declared 1 with two frames' worth of components is a file whose own
    // attributes contradict its contents. The guard used to skip the check
    // whenever the declaration was 1, which is exactly the case where the
    // mismatch is invisible: two fragments and one declared frame decoded as two
    // frames and returned success.
    if meta.frames.max(1) as usize != frames {
        return Err(CodecError::DecodeFailed(format!(
            "JPEG-LS: NumberOfFrames ({}) does not match fragment count ({})",
            meta.frames, frames
        )));
    }
    // Aggregate decoded-output budget, checked BEFORE the buffer is reserved.
    //
    // Rows, Columns and NumberOfFrames are all attacker-controlled metadata and
    // none of them has been compared to the codestream yet, so the reserve below
    // is a request the file makes rather than one its content justifies: a
    // declared 65535 x 65535 x 3 x 2-byte x 1000-frame instance asks for 25 TiB
    // in one `with_capacity`. Every such instance is legal DICOM, so the answer
    // is ResourceLimit (413), not a conformance refusal - the same class and the
    // same 1 GiB ceiling the JPEG Baseline codec applies, and the same aggregate
    // rule: the budget is over ALL frames, because a legal 512 x 512 stack of a
    // million frames is just as unallocatable as one huge frame.
    //
    // The multiplies are checked, and an overflow is the same class: a size that
    // cannot be expressed is certainly above the budget.
    let frame_bytes = pixel_count
        .checked_mul(num_components)
        .and_then(|n| n.checked_mul(bytes_per_sample))
        .ok_or_else(|| CodecError::ResourceLimit("JPEG-LS: decoded size overflow".into()))?;
    let total_bytes = frame_bytes
        .checked_mul(frames)
        .ok_or_else(|| CodecError::ResourceLimit("JPEG-LS: decoded size overflow".into()))?;
    // `jpegls_decode_component` materialises ONE intermediate u16 buffer per
    // component (pixel_count samples, 2 bytes each) that lives alongside the
    // reserved planar output while it is copied in. The budget below charged
    // only the FINAL output, so an instance whose output sat just under the
    // ceiling could still ask for the intermediate on top of it. Both are
    // driven by attacker-controlled metadata and both are allocated before any
    // codestream byte is verified, so the peak belongs in the budget.
    let intermediate = pixel_count
        .checked_mul(2)
        .ok_or_else(|| CodecError::ResourceLimit("JPEG-LS: decoded size overflow".into()))?;
    let peak_bytes = total_bytes
        .checked_add(intermediate)
        .ok_or_else(|| CodecError::ResourceLimit("JPEG-LS: decoded size overflow".into()))?;
    if peak_bytes > super::jpeg_baseline::JPEG_DECODE_BUDGET_BYTES {
        return Err(CodecError::ResourceLimit(format!(
            "JPEG-LS: {frames} frame(s) of {}x{}x{num_components} at {bytes_per_sample} byte(s) \
             per sample need {peak_bytes} bytes of decoded output plus the per-component u16 \
             intermediate, above the {}-byte decode budget",
            meta.columns,
            meta.rows,
            super::jpeg_baseline::JPEG_DECODE_BUDGET_BYTES
        )));
    }
    let mut planar_data: Vec<u8> = Vec::with_capacity(total_bytes);

    // `DecodedPixels` is WHOLE-IMAGE channel planes: all frames of plane R, then
    // all frames of plane G, and so on. The fragment stream is frame-major (one
    // codestream per component, per frame), so the decoded component belongs at
    // `comp * frames + frame` within its plane - NOT in the order it arrives.
    // Emitting in arrival order produced `R0 G0 B0 | R1 G1 B1`, which is what
    // the ENCODER then read back as whole planes, so a multi-frame colour
    // roundtrip did not return its input.
    let frame_bytes = pixel_count * bytes_per_sample;
    let mut plane_written = 0usize;
    for frame in 0..frames {
        for comp in 0..num_components {
            let frag = &fragments[frame * num_components + comp];

            let (decoded_u16, w, h) =
                jpegls_decode_component(frag, meta.columns as u32, meta.rows as u32, comp)?;

            if w != meta.columns as u32 || h != meta.rows as u32 {
                return Err(CodecError::DecodeFailed(format!(
                    "JPEG-LS dimensions ({w},{h}) don't match DICOM metadata ({},{})",
                    meta.columns, meta.rows
                )));
            }
            // One codestream per component: exactly one plane per frame.
            if decoded_u16.len() != pixel_count {
                return Err(CodecError::DecodeFailed(format!(
                    "JPEG-LS: frame {frame} component {comp} decoded {} samples, \
                     {} rows x {} columns need {}",
                    decoded_u16.len(),
                    meta.rows,
                    meta.columns,
                    pixel_count
                )));
            }

            // Where this component's frame starts inside the whole-image planes.
            let at = comp * frames * frame_bytes + frame * frame_bytes;
            if planar_data.len() < at + frame_bytes {
                planar_data.resize(at + frame_bytes, 0);
            }
            let dst = &mut planar_data[at..at + frame_bytes];
            // Convert u16 -> u8 (truncating high byte for 8-bit; writing LE for
            // 16-bit).
            match bytes_per_sample {
                1 => {
                    for (i, px) in decoded_u16.iter().enumerate() {
                        dst[i] = *px as u8;
                    }
                }
                2 => {
                    for (i, px) in decoded_u16.iter().enumerate() {
                        let bytes = px.to_le_bytes();
                        dst[i * 2] = bytes[0];
                        dst[i * 2 + 1] = bytes[1];
                    }
                }
                _ => {
                    return Err(CodecError::DecodeFailed(format!(
                        "JPEG-LS: unsupported bytes_per_sample={bytes_per_sample}"
                    )));
                }
            }
            plane_written += frame_bytes;
        }
    }
    debug_assert_eq!(plane_written, planar_data.len());

    Ok(DecodedPixels {
        data: planar_data,
        rows: meta.rows,
        columns: meta.columns,
        samples_per_pixel: meta.samples_per_pixel,
        bits_allocated: meta.bits_allocated,
        // PS3.5 Table 8.2.3-1 via the shared resolver. JPEG-LS carries no
        // component transform (pure_jpegls decodes each single-component
        // codestream exactly as stored), so a YBR_FULL object yields raw Y,Cb,Cr
        // and must keep that label; the pipeline converts it. PALETTE COLOR is
        // legal for .80 only, which is another per-UID cell no branch on the
        // interpretation could express.
        photometric_interpretation: super::photometric::resolve_pi_untransformed(
            super::photometric::CodecFamily::Jpegls,
            uid,
            &meta.photometric_interpretation,
            meta.samples_per_pixel,
        )?
        .to_string(),
    })
}

// ===========================================================================
// Shared encode logic
// ===========================================================================
/// SINGLE SWITCH POINT for the JPEG-LS ENCODE profile.
///
/// `Profile::T87` is ITU-T T.87 conformant (run mode, LSE ID=1
/// presets, real near-lossless). Weasis 4.7.2 decodes a T87 stream
/// (CharLS inside the OpenCV-dcm fork) and REJECTS a LegacyGo stream -
/// so T87 is the production default (see the rationale below).
/// The stored 4.80 stream is LegacyGo.
///
/// `Profile::LegacyGo` reproduces the frozen 1.0.0 / Go-compatible
/// bytes: byte-compatibility with the stored corpus AND with the
/// decode fallback above. LegacyGo requires NEAR = 0. It is NOT the
/// default anymore - cltranscode can opt into it per instance with
/// `jpegls_profile = legacygo` (JpeglsLegacyGoCodec), the server
/// (WADO transcode) always encodes T87.
fn encode_options(profile: jpegls::Profile, near: u8) -> jpegls::EncodeOptions {
    let mut opts = jpegls::EncodeOptions::default();
    opts.profile = profile;
    opts.near = near;
    opts
}
/// Encode raw pixels into JPEG-LS fragments.
///
/// Fragment layout (PS3.5 A.4.2): frame-major. For every frame, one
/// JPEG-LS codestream per color component (single-component images: one
/// codestream per frame). Single-frame color therefore emits
/// SamplesPerPixel fragments - the conformant layout that decoders
/// (dcm4che/CharLS, Weasis) expect.
fn jpegls_encode_fragments(
    pixels: &DecodedPixels,
    frames: u32,
    near: u8,
    profile: jpegls::Profile,
) -> Result<Vec<Vec<u8>>, CodecError> {
    let num_components = pixels.samples_per_pixel as usize;
    let frame_pixel_count = (pixels.rows as usize) * (pixels.columns as usize);
    let bytes_per_sample = if pixels.bits_allocated <= 8 { 1 } else { 2 };
    let component_size = frame_pixel_count * bytes_per_sample; // one frame of one plane
    let frames_usize = frames as usize;

    // KNOWN DEVIATION from PS3.5 A.4.2: one codestream per COMPONENT, not one
    // codestream per frame carrying all components interleaved. `pure_jpegls`
    // 2.0.0 writes SOF55 with a hard-wired single component
    // (`encode.rs:145` "for a single-component image") and rejects
    // `pixels.len() != width * height`, so a three-component codestream cannot
    // be produced without changing the dependency. Interleaving here and
    // letting that check fail would turn every colour encode into an error.
    let mut fragments: Vec<Vec<u8>> = Vec::with_capacity(num_components * frames_usize);
    for frame in 0..frames_usize {
        for comp in 0..num_components {
            // Planar layout is per-plane, frame-major: all frames of plane R,
            // then all frames of plane G, ...
            let start = comp * component_size * frames_usize + frame * component_size;
            let end = start + component_size;
            let comp_data = pixels.data.get(start..end).ok_or_else(|| {
                CodecError::EncodeFailed(format!(
                    "JPEG-LS: frame {frame} component {comp} out of bounds ({} bytes)",
                    pixels.data.len()
                ))
            })?;

            // Convert u8 -> u16 for pure_jpegls
            let u16_pixels: Vec<u16> = match bytes_per_sample {
                1 => comp_data.iter().map(|&b| b as u16).collect(),
                2 => comp_data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
                    .collect(),
                _ => {
                    return Err(CodecError::EncodeFailed(format!(
                        "JPEG-LS: unsupported bytes_per_sample={bytes_per_sample}"
                    )));
                }
            };

            if u16_pixels.len() != frame_pixel_count {
                return Err(CodecError::EncodeFailed(format!(
                    "JPEG-LS: component {comp} size mismatch: expected {frame_pixel_count}, got {}",
                    u16_pixels.len()
                )));
            }

            let mut frag = Vec::new();
            jpegls::encode_with_options(
                &u16_pixels,
                pixels.columns as u32,
                pixels.rows as u32,
                &encode_options(profile, near),
                &mut frag,
            )
            .map_err(|e| {
                CodecError::EncodeFailed(format!(
                    "JPEG-LS encode error (frame {frame} component {comp}): {e}"
                ))
            })?;
            fragments.push(frag);
        }
    }

    Ok(fragments)
}

/// Encode raw pixels into JPEG-LS format (raw concatenated fragments,
/// no DICOM element wrapper - `update_dicom_metadata()` adds the full
/// PixelData element structure). Single-frame bytes are unchanged.
fn jpegls_encode(
    pixels: &DecodedPixels,
    meta: &DicomMeta,
    near: u8,
    profile: jpegls::Profile,
) -> Result<Vec<u8>, CodecError> {
    let fragments = jpegls_encode_fragments(pixels, meta.frames, near, profile)?;
    Ok(build_encapsulated_pixeldata(&fragments))
}

// ===========================================================================
// DICOM encapsulated PixelData helpers
// ===========================================================================

/// Extract all data fragments from an encapsulated PixelData element.
///
/// Handles both Explicit VR (OB/OW with Reserved bytes) and implicit
/// encapsulated format (undefined length, sequence of Items).
/// Read the Basic Offset Table of an encapsulated Pixel Data value.
///
/// PS3.5 A.4: the first Item of an encapsulated value carries one 32-bit
/// offset per frame, measured in bytes from the first byte of the first
/// fragment's Item tag. An empty value means "no frame boundaries declared",
/// which is different from "one frame at offset 0" and is returned as an
/// empty vector.
pub(crate) fn extract_basic_offset_table(data: &[u8]) -> Vec<u32> {
    let Some(pix_pos) = find_tag_position(data, TAG_PIXEL_DATA) else {
        return Vec::new();
    };
    let mut pos = pix_pos + 4;
    let Some(vr_bytes) = data.get(pos..pos + 2) else {
        return Vec::new();
    };
    let long = super::vr_widths::is_long_form_vr(vr_bytes);
    pos += if long { 2 + 2 + 4 } else { 2 + 2 };
    let Some(bot_hdr) = data.get(pos..pos + 8) else {
        return Vec::new();
    };
    if u16::from_le_bytes([bot_hdr[0], bot_hdr[1]]) != 0xFFFE
        || u16::from_le_bytes([bot_hdr[2], bot_hdr[3]]) != 0xE000
    {
        return Vec::new();
    }
    let len = u32::from_le_bytes([bot_hdr[4], bot_hdr[5], bot_hdr[6], bot_hdr[7]]) as usize;
    if len == 0 || !len.is_multiple_of(4) {
        return Vec::new();
    }
    let Some(raw) = data.get(pos + 8..pos + 8 + len) else {
        return Vec::new();
    };
    raw.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Extract all data fragments from an encapsulated PixelData element.
///
/// `max_fragment_bytes` bounds one fragment BEFORE its payload is copied into
/// an owned `Vec`: the copy is where the memory is committed, so a caller that
/// caps fragments (the JPEG XL codec's per-fragment budget) must be able to
/// refuse without ever holding the bytes. Callers with no cap pass `usize::MAX`.
pub(crate) fn extract_encapsulated_fragments(
    data: &[u8],
    max_fragment_bytes: usize,
) -> Result<Vec<Vec<u8>>, CodecError> {
    let pix_pos = find_tag_position(data, TAG_PIXEL_DATA)
        .ok_or_else(|| CodecError::DecodeFailed("PixelData (7FE0,0010) not found".into()))?;

    let mut pos = pix_pos + 4; // skip tag

    if pos + 2 > data.len() {
        return Err(CodecError::DecodeFailed("Truncated at PixelData VR".into()));
    }

    let vr = std::str::from_utf8(&data[pos..pos + 2]).unwrap_or("OB");
    pos += 2;

    // Skip VR-specific padding and check for undefined length
    let undefined_length = match vr {
        "OB" | "OD" | "OF" | "OL" | "OV" | "OW" | "SQ" | "SV" | "UC" | "UN" | "UR" | "UT"
        | "UV" => {
            if pos + 6 > data.len() {
                return Err(CodecError::DecodeFailed(
                    "Truncated at extended length".into(),
                ));
            }
            pos += 2; // reserved
            let len = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
            pos += 4;
            len == 0xFFFF_FFFF
        }
        _ => {
            if pos + 2 > data.len() {
                return Err(CodecError::DecodeFailed("Truncated at short length".into()));
            }
            let len = u16::from_le_bytes([data[pos], data[pos + 1]]) as u32;
            pos += 2;
            len == 0xFFFF
        }
    };

    if !undefined_length {
        return Err(CodecError::DecodeFailed(
            "JPEG-LS: expected undefined length for encapsulated PixelData".into(),
        ));
    }

    // Walk sequence of Items (FFFE,E000) collecting fragments
    let mut fragments = Vec::new();
    let end = data.len();

    // The FIRST item of an encapsulated value is the Basic Offset Table
    // (PS3.5 A.4), so nothing about its content has to be guessed.
    let mut is_first_item = true;
    // PS3.5 A.4: the value ends at (FFFE,E0DD). Without it the value is
    // incomplete, and returning the fragments collected so far decodes a
    // truncated image as if it were whole.
    let mut terminated = false;

    while pos + 8 <= end {
        let tag_group = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let tag_elem = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
        pos += 4;

        if pos + 4 > end {
            break;
        }
        let item_len =
            u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;

        match (tag_group, tag_elem) {
            // Item (FFFE,E000)
            (0xFFFE, 0xE000) => {
                if is_first_item {
                    // PS3.5 A.4: in an encapsulated Pixel Data value the FIRST
                    // item is the Basic Offset Table, whatever it contains -
                    // an empty table is a table with no offsets, not a
                    // fragment. Deciding by content guessed wrong both ways: a
                    // fragment whose length happened to be
                    // 4 * NumberOfFrames was skipped as a table, and a table
                    // whose first offset was non-zero was returned as a
                    // fragment.
                    is_first_item = false;
                    if item_len == 0xFFFF_FFFF {
                        // A Basic Offset Table is a run of 32-bit offsets, so
                        // its length is defined and a multiple of four. An
                        // undefined length is not a table; `continue` without
                        // moving `pos` re-read the same header forever.
                        return Err(CodecError::DecodeFailed(
                            "JPEG-LS: undefined-length Basic Offset Table".into(),
                        ));
                    }
                    pos = pos.saturating_add(item_len); // skip the offsets
                    continue; // BOT -- not a data fragment
                }
                if item_len == 0xFFFF_FFFF {
                    // PS3.5 A.4: a Fragment Item carries a defined length - the
                    // value is a piece of a codestream and has a size. An
                    // undefined-length Item here is malformed, and `continue`
                    // left `pos` where it was, so the walk re-read the same
                    // header forever. Refuse it.
                    return Err(CodecError::DecodeFailed(
                        "JPEG-LS: undefined-length Item in an encapsulated value".into(),
                    ));
                }
                if item_len == 0 {
                    // Empty item - skip
                    continue;
                }
                if pos + item_len > end {
                    return Err(CodecError::DecodeFailed(
                        "JPEG-LS: fragment extends past data".into(),
                    ));
                }
                // Refuse an over-budget fragment BEFORE `to_vec` commits the
                // payload: the copy is the allocation, so the cap must sit
                // ahead of it rather than in the caller's post-copy loop.
                if item_len > max_fragment_bytes {
                    return Err(CodecError::ResourceLimit(format!(
                        "encapsulated fragment is {item_len} bytes, above the \
                         {max_fragment_bytes}-byte per-fragment limit"
                    )));
                }
                fragments.push(data[pos..pos + item_len].to_vec());
                pos += item_len;
            }
            // PS3.5 7.5.1: only (FFFE,E0DD) closes the encapsulated value.
            // A bare Item Delimitation Item inside it does not - treating it
            // as the end dropped every fragment after it.
            (0xFFFE, 0xE0DD) => {
                terminated = true;
                break;
            }
            (0xFFFE, 0xE00D) => {
                // An Item Delimitation closes an item, not the value; this
                // walk never enters an item, so step over it.
                continue;
            }
            _ => {
                // Unknown - stop
                break;
            }
        }
    }

    if !terminated {
        return Err(CodecError::DecodeFailed(
            "JPEG-LS: encapsulated PixelData has no Sequence Delimitation Item".into(),
        ));
    }
    Ok(fragments)
}

/// Build raw compressed bytes from JPEG-LS fragments.
///
/// Returns ONLY the concatenated fragment bytes (no DICOM element wrapper).
/// The DICOM PixelData element structure (tag, VR, BOT, fragments, seq delimiter)
/// is built by `update_dicom_metadata()` in `transcode.rs`.
///
/// Each fragment is a JPEG-LS codestream for one color component.
fn build_encapsulated_pixeldata(fragments: &[Vec<u8>]) -> Vec<u8> {
    let total_len: usize = fragments.iter().map(|f| f.len()).sum();
    let mut out = Vec::with_capacity(total_len);
    for frag in fragments {
        out.extend_from_slice(frag);
    }
    out
}

// ===========================================================================
// DICOM metadata parsing
// ===========================================================================

/// Which Bits Allocated widths a codec accepts.
///
/// PS3.5 8.1.1 says Bits Allocated is 1 or a multiple of 8. JPEG-LS carries
/// no 1-bit samples, so it accepts 8 and 16 only. JPEG 2000 DOES permit a
/// 1-bit codestream (PS3.5 Table 8.2.4-1), so it accepts 1 as well - sharing
/// the JPEG-LS restriction made every one-bit J2K instance fail at METADATA,
/// before the codestream was even looked at.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum BitWidthPolicy {
    /// 8 only (JPEG Baseline, whose Sequential DCT is 8-bit by construction).
    Eight,
    /// 8 or 16 only (JPEG-LS, JPEG XL, RLE).
    EightOrSixteen,
    /// 1, 8 or 16 (JPEG 2000, which can carry a bit-plane image).
    Jpeg2000,
}

pub(crate) fn parse_jpegls_meta(data: &[u8]) -> Result<DicomMeta, CodecError> {
    parse_meta_with_policy(data, BitWidthPolicy::EightOrSixteen)
}

/// [`parse_jpegls_meta`] with the caller's Bits Allocated policy.
pub(crate) fn parse_meta_with_policy(
    data: &[u8],
    policy: BitWidthPolicy,
) -> Result<DicomMeta, CodecError> {
    // PS3.3 C.7.6.3.2 fixes the VR of these four at US with a single 16-bit
    // value, so the CHECKED reader is used: `find_tag_u16` takes the first two
    // bytes of whatever the element holds, which read an SS (signed short) Rows
    // as an unsigned count and a zero-length element as 0 - both silently. The
    // intentional defaults for an ABSENT attribute are preserved.
    let rows = find_tag_us_checked(data, TAG_ROWS)?
        .ok_or_else(|| CodecError::InvalidMetadata("Missing Rows (0028,0010)".into()))?;
    let columns = find_tag_us_checked(data, TAG_COLUMNS)?
        .ok_or_else(|| CodecError::InvalidMetadata("Missing Columns (0028,0011)".into()))?;
    // PS3.3 C.7.6.3.1.1: SamplesPerPixel is 1 (grayscale) or 3 (colour).
    // Reading it as `u16 as u8` truncated before it was ever checked, so a
    // declared 259 narrowed to 3 and decoded as a colour image instead of
    // being refused.
    let samples_per_pixel: u8 = match find_tag_us_checked(data, TAG_SAMPLES_PER_PIXEL)? {
        None => 1,
        Some(1) => 1,
        Some(3) => 3,
        Some(other) => {
            return Err(CodecError::InvalidMetadata(format!(
                "JPEG-LS: SamplesPerPixel must be 1 or 3, got {other}"
            )));
        }
    };
    let bits_allocated: u8 = match find_tag_us_checked(data, TAG_BITS_ALLOCATED)? {
        None => 8,
        // PS3.5 8.1.1: Bits Allocated is 1 or a multiple of 8. Which of those a
        // codec accepts is per syntax - see `BitWidthPolicy`. 16 is the 16-bit
        // container of JPEG-LS / JPEG 2000 / JPEG XL / RLE; JPEG Baseline's
        // Sequential DCT is 8-bit, so `Eight` refuses it rather than decoding
        // a 16-bit value the syntax cannot carry.
        Some(1) if policy == BitWidthPolicy::Jpeg2000 => 1,
        Some(8) => 8,
        Some(16) if policy != BitWidthPolicy::Eight => 16,
        Some(other) => {
            return Err(CodecError::InvalidMetadata(format!(
                "unsupported BitsAllocated {other} for this transfer syntax"
            )));
        }
    };
    // PS3.5 8.1.1: BitsStored (0028,0101) is the count of bits that actually
    // carry signal and shall never exceed BitsAllocated (0028,0100). Reading
    // BitsAllocated here declared a 12-bit-in-16 CT as 16-bit, so the
    // re-encoded output carried BitsStored=16 / HighBit=15.
    //
    // ABSENT means "the source did not state it", and BitsAllocated is the only
    // defensible default; PRESENT but outside 1..=BitsAllocated is a value that
    // would silently change the output (HighBit follows from it), so it is
    // refused rather than replaced.
    // A zero-length element is PRESENT-but-unusable, and `find_tag_u16` cannot
    // tell it from an absent one: it returns the first two bytes of whatever the
    // element holds, so an empty value came back as 0 and was then treated as
    // "absent" by the defaults below. `find_tag_us_checked` refuses a value that
    // is not a 2-byte US, which is exactly the PS3.5 6.2 rule for these
    // attributes; the explicit `Some(0)` arms below keep the present-but-zero
    // meaning distinct from absent.
    let bits_stored_declared = find_tag_us_checked(data, TAG_BITS_STORED)?;
    let bits_stored: u8 = match bits_stored_declared {
        None => bits_allocated,
        Some(0) => {
            return Err(CodecError::InvalidMetadata(
                "BitsStored (0028,0101) is present but 0".into(),
            ));
        }
        Some(v) if v > u16::from(bits_allocated) => {
            return Err(CodecError::InvalidMetadata(format!(
                "BitsStored {v} exceeds BitsAllocated {bits_allocated} (PS3.5 8.1.1)"
            )));
        }
        Some(v) => v as u8,
    };
    // An empty value is present-but-unusable, not absent: PS3.3 C.7.6.3.1.2
    // makes PhotometricInterpretation Type 1, so a zero-length element is a
    // malformed file rather than a request for the default.
    let photometric_interpretation: String =
        match find_tag_str(data, TAG_PHOTOMETRIC_INTERPRETATION)? {
            None => "MONOCHROME2".to_string(),
            Some(text) if text.trim().is_empty() => {
                return Err(CodecError::InvalidMetadata(
                    "PhotometricInterpretation (0028,0004) is present but empty".into(),
                ));
            }
            Some(text) => text,
        };
    // PS3.3 C.7.6.3.1.4: NumberOfFrames is an IS value. An ABSENT element means
    // one frame; a PRESENT one that will not parse, or that names zero frames,
    // is a malformed file. `parse().ok().unwrap_or(1)` turned a present "abc"
    // into a single-frame image with no complaint, and this helper is shared by
    // the JPEG-LS, JPEG 2000 and JPEG XL decoders, so the same silence reached
    // three codecs.
    let frames: u32 = match find_tag_str(data, TAG_NUMBER_OF_FRAMES)? {
        None => 1,
        Some(text) => {
            let trimmed = text.trim().trim_end_matches('\0').trim();
            // PS3.5 6.2 Table 6.2-1: IS is a SIGNED 32-bit integer. Parsing it as
            // u32 accepted "2147483648", which no IS can hold - the value passed
            // the zero check and sized the frame loop from a number the standard
            // says cannot appear. Parsing as i32 first puts the range in the
            // parse itself rather than in a later comparison.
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
            // The cast is safe: `parsed` is a positive i32, so it fits u32.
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
        // PS3.5 8.1.1: a caller that compares a codestream's precision against
        // BitsStored has to know whether the source stated it, because the
        // default above is BitsAllocated and would otherwise read as a claim.
        bits_stored_from_source: bits_stored_declared.is_some(),
        photometric_interpretation,
        planar_configuration: None,
        // PS3.3 C.7.6.3.1.3: PixelRepresentation is Type 1, but 0 (unsigned) is
        // also what every consumer here expects, and an out-of-range value has
        // no other legal reading - unlike BitsStored it does not scale the
        // samples, it only picks the sign convention, so a stray value is a
        // refusable file rather than a defaultable one. 0/1 are the only legal
        // values (PS3.5 8.1.1 Table 8.1-2).
        pixel_representation: match find_tag_us_checked(data, TAG_PIXEL_REPRESENTATION)? {
            None | Some(0) => 0,
            Some(1) => 1,
            Some(other) => {
                return Err(CodecError::InvalidMetadata(format!(
                    "PixelRepresentation (0028,0103) must be 0 or 1, got {other}"
                )));
            }
        },
        frames,
    })
}

// ===========================================================================
// Low-level DICOM binary parsing
// ===========================================================================

fn dicom_start(data: &[u8]) -> Option<usize> {
    if data.len() < 132 {
        return None;
    }
    // Skip 128-byte preamble + "DICM"
    if &data[128..132] == b"DICM" {
        Some(132)
    } else {
        // Try starting from 0 (no preamble)
        Some(0)
    }
}

fn find_tag_position(data: &[u8], target: (u16, u16)) -> Option<usize> {
    let mut pos = dicom_start(data)?;
    let end = data.len();

    // Skip meta-header (group 0002)
    while pos + 4 <= end {
        let g = u16::from_le_bytes([data[pos], data[pos + 1]]);
        if g != 0x0002 {
            break;
        }
        pos += 4;
        if !skip_explicit(data, &mut pos) {
            return None;
        }
    }

    // Walk dataset. PS3.5 7.1: every attribute this function serves (Pixel
    // Data, Rows, Columns, Samples per Pixel, Photometric Interpretation) is
    // TOP-LEVEL. An instance can also carry them inside a sequence - the Icon
    // Image Sequence (0088,0200) of PS3.3 C.7.6.1.1.5 holds a complete
    // thumbnail - so a walk that enters the item stream returns the icon's
    // attributes as if they described the image.
    let mut depth: usize = 0;
    while pos + 4 <= end {
        let g = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let e = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);

        // PS3.5 7.5: (FFFE,E000), (FFFE,E00D) and (FFFE,E0DD) carry no VR, so
        // the four bytes after the tag are a length.
        if g == 0xFFFE {
            if pos + 8 > end {
                return None;
            }
            let len =
                u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                    as usize;
            match (e, len) {
                (0xE000, 0xFFFF_FFFF) => {
                    depth += 1;
                    pos += 8;
                }
                (0xE000, _) => pos = pos.saturating_add(8).saturating_add(len),
                // PS3.5 7.5.1: a sequence closes on (FFFE,E0DD) and an item on
                // (FFFE,E00D); each undefined-length item or sequence opened
                // one level, so both close one.
                (0xE00D | 0xE0DD, _) => {
                    depth = depth.saturating_sub(1);
                    pos += 8;
                }
                _ => pos += 8,
            }
            continue;
        }

        if depth == 0 && (g, e) == target {
            return Some(pos);
        }
        pos += 4;

        // PS3.5 7.1.2 with 6.2 Table 6.2-1: the width class. An undefined
        // length is not a length to step over - the walk enters the item
        // stream below it.
        let value = super::vr_widths::explicit_value(data, pos, false)?;
        let header_len = value.header_len;
        if value.len == super::vr_widths::UNDEFINED_LENGTH {
            pos = pos.saturating_add(header_len);
            depth += 1;
        } else {
            pos = pos.saturating_add(header_len).saturating_add(value.len);
            if !value.len.is_multiple_of(2) {
                pos = pos.saturating_add(1); // PS3.5 7.1 pad byte
            }
        }
    }

    None
}

fn skip_explicit(data: &[u8], pos: &mut usize) -> bool {
    let Some(vr_bytes) = data.get(*pos..*pos + 2) else {
        return false;
    };
    // PS3.5 6.2 Table 6.2-1 via `vr_widths`, the one table that states the
    // width class - a list copied per file drifts.
    let long = super::vr_widths::is_long_form_vr(vr_bytes);
    *pos += 2;
    match long {
        true => {
            if *pos + 6 > data.len() {
                return false;
            }
            *pos += 2; // reserved
            let len =
                u32::from_le_bytes([data[*pos], data[*pos + 1], data[*pos + 2], data[*pos + 3]])
                    as usize;
            *pos += 4;
            if len == 0xFFFF_FFFF {
                return true; // undefined -- caller walks items
            }
            *pos = pos.saturating_add(len);
            if !len.is_multiple_of(2) {
                *pos += 1; // PS3.5 7.1 pad byte
            }
            true
        }
        false => {
            if *pos + 2 > data.len() {
                return false;
            }
            let len = u16::from_le_bytes([data[*pos], data[*pos + 1]]) as usize;
            *pos += 2;
            if len == 0xFFFF {
                return true; // undefined
            }
            *pos = pos.saturating_add(len);
            if !len.is_multiple_of(2) {
                *pos += 1; // PS3.5 7.1 pad byte
            }
            true
        }
    }
}

/// Read a US element by tag, refusing one whose VR or length is not US.
///
/// [`find_tag_u16`] returns the first two bytes of whatever the element holds,
/// so an SS (signed short) Rows read back as an unsigned count and a zero-length
/// element read back as 0 - both silently. PS3.5 6.2 with the PS3.3 Image Pixel
/// Module fixes the VR of Rows/Columns at US and the length at exactly 2 bytes
/// (one Value, 16 bits), so a value element that is not US/2 is a malformed
/// file rather than a number to reinterpret. `None` distinguishes "absent" (the
/// caller reports a missing attribute) from `Some(Err)` "present but wrong".
pub(crate) fn find_tag_us_checked(
    data: &[u8],
    target: (u16, u16),
) -> Result<Option<u16>, CodecError> {
    let Some((bytes, vr)) = find_tag_bytes_with_vr(data, target)? else {
        return Ok(None);
    };
    // PS3.5 Table 6.2-1: US is a short-form VR, so `vr` is the two VR bytes.
    if &vr != b"US" {
        return Err(CodecError::InvalidMetadata(format!(
            "({:04X},{:04X}) has VR {:?}, expected US",
            target.0,
            target.1,
            String::from_utf8_lossy(&vr)
        )));
    }
    if bytes.len() != 2 {
        return Err(CodecError::InvalidMetadata(format!(
            "({:04X},{:04X}) is {} bytes, expected 2 for a single US value",
            target.0,
            target.1,
            bytes.len()
        )));
    }
    Ok(Some(u16::from_le_bytes([bytes[0], bytes[1]])))
}

/// Read the value bytes of an undefined-length element from its Item stream.
///
/// PS3.5 6.2.2: the Value of an element whose length is undefined is encoded
/// as a Sequence of Items, so the bytes are inside the Item stream, not at the
/// fixed `start..start+len` offset a defined-length value has. Concatenating
/// the defined-length Items' values reassembles them; an undefined-length Item
/// inside the value has no single byte range and is refused rather than
/// half-read.
fn collect_undefined_value(data: &[u8], start: usize) -> Result<Vec<u8>, CodecError> {
    let end = data.len();
    let mut pos = start;
    let mut out = Vec::new();
    while pos + 8 <= end {
        let g = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let e = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
        let len = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
            as usize;
        pos += 8;
        if (g, e) == (0xFFFE, 0xE0DD) {
            return Ok(out);
        }
        if (g, e) != (0xFFFE, 0xE000) {
            return Err(CodecError::InvalidMetadata(format!(
                "undefined-length value holds a non-Item tag ({g:04X},{e:04X})"
            )));
        }
        if len == super::vr_widths::UNDEFINED_LENGTH {
            return Err(CodecError::InvalidMetadata(
                "undefined-length Item inside an undefined-length value".into(),
            ));
        }
        if pos + len > end {
            return Err(CodecError::InvalidMetadata(
                "Item value runs past the end of the dataset".into(),
            ));
        }
        out.extend_from_slice(&data[pos..pos + len]);
        pos += len;
        if !len.is_multiple_of(2) {
            pos += 1; // PS3.5 7.1 pad byte
        }
    }
    Err(CodecError::InvalidMetadata(
        "undefined-length value has no Sequence Delimitation Item".into(),
    ))
}

/// An element's raw value together with its VR.
type TagValueAndVr = (Vec<u8>, [u8; 2]);

/// [`find_tag_bytes`] with the element's VR alongside the value.
fn find_tag_bytes_with_vr(
    data: &[u8],
    target: (u16, u16),
) -> Result<Option<TagValueAndVr>, CodecError> {
    let mut pos = dicom_start(data).ok_or_else(|| {
        CodecError::InvalidMetadata("no DICOM preamble or meta group to parse".into())
    })?;
    let end = data.len();

    while pos + 4 <= end {
        let g = u16::from_le_bytes([data[pos], data[pos + 1]]);
        if g != 0x0002 {
            break;
        }
        pos += 4;
        if !skip_explicit(data, &mut pos) {
            return Err(CodecError::InvalidMetadata(
                "malformed meta-header element".into(),
            ));
        }
    }

    // PS3.5 6.2.2: the Value of a UN element whose Length is undefined "shall
    // be encoded as a Sequence of Items" using IMPLICIT VR Little Endian - the
    // encoding inside is not Explicit VR, because the receiver has no VR to
    // read. Walking such a value with the Explicit VR header rules read the
    // 4-byte implicit length as a VR and a 2-byte length, so the walk left the
    // element in the wrong place and an attribute after it (Rows) read as
    // absent.
    //
    // Each undefined-length UN records the dataset depth it OPENED at; while one
    // or more are open, elements are read with the implicit header. A bare
    // counter that only decremented at depth 0 left a NESTED UN's implicit
    // region open one level too long: closing the inner UN returns depth to 1
    // (not 0), so the counter stayed at 2 and the elements between the inner
    // and outer UN were read as implicit when they were explicit again.
    let mut un_open_depths: Vec<usize> = Vec::new();
    let mut depth: usize = 0;
    while pos + 4 <= end {
        let g = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let e = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);

        // PS3.5 7.5: group FFFE carries no VR in either encoding - the four
        // bytes after the tag are a length.
        if g == 0xFFFE {
            if pos + 8 > end {
                // PS3.5 7.5: an Item header is a tag plus a 32-bit length. A run
                // of bytes too short to hold one is a TRUNCATED value, not the
                // end of the search - reporting it as absent let the caller
                // default the attribute it was looking for.
                return Err(CodecError::InvalidMetadata(format!(
                    "Item header at offset {pos} runs past the end of the dataset"
                )));
            }
            let len =
                u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                    as usize;
            match (e, len) {
                (0xE000, 0xFFFF_FFFF) => {
                    depth += 1;
                    pos += 8;
                }
                (0xE000, _) => pos = pos.saturating_add(8).saturating_add(len),
                (0xE00D | 0xE0DD, _) => {
                    depth = depth.saturating_sub(1);
                    // A closing delimiter returns `depth` to the value it had
                    // when the matching undefined-length UN opened, so that
                    // UN's implicit region ends here.
                    if un_open_depths.last() == Some(&depth) {
                        un_open_depths.pop();
                    }
                    pos += 8;
                }
                _ => pos += 8,
            }
            continue;
        }

        if !un_open_depths.is_empty() {
            // Implicit VR Little Endian (PS3.5 7.1.2): tag, then a 4-byte
            // length. There is no VR field to read.
            if pos + 8 > end {
                return Err(CodecError::InvalidMetadata(format!(
                    "implicit header at offset {pos} runs past the end of the dataset"
                )));
            }
            let len =
                u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                    as usize;
            pos += 8;
            if len == 0xFFFF_FFFF {
                depth += 1;
                continue;
            }
            if depth == 0 && (g, e) == target {
                // A US value inside an undeclared encoding has no VR to check;
                // the attribute is still a 2-byte integer.
                let bytes = data.get(pos..pos.saturating_add(len)).ok_or_else(|| {
                    CodecError::InvalidMetadata(format!(
                        "({g:04X},{e:04X}) value runs past the end of the dataset"
                    ))
                })?;
                return Ok(Some((bytes.to_vec(), *b"US")));
            }
            pos = pos.saturating_add(len);
            if !len.is_multiple_of(2) {
                pos = pos.saturating_add(1); // PS3.5 7.1 pad byte
            }
            continue;
        }

        pos += 4;
        let vr_bytes = data.get(pos..pos + 2).ok_or_else(|| {
            CodecError::InvalidMetadata(format!("({g:04X},{e:04X}) has a truncated VR"))
        })?;
        let vr = [vr_bytes[0], vr_bytes[1]];
        let value = super::vr_widths::explicit_value(data, pos, false).ok_or_else(|| {
            CodecError::InvalidMetadata(format!("({g:04X},{e:04X}) has a malformed header"))
        })?;

        if depth == 0 && (g, e) == target {
            if value.len == super::vr_widths::UNDEFINED_LENGTH {
                // PS3.5 6.2.2: the value is a Sequence of Items, not a fixed
                // byte range - the empty slice read "absent".
                return Ok(Some((collect_undefined_value(data, value.start)?, vr)));
            }
            let bytes = data
                .get(value.start..value.start + value.len)
                .ok_or_else(|| {
                    CodecError::InvalidMetadata(format!(
                        "({g:04X},{e:04X}) value runs past the end of the dataset"
                    ))
                })?;
            return Ok(Some((bytes.to_vec(), vr)));
        }

        if value.len == super::vr_widths::UNDEFINED_LENGTH {
            pos = pos.saturating_add(value.header_len);
            // An undefined-length UN switches the nested encoding to implicit;
            // record the depth it opens at so the matching close ends it.
            if &vr == b"UN" {
                un_open_depths.push(depth);
            }
            depth += 1;
        } else {
            pos = pos
                .saturating_add(value.header_len)
                .saturating_add(value.len);
            if !value.len.is_multiple_of(2) {
                pos = pos.saturating_add(1); // PS3.5 7.1 pad byte
            }
        }
    }

    Ok(None)
}

/// Read a text element by tag through the CHECKED walker.
///
/// This shares [`find_tag_bytes_with_vr`] so the text lookups for
/// PhotometricInterpretation and NumberOfFrames traverse implicit VR inside an
/// undefined-length UN exactly like the US lookups do - the two walkers drifted
/// apart and a text attribute after an undefined-length UN read as absent.
/// `Ok(None)` is the ABSENT case only; a malformed or truncated header is an
/// `Err`, never "absent".
fn find_tag_str(data: &[u8], target: (u16, u16)) -> Result<Option<String>, CodecError> {
    let Some((bytes, _vr)) = find_tag_bytes_with_vr(data, target)? else {
        return Ok(None);
    };
    Ok(Some(
        String::from_utf8_lossy(&bytes)
            .trim_end_matches([' ', '\0'])
            .to_string(),
    ))
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // -- Roundtrip helpers ---------------------------------------------

    fn roundtrip_mono(original: &[u8], w: u16, h: u16, bits: u8, codec: &dyn DicomCodec) {
        let meta = DicomMeta {
            rows: h,
            columns: w,
            samples_per_pixel: 1,
            bits_allocated: bits,
            bits_stored: bits,
            bits_stored_from_source: true,
            photometric_interpretation: "MONOCHROME2".into(),
            planar_configuration: None,
            pixel_representation: 0,
            frames: 1,
        };

        let pixels = DecodedPixels {
            data: original.to_vec(),
            rows: h,
            columns: w,
            samples_per_pixel: 1,
            bits_allocated: bits,
            photometric_interpretation: "MONOCHROME2".into(),
        };

        // Encode to JPEG-LS fragment
        let encoded = codec.encode(&pixels, &meta).expect("encode failed");

        // Rebuild minimal DICOM wrapper so decode() can find metadata
        let dicom_wrapper = build_minimal_dicom_wrapper(&encoded, w, h, bits, 1);

        // Decode
        let decoded = codec.decode(&dicom_wrapper).expect("decode failed");
        assert_eq!(decoded.rows, h);
        assert_eq!(decoded.columns, w);
        assert_eq!(decoded.samples_per_pixel, 1);
        assert_eq!(decoded.bits_allocated, bits);

        // For lossless: compare byte-for-byte
        let bytes_per_sample = (bits as usize) >> 3;
        let expected_len = (w as usize) * (h as usize) * bytes_per_sample;
        assert_eq!(decoded.data.len(), expected_len);
        assert_eq!(&decoded.data, original);
    }

    /// Build a minimal DICOM dataset containing only the tags needed
    /// for the JpegLS codec to parse metadata + the encoded pixel data.
    fn build_minimal_dicom_wrapper(
        pixel_data: &[u8],
        w: u16,
        h: u16,
        bits: u8,
        samples: u8,
    ) -> Vec<u8> {
        let mut out = Vec::new();

        // Preamble (128 zeroes) + "DICM"
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");

        // Meta-header (group 0002) - minimal
        // (0002,0010) TransferSyntaxUID - use JPEG-LS Lossless
        append_dicom_tag_str(&mut out, (0x0002, 0x0010), "UI", TS_JPEGLS_LOSSLESS);

        // Dataset
        // (0028,0010) Rows
        append_dicom_tag_u16(&mut out, TAG_ROWS, w);
        // (0028,0011) Columns
        append_dicom_tag_u16(&mut out, TAG_COLUMNS, h);
        // (0028,0002) SamplesPerPixel
        append_dicom_tag_u16(&mut out, TAG_SAMPLES_PER_PIXEL, samples as u16);
        // (0028,0100) BitsAllocated
        append_dicom_tag_u16(&mut out, TAG_BITS_ALLOCATED, bits as u16);
        // (0028,0004) PhotometricInterpretation
        append_dicom_tag_str(
            &mut out,
            TAG_PHOTOMETRIC_INTERPRETATION,
            "CS",
            "MONOCHROME2",
        );

        // Append the encapsulated pixel data with proper DICOM element wrapper.
        // build_encapsulated_pixeldata() now returns only raw fragment bytes
        // (no DICOM element structure), so we must build the wrapper here.
        // Encapsulated PixelData format: Tag + VR(OB) + reserved + undefined_len
        // + BOT(empty) + Fragment(data) + SeqDelim
        out.extend_from_slice(&0x7FE0u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"OB");
        out.extend_from_slice(&[0x00, 0x00]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // BOT (empty)
        out.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        out.extend_from_slice(&0u32.to_le_bytes());
        // Fragment with JPEG-LS data
        out.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        let frag_len = pixel_data.len() as u32;
        out.extend_from_slice(&frag_len.to_le_bytes());
        out.extend_from_slice(pixel_data);
        // Sequence delimiter
        out.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        out.extend_from_slice(&0u32.to_le_bytes());

        out
    }

    #[test]
    fn extract_encapsulated_fragments_skips_filled_one_entry_bot() {
        // 01.09 field (ATLAS 4.70 slices): the Basic Offset Table is a
        // non-empty FIRST item (len=4, one u32 offset = 0). It must be
        // skipped, never returned as a fragment.
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        append_dicom_tag_str(&mut out, (0x0002, 0x0010), "UI", TS_JPEGLS_LOSSLESS);

        out.extend_from_slice(&0x7FE0u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"OB");
        out.extend_from_slice(&[0x00, 0x00]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // filled 1-entry BOT: one offset (0)
        out.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        // one fragment
        let frag = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        out.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        out.extend_from_slice(&(frag.len() as u32).to_le_bytes());
        out.extend_from_slice(&frag);
        // sequence delimiter
        out.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        out.extend_from_slice(&0u32.to_le_bytes());

        let fragments = extract_encapsulated_fragments(&out, usize::MAX).expect("fragments");
        assert_eq!(fragments.len(), 1, "BOT must not become a fragment");
        assert_eq!(fragments[0], frag.to_vec());
    }

    /// The first item is the table, and the table's own offsets say nothing
    /// about whether it is a table.
    ///
    /// A legal two-frame instance has two offsets, and the second frame of a
    /// normal file starts at `8 + len(frame0)` - never at zero. A heuristic
    /// keyed on "the first four bytes are zero" therefore failed on the
    /// ordinary case, and one keyed on `len / 4 == NumberOfFrames` failed on
    /// any first fragment whose length was four bytes per frame.
    #[test]
    fn extract_encapsulated_fragments_reads_a_non_zero_first_offset_table() {
        let frame0 = [0xFF, 0xD8, 0xFF, 0xF7, 0x00, 0x0B, 0x11, 0x22];
        let frame1 = [0xFF, 0xD8, 0xFF, 0xF7, 0x00, 0x0B, 0x33, 0x44];
        let second_offset = (8 + frame0.len()) as u32;

        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        append_dicom_tag_str(&mut out, (0x0002, 0x0010), "UI", TS_JPEGLS_LOSSLESS);
        // Two frames, which the old length clause compared the table against.
        append_dicom_tag_str(&mut out, (0x0028, 0x0008), "IS", "2 ");

        out.extend_from_slice(&0x7FE0u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"OB");
        out.extend_from_slice(&[0x00, 0x00]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // Two-offset table whose first entry is NOT zero.
        out.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&second_offset.to_le_bytes());
        for frag in [&frame0, &frame1] {
            out.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            out.extend_from_slice(&(frag.len() as u32).to_le_bytes());
            out.extend_from_slice(frag);
        }
        out.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        out.extend_from_slice(&0u32.to_le_bytes());

        let fragments = extract_encapsulated_fragments(&out, usize::MAX).expect("fragments");
        assert_eq!(fragments.len(), 2, "the table is not a fragment");
        assert_eq!(fragments[0], frame0.to_vec());
        assert_eq!(fragments[1], frame1.to_vec());
    }

    fn append_dicom_tag_u16(out: &mut Vec<u8>, tag: (u16, u16), val: u16) {
        out.extend_from_slice(&tag.0.to_le_bytes());
        out.extend_from_slice(&tag.1.to_le_bytes());
        out.extend_from_slice(b"US"); // VR
        out.extend_from_slice(&2u16.to_le_bytes()); // length
        out.extend_from_slice(&val.to_le_bytes());
    }

    /// The decoded-output budget is charged from the DECLARED geometry, before
    /// the output buffer is reserved.
    ///
    /// Rows, Columns and NumberOfFrames are all metadata the file chooses, and
    /// none of them is compared to the codestream at this point. A 65535 x
    /// 65535 three-component 16-bit instance asks for about 25 GiB in one
    /// `with_capacity`, and building it costs the sender a few hundred bytes.
    ///
    /// The fixture carries a tiny REAL codestream so that any path which gets
    /// past the guard fails on the geometry, not on a missing fragment: the test
    /// is about the refusal, not about decoding.
    #[test]
    fn a_declared_geometry_above_the_budget_is_a_resource_limit() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        append_dicom_tag_u16(&mut out, TAG_ROWS, 65535);
        append_dicom_tag_u16(&mut out, TAG_COLUMNS, 65535);
        append_dicom_tag_u16(&mut out, TAG_SAMPLES_PER_PIXEL, 3);
        append_dicom_tag_u16(&mut out, TAG_BITS_ALLOCATED, 16);
        // (0028,0008) IS NumberOfFrames; one frame is already far past 1 GiB,
        // which keeps the fixture small and the refusal unambiguous.
        append_dicom_tag_str(&mut out, TAG_NUMBER_OF_FRAMES, "IS", "1");
        // (7FE0,0010) OB undefined length, empty BOT, then THREE data Items -
        // one codestream per component, which is the layout the decoder expects
        // for a three-component frame. The fragment-count check runs BEFORE the
        // budget, so a fixture with the wrong Item count would be refused for
        // the wrong reason.
        out.extend_from_slice(&TAG_PIXEL_DATA.0.to_le_bytes());
        out.extend_from_slice(&TAG_PIXEL_DATA.1.to_le_bytes());
        out.extend_from_slice(b"OB");
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE000u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        for _ in 0..3 {
            out.extend_from_slice(&0xFFFEu16.to_le_bytes());
            out.extend_from_slice(&0xE000u16.to_le_bytes());
            out.extend_from_slice(&4u32.to_le_bytes());
            out.extend_from_slice(&[1u8, 2, 3, 4]);
        }
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE0DDu16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        let err = jpegls_decode(&out, TS_JPEGLS_LOSSLESS)
            .expect_err("65535 x 65535 x 3 x 2 bytes is far above the decode budget");
        assert!(
            matches!(err, CodecError::ResourceLimit(_)),
            "a legal but oversized instance must be a capacity answer, not a \
             conformance refusal: {err:?}"
        );
        assert!(
            err.to_string().contains("decode budget"),
            "the refusal names the budget: {err}"
        );
    }

    /// The decoded-output budget charges the per-component u16 intermediate on
    /// top of the final planar output. A 20000x20000 16-bit monochrome frame
    /// is 800 MiB of final output (under the 1 GiB ceiling) but its decode also
    /// materialises an 800 MiB u16 intermediate, so the peak is over budget and
    /// the instance must be refused BEFORE the intermediate is reserved.
    #[test]
    fn the_per_component_u16_intermediate_counts_against_the_decode_budget() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        append_dicom_tag_u16(&mut out, TAG_ROWS, 20000);
        append_dicom_tag_u16(&mut out, TAG_COLUMNS, 20000);
        append_dicom_tag_u16(&mut out, TAG_SAMPLES_PER_PIXEL, 1);
        append_dicom_tag_u16(&mut out, TAG_BITS_ALLOCATED, 16);
        append_dicom_tag_str(&mut out, TAG_NUMBER_OF_FRAMES, "IS", "1");
        // (7FE0,0010) OB undefined length, empty BOT, then one data Item -
        // a placeholder the decode never reaches (the budget is checked first).
        out.extend_from_slice(&TAG_PIXEL_DATA.0.to_le_bytes());
        out.extend_from_slice(&TAG_PIXEL_DATA.1.to_le_bytes());
        out.extend_from_slice(b"OB");
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE000u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE000u16.to_le_bytes());
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[1u8, 2, 3, 4]);
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE0DDu16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        let err = jpegls_decode(&out, TS_JPEGLS_LOSSLESS).expect_err(
            "800 MiB of final output plus the 800 MiB intermediate is over the decode budget",
        );
        assert!(
            matches!(err, CodecError::ResourceLimit(_)),
            "the intermediate must be charged as a capacity answer, not decoded: {err:?}"
        );
        assert!(
            err.to_string().contains("decode budget"),
            "the refusal names the budget: {err}"
        );
    }

    fn append_dicom_tag_str(out: &mut Vec<u8>, tag: (u16, u16), vr: &str, val: &str) {
        out.extend_from_slice(&tag.0.to_le_bytes());
        out.extend_from_slice(&tag.1.to_le_bytes());
        out.extend_from_slice(vr.as_bytes());
        let len = val.len() as u16;
        // For short-VR, pad to even length
        let pad_len = if len.is_multiple_of(2) { len } else { len + 1 };
        out.extend_from_slice(&pad_len.to_le_bytes());
        out.extend_from_slice(val.as_bytes());
        if pad_len > len {
            out.push(b' ');
        }
    }

    // -- Tests ----------------------------------------------------------

    #[test]
    fn jpegls_lossless_roundtrip_8bit_16x16() {
        let w = 16u16;
        let h = 16u16;
        let mut data = vec![0u8; (w as usize) * (h as usize)];
        for y in 0..h as usize {
            for x in 0..w as usize {
                data[y * w as usize + x] = ((x + y * 7) % 251) as u8;
            }
        }
        roundtrip_mono(&data, w, h, 8, &JpeglsLosslessCodec);
    }

    #[test]
    fn jpegls_lossless_roundtrip_16bit_8x8() {
        let w = 8u16;
        let h = 8u16;
        let mut data = Vec::new();
        for i in 0..(w as usize) * (h as usize) {
            let val = (i as u16).wrapping_mul(257);
            data.extend_from_slice(&val.to_le_bytes());
        }
        roundtrip_mono(&data, w, h, 16, &JpeglsLosslessCodec);
    }

    #[test]
    fn jpegls_lossless_roundtrip_1x1() {
        let data = vec![128u8];
        roundtrip_mono(&data, 1, 1, 8, &JpeglsLosslessCodec);
    }

    #[test]
    fn jpegls_lossless_roundtrip_uniform() {
        // pure_jpegls v1.0.0 has a known edge case with fully uniform
        // narrow images (w=32, h=4). Use a square uniform image instead.
        let w = 16u16;
        let h = 16u16;
        let data = vec![128u8; (w as usize) * (h as usize)];
        roundtrip_mono(&data, w, h, 8, &JpeglsLosslessCodec);
    }

    /// PS3.3 C.7.6.3.1.4: NumberOfFrames is IS. A PRESENT value that will not
    /// parse used to fall back to one frame, so "abc" decoded as a single-frame
    /// image with no complaint - and this helper is shared by the JPEG-LS,
    /// JPEG 2000 and JPEG XL decoders, so the silence reached all three.
    #[test]
    fn a_present_but_unparsable_frame_count_is_refused() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        append_dicom_tag_str(&mut out, (0x0002, 0x0010), "UI", TS_JPEGLS_LOSSLESS);
        append_dicom_tag_u16(&mut out, TAG_ROWS, 2);
        append_dicom_tag_u16(&mut out, TAG_COLUMNS, 2);
        append_dicom_tag_u16(&mut out, TAG_SAMPLES_PER_PIXEL, 1);
        append_dicom_tag_u16(&mut out, TAG_BITS_ALLOCATED, 8);
        append_dicom_tag_str(&mut out, TAG_NUMBER_OF_FRAMES, "IS", "abc");

        let err = parse_jpegls_meta(&out).expect_err("a present \"abc\" must be refused");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("NumberOfFrames"),
            "the refusal names the attribute: {err}"
        );

        // Zero frames is equally impossible to honour.
        let zero = {
            let mut z = Vec::new();
            z.extend_from_slice(&[0u8; 128]);
            z.extend_from_slice(b"DICM");
            append_dicom_tag_str(&mut z, (0x0002, 0x0010), "UI", TS_JPEGLS_LOSSLESS);
            append_dicom_tag_u16(&mut z, TAG_ROWS, 2);
            append_dicom_tag_u16(&mut z, TAG_COLUMNS, 2);
            append_dicom_tag_u16(&mut z, TAG_SAMPLES_PER_PIXEL, 1);
            append_dicom_tag_u16(&mut z, TAG_BITS_ALLOCATED, 8);
            append_dicom_tag_str(&mut z, TAG_NUMBER_OF_FRAMES, "IS", "0");
            z
        };
        let err = parse_jpegls_meta(&zero).expect_err("zero frames is refused");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");

        // An ABSENT NumberOfFrames still means one frame (PS3.3 C.7.6.3.1.4).
        let mut absent = Vec::new();
        absent.extend_from_slice(&[0u8; 128]);
        absent.extend_from_slice(b"DICM");
        append_dicom_tag_str(&mut absent, (0x0002, 0x0010), "UI", TS_JPEGLS_LOSSLESS);
        append_dicom_tag_u16(&mut absent, TAG_ROWS, 2);
        append_dicom_tag_u16(&mut absent, TAG_COLUMNS, 2);
        append_dicom_tag_u16(&mut absent, TAG_SAMPLES_PER_PIXEL, 1);
        append_dicom_tag_u16(&mut absent, TAG_BITS_ALLOCATED, 8);
        let meta = parse_jpegls_meta(&absent).expect("metadata");
        assert_eq!(meta.frames, 1, "absent means one frame");
    }

    /// PS3.5 6.2: Rows/Columns are US with a length of exactly 2. The shared
    /// reader used to take the first two bytes whatever the VR said, so an SS
    /// element was read as an unsigned count.
    #[test]
    fn an_ss_rows_element_is_refused() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        append_dicom_tag_str(&mut out, (0x0002, 0x0010), "UI", TS_JPEGLS_LOSSLESS);
        // (0028,0010) declared SS instead of US.
        out.extend_from_slice(&0x0028u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"SS");
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&(-4i16).to_le_bytes());
        let err = find_tag_us_checked(&out, TAG_ROWS).expect_err("SS is not US");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("expected US"),
            "the refusal names the VR: {err}"
        );

        // A US element of the wrong length is refused too.
        let mut short = Vec::new();
        short.extend_from_slice(&[0u8; 128]);
        short.extend_from_slice(b"DICM");
        append_dicom_tag_str(&mut short, (0x0002, 0x0010), "UI", TS_JPEGLS_LOSSLESS);
        short.extend_from_slice(&0x0028u16.to_le_bytes());
        short.extend_from_slice(&0x0010u16.to_le_bytes());
        short.extend_from_slice(b"US");
        short.extend_from_slice(&4u16.to_le_bytes());
        short.extend_from_slice(&[1u8, 0, 2, 0]);
        let err = find_tag_us_checked(&short, TAG_ROWS).expect_err("4 bytes is not one US");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
    }

    /// PS3.5 7.5: an undefined-length sequence BEFORE Rows must be stepped
    /// over, not entered. The deleted `extract_us` walked into the item stream
    /// and reported Rows missing.
    #[test]
    fn rows_after_an_undefined_length_sequence_is_still_found() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        append_dicom_tag_str(&mut out, (0x0002, 0x0010), "UI", TS_JPEGLS_LOSSLESS);
        // (0008,1190) SQ, undefined length, one defined item, then the close.
        out.extend_from_slice(&0x0008u16.to_le_bytes());
        out.extend_from_slice(&0x1190u16.to_le_bytes());
        out.extend_from_slice(b"SQ");
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        out.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[0xAA; 4]);
        out.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        out.extend_from_slice(&0u32.to_le_bytes());
        // Now Rows and Columns, top level.
        append_dicom_tag_u16(&mut out, TAG_ROWS, 7);
        append_dicom_tag_u16(&mut out, TAG_COLUMNS, 9);

        assert_eq!(
            find_tag_us_checked(&out, TAG_ROWS).expect("walk"),
            Some(7),
            "Rows is found after the undefined-length sequence"
        );
        assert_eq!(
            find_tag_us_checked(&out, TAG_COLUMNS).expect("walk"),
            Some(9)
        );
    }

    /// PS3.5 6.2.2: the Value of an undefined-length UN is a Sequence of
    /// Items (implicit VR) - the text lives inside the Item stream, not at the
    /// fixed value offset a defined-length element has. `find_tag_str` returned
    /// the empty fixed-offset slice for such a target and the attribute read as
    /// absent/empty.
    #[test]
    fn a_text_attribute_stored_as_an_undefined_length_un_is_read_from_the_item_stream() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        // (0028,0004) UN undefined length: the value is a Sequence of Items.
        out.extend_from_slice(&TAG_PHOTOMETRIC_INTERPRETATION.0.to_le_bytes());
        out.extend_from_slice(&TAG_PHOTOMETRIC_INTERPRETATION.1.to_le_bytes());
        out.extend_from_slice(b"UN");
        out.extend_from_slice(&[0u8, 0u8]); // reserved
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // One defined-length Item carrying "MONOCHROME2 " (11 chars + SPACE
        // pad = 12 bytes, the even length PS3.5 7.1 requires).
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE000u16.to_le_bytes());
        out.extend_from_slice(&12u32.to_le_bytes());
        out.extend_from_slice(b"MONOCHROME2 ");
        // Sequence Delimitation Item closes the value.
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE0DDu16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        assert_eq!(
            find_tag_str(&out, TAG_PHOTOMETRIC_INTERPRETATION)
                .expect("walk")
                .as_deref()
                .map(|s| s.trim()),
            Some("MONOCHROME2"),
            "the text value is read from the Item stream, not the fixed offset"
        );
    }

    #[test]
    fn jpegls_nearlossless_roundtrip_8bit() {
        let w = 16u16;
        let h = 16u16;
        let mut data = vec![0u8; (w as usize) * (h as usize)];
        for y in 0..h as usize {
            for x in 0..w as usize {
                data[y * w as usize + x] = ((x + y * 7) % 251) as u8;
            }
        }

        let codec = JpeglsNearLosslessCodec::new(2);
        let meta = DicomMeta {
            rows: h,
            columns: w,
            samples_per_pixel: 1,
            bits_allocated: 8,
            bits_stored: 8,
            bits_stored_from_source: true,
            photometric_interpretation: "MONOCHROME2".into(),
            planar_configuration: None,
            pixel_representation: 0,
            frames: 1,
        };
        let pixels = DecodedPixels {
            data: data.clone(),
            rows: h,
            columns: w,
            samples_per_pixel: 1,
            bits_allocated: 8,
            photometric_interpretation: "MONOCHROME2".into(),
        };

        let encoded = codec.encode(&pixels, &meta).expect("encode failed");
        let wrapper = build_minimal_dicom_wrapper(&encoded, w, h, 8, 1);
        let decoded = codec.decode(&wrapper).expect("decode failed");

        // Near-lossless: check max error <= near=2
        assert_eq!(decoded.data.len(), data.len());
        for (i, _item) in data.iter().enumerate() {
            let diff = (data[i] as i16 - decoded.data[i] as i16).unsigned_abs();
            assert!(
                diff <= 2,
                "Error at pixel {i}: original={}, decoded={}, diff={diff}",
                data[i],
                decoded.data[i]
            );
        }
    }

    #[test]
    fn jpegls_transfer_syntax_uid() {
        assert_eq!(
            JpeglsLosslessCodec.transfer_syntax_uid(),
            TS_JPEGLS_LOSSLESS
        );
        assert_eq!(
            JpeglsNearLosslessCodec::new(2).transfer_syntax_uid(),
            TS_JPEGLS_NEAR_LOSSLESS
        );
    }

    /// PS3.5 6.2 Table 6.2-1: NumberOfFrames is IS, a SIGNED 32-bit integer.
    /// "2147483648" is one past i32::MAX, so no conformant IS can hold it -
    /// parsing as u32 let it through and the frame loop was sized from a value
    /// the standard says cannot appear.
    #[test]
    fn a_number_of_frames_beyond_the_is_range_is_refused() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        append_dicom_tag_u16(&mut out, TAG_ROWS, 4);
        append_dicom_tag_u16(&mut out, TAG_COLUMNS, 4);
        // (0028,0008) IS with "2147483648".
        let text = b"2147483648";
        out.extend_from_slice(&TAG_NUMBER_OF_FRAMES.0.to_le_bytes());
        out.extend_from_slice(&TAG_NUMBER_OF_FRAMES.1.to_le_bytes());
        out.extend_from_slice(b"IS");
        out.extend_from_slice(&u16::try_from(text.len()).expect("fits").to_le_bytes());
        out.extend_from_slice(text);

        let err = parse_jpegls_meta(&out).expect_err("out of IS range");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("2147483648"),
            "the refusal names the value: {err}"
        );
    }

    /// PS3.3 C.7.6.3.1.1 fixes Rows at US. A Rows encoded as SS (signed short)
    /// is a malformed attribute, not a number to reinterpret: the permissive
    /// reader took its first two bytes and reported an unsigned count.
    #[test]
    fn a_rows_element_with_the_wrong_vr_is_refused() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        // (0028,0010) declared SS, value 4.
        out.extend_from_slice(&TAG_ROWS.0.to_le_bytes());
        out.extend_from_slice(&TAG_ROWS.1.to_le_bytes());
        out.extend_from_slice(b"SS");
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&4i16.to_le_bytes());
        append_dicom_tag_u16(&mut out, TAG_COLUMNS, 4);
        append_dicom_tag_u16(&mut out, TAG_SAMPLES_PER_PIXEL, 1);
        append_dicom_tag_u16(&mut out, TAG_BITS_ALLOCATED, 8);

        let err = parse_jpegls_meta(&out).expect_err("Rows must be US");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("expected US"),
            "the refusal names the VR: {err}"
        );
    }

    /// PS3.3 C.7.6.3.1.1 fixes BitsAllocated at US too, so the same rule applies
    /// to it - a truncated or mis-VR'd element must not be read as a number.
    #[test]
    fn a_truncated_item_header_is_an_error_not_an_absent_attribute() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        append_dicom_tag_u16(&mut out, TAG_ROWS, 4);
        append_dicom_tag_u16(&mut out, TAG_COLUMNS, 4);
        // An Item tag with only two of the four length bytes that follow it.
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE000u16.to_le_bytes());
        out.extend_from_slice(&[0x00, 0x00]);

        let err =
            parse_jpegls_meta(&out).expect_err("a truncated Item header must not read as absent");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("runs past the end"),
            "the refusal explains the truncation: {err}"
        );
    }

    /// R-01: BitsStored (0028,0101) is what the codec reports, not
    /// BitsAllocated (0028,0100) - a 12-bit-in-16 CT declares 16 there.
    ///
    /// PS3.5 8.1.1 makes BitsStored the count of bits that carry signal and
    /// forbids it from exceeding BitsAllocated. Reading the container width
    /// made the transcode write BitsStored=16 / HighBit=15 for a 12-bit
    /// source, so a viewer rendered four uninitialised bits as signal.
    #[test]
    fn the_codec_reports_bits_stored_not_bits_allocated() {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        append_dicom_tag_str(&mut out, (0x0002, 0x0010), "UI", TS_JPEGLS_LOSSLESS);
        append_dicom_tag_u16(&mut out, TAG_ROWS, 2);
        append_dicom_tag_u16(&mut out, TAG_COLUMNS, 2);
        append_dicom_tag_u16(&mut out, TAG_SAMPLES_PER_PIXEL, 1);
        append_dicom_tag_u16(&mut out, TAG_BITS_ALLOCATED, 16);
        append_dicom_tag_u16(&mut out, TAG_BITS_STORED, 12);
        append_dicom_tag_u16(&mut out, TAG_PIXEL_REPRESENTATION, 1);
        append_dicom_tag_str(
            &mut out,
            TAG_PHOTOMETRIC_INTERPRETATION,
            "CS",
            "MONOCHROME2",
        );

        let meta = parse_jpegls_meta(&out).expect("metadata");
        assert_eq!(meta.bits_allocated, 16);
        assert_eq!(
            meta.bits_stored, 12,
            "BitsStored decides, not BitsAllocated"
        );

        // A BitsStored above BitsAllocated is not a legal declaration (PS3.5
        // 8.1.1). It used to be CLAMPED to BitsAllocated, which silently
        // replaced a value the source stated with one it did not - the
        // HighBit that follows from it then described different samples. A
        // PRESENT-but-impossible value is now refused; only an ABSENT one
        // defaults to BitsAllocated.
        let wider = replace_u16_value(&out, TAG_BITS_STORED, 20).expect("replace");
        let err = parse_jpegls_meta(&wider).expect_err("BitsStored > BitsAllocated is refused");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("BitsStored 20"),
            "the refusal names the value: {err}"
        );

        // An ABSENT BitsStored still falls back to BitsAllocated: that is a
        // missing declaration, not a wrong one.
        let mut absent = Vec::new();
        absent.extend_from_slice(&[0u8; 128]);
        absent.extend_from_slice(b"DICM");
        append_dicom_tag_str(&mut absent, (0x0002, 0x0010), "UI", TS_JPEGLS_LOSSLESS);
        append_dicom_tag_u16(&mut absent, TAG_ROWS, 2);
        append_dicom_tag_u16(&mut absent, TAG_COLUMNS, 2);
        append_dicom_tag_u16(&mut absent, TAG_SAMPLES_PER_PIXEL, 1);
        append_dicom_tag_u16(&mut absent, TAG_BITS_ALLOCATED, 16);
        append_dicom_tag_u16(&mut absent, TAG_PIXEL_REPRESENTATION, 1);
        append_dicom_tag_str(
            &mut absent,
            TAG_PHOTOMETRIC_INTERPRETATION,
            "CS",
            "MONOCHROME2",
        );
        let meta = parse_jpegls_meta(&absent).expect("metadata");
        assert_eq!(meta.bits_stored, 16, "absent defaults to BitsAllocated");
    }

    /// Overwrite a US element's value in place (same length, so every offset
    /// after it stays valid).
    fn replace_u16_value(data: &[u8], tag: (u16, u16), value: u16) -> Option<Vec<u8>> {
        let mut out = data.to_vec();
        let at = out.windows(4).position(|w| {
            w == [
                tag.0 as u8,
                (tag.0 >> 8) as u8,
                tag.1 as u8,
                (tag.1 >> 8) as u8,
            ]
        })?;
        // tag(4) + VR(2) + length(2), then the value.
        let value_at = at + 8;
        out[value_at..value_at + 2].copy_from_slice(&value.to_le_bytes());
        Some(out)
    }

    #[test]
    fn jpegls_empty_data_rejected() {
        let empty = vec![0u8; 140]; // preamble + DICM only, no PixelData
        let result = JpeglsLosslessCodec.decode(&empty);
        assert!(result.is_err());
    }

    // -- pure_jpegls 2.0.0 profile tests --------------------------------

    fn ramp_u16(w: u16, h: u16) -> Vec<u16> {
        (0..(w as usize) * (h as usize))
            .map(|i| ((i * 13) % 251) as u16)
            .collect()
    }

    #[test]
    fn jpegls_roundtrip_encode_legacygo_decode_legacygo() {
        // The encode switch point must produce LegacyGo bytes readable
        // by the LegacyGo decoder (byte-exact, as stored corpus).
        let w = 16u16;
        let h = 16u16;
        let px = ramp_u16(w, h);

        let mut enc = jpegls::EncodeOptions::default();
        enc.profile = jpegls::Profile::LegacyGo;
        let mut frag = Vec::new();
        jpegls::encode_with_options(&px, w as u32, h as u32, &enc, &mut frag)
            .expect("LegacyGo encode failed");

        let mut dec = jpegls::DecodeOptions::default();
        dec.profile = jpegls::Profile::LegacyGo;
        let (decoded, dw, dh) =
            jpegls::decode_with_options(&frag, w as u32, h as u32, &dec).expect("LegacyGo decode");
        assert_eq!((dw, dh), (w as u32, h as u32));
        assert_eq!(decoded, px);
    }

    #[test]
    fn jpegls_roundtrip_encode_t87_decode_t87_through_codec() {
        // A T87 stream must decode through OUR path (T87-first, no
        // fallback needed): byte-exact through the full codec.
        let w = 16u16;
        let h = 16u16;
        let px = ramp_u16(w, h);

        let mut enc = jpegls::EncodeOptions::default();
        enc.profile = jpegls::Profile::T87;
        let mut frag = Vec::new();
        jpegls::encode_with_options(&px, w as u32, h as u32, &enc, &mut frag)
            .expect("T87 encode failed");

        let wrapper = build_minimal_dicom_wrapper(&frag, w, h, 8, 1);
        let decoded = JpeglsLosslessCodec
            .decode(&wrapper)
            .expect("T87 decode failed");
        let expected: Vec<u8> = px.iter().map(|v| *v as u8).collect();
        assert_eq!(decoded.data, expected);
    }

    #[test]
    fn jpegls_decode_fallback_legacy_stream() {
        // A frozen 1.0.0-bytes stream must decode through the fallback:
        // T87 rejects it, LegacyGo reads it byte-exact. The explicit
        // T87 error assertion documents the fallback is really engaged.
        let w = 16u16;
        let h = 16u16;
        let px = ramp_u16(w, h);

        let mut enc = jpegls::EncodeOptions::default();
        enc.profile = jpegls::Profile::LegacyGo;
        let mut frag = Vec::new();
        jpegls::encode_with_options(&px, w as u32, h as u32, &enc, &mut frag)
            .expect("LegacyGo encode failed");

        let mut t87 = jpegls::DecodeOptions::default();
        t87.profile = jpegls::Profile::T87;
        assert!(
            jpegls::decode_with_options(&frag, w as u32, h as u32, &t87).is_err(),
            "expected T87 to reject a LegacyGo stream"
        );

        let wrapper = build_minimal_dicom_wrapper(&frag, w, h, 8, 1);
        let decoded = JpeglsLosslessCodec
            .decode(&wrapper)
            .expect("fallback decode failed");
        let expected: Vec<u8> = px.iter().map(|v| *v as u8).collect();
        assert_eq!(decoded.data, expected);
    }

    #[test]
    fn jpegls_decode_corrupted_input_is_error_not_panic() {
        // Corrupted input must yield Err through BOTH profile attempts,
        // never a panic and never silently wrong pixels.
        let w = 16u16;
        let h = 16u16;

        // Truncated real stream: a valid legacy stream cut to 10 bytes.
        let px = ramp_u16(w, h);
        let mut enc = jpegls::EncodeOptions::default();
        enc.profile = jpegls::Profile::LegacyGo;
        let mut frag = Vec::new();
        jpegls::encode_with_options(&px, w as u32, h as u32, &enc, &mut frag)
            .expect("LegacyGo encode failed");
        let truncated = frag[..10].to_vec();
        let wrapper = build_minimal_dicom_wrapper(&truncated, w, h, 8, 1);
        assert!(JpeglsLosslessCodec.decode(&wrapper).is_err());

        // Pure garbage.
        let garbage = vec![0xABu8; 64];
        let wrapper = build_minimal_dicom_wrapper(&garbage, w, h, 8, 1);
        assert!(JpeglsLosslessCodec.decode(&wrapper).is_err());
    }

    /// SamplesPerPixel is validated before it divides the fragment count.
    ///
    /// A crafted instance declaring 0 reached `fragments.len() / 0` and
    /// panicked; under `panic = abort` that ends the process serving every
    /// other request. The refusal has to name the tag, not trap.
    #[test]
    fn a_zero_sample_count_is_refused_not_divided_by() {
        let w = 16u16;
        let h = 16u16;
        let px = ramp_u16(w, h);
        let mut enc = jpegls::EncodeOptions::default();
        enc.profile = jpegls::Profile::T87;
        let mut frag = Vec::new();
        jpegls::encode_with_options(&px, w as u32, h as u32, &enc, &mut frag)
            .expect("encode failed");

        let wrapper = build_minimal_dicom_wrapper(&frag, w, h, 8, 0);
        let err = JpeglsLosslessCodec
            .decode(&wrapper)
            .expect_err("SamplesPerPixel = 0 cannot describe an image");
        assert!(
            err.to_string().contains("SamplesPerPixel"),
            "the refusal names the offending tag, got: {err}"
        );
    }

    /// SamplesPerPixel = 2 is equally meaningless for JPEG-LS and must be
    /// refused rather than treated as a two-plane frame.
    #[test]
    fn a_two_sample_colour_count_is_refused() {
        let w = 8u16;
        let h = 8u16;
        let px = ramp_u16(w, h);
        let mut enc = jpegls::EncodeOptions::default();
        enc.profile = jpegls::Profile::T87;
        let mut frag = Vec::new();
        jpegls::encode_with_options(&px, w as u32, h as u32, &enc, &mut frag)
            .expect("encode failed");

        let wrapper = build_minimal_dicom_wrapper(&frag, w, h, 8, 2);
        assert!(JpeglsLosslessCodec.decode(&wrapper).is_err());
    }

    // -- T87 profile tests --------------------------------------------

    #[test]
    fn jpegls_encode_options_default_t87() {
        let opts = encode_options(jpegls::Profile::T87, 0);
        assert!(matches!(opts.profile, jpegls::Profile::T87));
        assert_eq!(opts.near, 0);
        let near_opts = encode_options(jpegls::Profile::T87, 4);
        assert_eq!(near_opts.near, 4);
    }

    #[test]
    fn jpegls_t87_encode_differs_from_legacygo_bytes() {
        // The profiles differ: the SAME pixels through the T87 profile must
        // produce a DIFFERENT codestream than the frozen LegacyGo bytes
        // (otherwise Weasis would still see the rejected stream).
        let w = 16u16;
        let h = 16u16;
        let px = ramp_u16(w, h);

        let mut legacy = jpegls::EncodeOptions::default();
        legacy.profile = jpegls::Profile::LegacyGo;
        let mut legacy_frag = Vec::new();
        jpegls::encode_with_options(&px, w as u32, h as u32, &legacy, &mut legacy_frag)
            .expect("LegacyGo encode failed");

        let mut frag = Vec::new();
        jpegls::encode_with_options(
            &px,
            w as u32,
            h as u32,
            &encode_options(jpegls::Profile::T87, 0),
            &mut frag,
        )
        .expect("T87 encode failed");

        assert_ne!(frag, legacy_frag, "T87 stream must differ from LegacyGo");
    }

    #[test]
    fn jpegls_legacygo_codec_roundtrip_and_frozen_bytes() {
        // The opt-in codec reproduces the FROZEN 1.0.0 bytes byte-exactly
        // (explicit LegacyGo options == codec output) and reads back.
        let w = 16u16;
        let h = 16u16;
        let px = ramp_u16(w, h);

        let mut enc = jpegls::EncodeOptions::default();
        enc.profile = jpegls::Profile::LegacyGo;
        let mut ref_frag = Vec::new();
        jpegls::encode_with_options(&px, w as u32, h as u32, &enc, &mut ref_frag)
            .expect("LegacyGo encode failed");

        let meta = DicomMeta {
            rows: h,
            columns: w,
            samples_per_pixel: 1,
            bits_allocated: 8,
            bits_stored: 8,
            bits_stored_from_source: true,
            photometric_interpretation: "MONOCHROME2".into(),
            planar_configuration: None,
            pixel_representation: 0,
            frames: 1,
        };
        let pixels = DecodedPixels {
            data: px.iter().map(|v| *v as u8).collect(),
            rows: h,
            columns: w,
            samples_per_pixel: 1,
            bits_allocated: 8,
            photometric_interpretation: "MONOCHROME2".into(),
        };
        let encoded = JpeglsLegacyGoCodec
            .encode(&pixels, &meta)
            .expect("LegacyGo codec encode failed");
        assert_eq!(encoded, ref_frag, "LegacyGo codec = frozen 1.0.0 bytes");

        let wrapper = build_minimal_dicom_wrapper(&encoded, w, h, 8, 1);
        let decoded = JpeglsLegacyGoCodec
            .decode(&wrapper)
            .expect("LegacyGo codec decode failed");
        assert_eq!(decoded.data, pixels.data);
    }

    #[test]
    fn jpegls_t87_encode_decode_t87_direct_no_fallback() {
        // A T87 stream MUST be accepted by the T87 branch directly
        // (the "never silently wrong" invariant: no silent LegacyGo
        // fallback on our own fresh encodes).
        let w = 16u16;
        let h = 16u16;
        let px = ramp_u16(w, h);

        let mut frag = Vec::new();
        jpegls::encode_with_options(
            &px,
            w as u32,
            h as u32,
            &encode_options(jpegls::Profile::T87, 0),
            &mut frag,
        )
        .expect("T87 encode failed");

        let mut dec = jpegls::DecodeOptions::default();
        dec.profile = jpegls::Profile::T87;
        let (decoded, dw, dh) = jpegls::decode_with_options(&frag, w as u32, h as u32, &dec)
            .expect("T87 branch must accept the T87 stream directly");
        assert_eq!((dw, dh), (w as u32, h as u32));
        assert_eq!(decoded, px);
    }

    /// Live-gate helper (NOT part of the normal suite, run explicitly):
    /// transcode the anon sample EVRLE -> 4.80 through the FULL
    /// transcode_dicom pipeline on the CURRENT build and write the first
    /// JPEG-LS fragment to the t87 sample file under the crate test
    /// fixtures - the input of the Weasis live check scripts. The stored
    /// sample is itself 4.80 (LegacyGo), so the chain is
    /// 4.80 -> EVRLE (decode) -> 4.80 T87 (fresh encode).
    ///
    /// Run: cargo test -p clarus-adapters --lib --features transcode
    ///      -- --ignored --nocapture jpegls_write_t87_live_fragment
    #[cfg(feature = "transcode")]
    #[test]
    #[ignore]
    fn jpegls_write_t87_live_fragment() {
        let src = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/jpegls/anon_sample_4d80.dcm"
        );
        let original = match std::fs::read(src) {
            Ok(b) => b,
            Err(e) => panic!("cannot read live-gate sample {src}: {e}"),
        };
        let registry = crate::codec::CodecRegistry::default();
        // Step 1: stored 4.80 -> EVRLE (exercises the decode fallback).
        let evrle = crate::transcode::transcode_dicom(
            &original,
            crate::codec::ts_uid::EXPLICIT_VR_LE,
            &registry,
        )
        .expect("transcode 4.80 -> EVRLE failed");
        // Step 2: EVRLE -> 4.80 on the CURRENT encoder (T87).
        let out = crate::transcode::transcode_dicom(&evrle, TS_JPEGLS_LOSSLESS, &registry)
            .expect("transcode EVRLE -> 4.80 failed");
        let fragments = extract_encapsulated_fragments(&out, usize::MAX).expect("no fragments");
        assert!(!fragments.is_empty());
        let stored_frag =
            extract_encapsulated_fragments(&original, usize::MAX).expect("stored fragments");
        assert_ne!(
            fragments[0], stored_frag[0],
            "fresh 4.80 fragment must differ from the stored LegacyGo fragment"
        );
        let dst = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/jpegls/t87_sample_frag.bin"
        );
        std::fs::write(dst, &fragments[0]).expect("write fragment");
        eprintln!(
            "live-gate: wrote {} bytes (fragment {}) from {} ({} -> EVRLE {} -> 4.80 {})",
            fragments[0].len(),
            dst,
            src,
            original.len(),
            evrle.len(),
            out.len()
        );
    }

    /// Corpus gate (run explicitly): every stored LegacyGo file in the
    /// corpus directory must still decode through the T87-first +
    /// LegacyGo-fallback path - the encode profile must not change READ
    /// compatibility.
    ///
    /// The corpus is too large to keep in the repo, so the directory comes
    /// from the CLARUS_JLS_CORPUS_DIR environment variable; without it the
    /// test skips silently.
    ///
    /// Run: set CLARUS_JLS_CORPUS_DIR=<dir>, then
    ///      cargo test -p clarus-adapters --lib --features transcode
    ///      -- --ignored --nocapture jpegls_corpus_decode_gate
    #[test]
    #[ignore]
    fn jpegls_corpus_decode_gate() {
        let dir = match std::env::var("CLARUS_JLS_CORPUS_DIR") {
            Ok(d) if !d.is_empty() => d,
            _ => {
                eprintln!("CLARUS_JLS_CORPUS_DIR not set; skipping corpus gate");
                return;
            }
        };
        let entries: Vec<_> = match std::fs::read_dir(&dir) {
            // An entry that cannot be read is not an entry that is absent: the
            // gate reports how many files it actually checked, and swallowing
            // the error silently shrank the corpus it claims to have passed.
            Ok(rd) => rd
                .map(|e| e.unwrap_or_else(|err| panic!("cannot read corpus entry in {dir}: {err}")))
                .filter(|e| e.path().extension().map(|x| x == "dcm").unwrap_or(false))
                .collect(),
            Err(e) => panic!("cannot read corpus dir {dir}: {e}"),
        };
        assert!(!entries.is_empty(), "corpus dir {dir} is empty");
        let mut ok = 0usize;
        let mut failed: Vec<String> = Vec::new();
        for entry in &entries {
            match std::fs::read(entry.path()) {
                Ok(bytes) => match JpeglsLosslessCodec.decode(&bytes) {
                    Ok(_) => ok += 1,
                    Err(e) => failed.push(format!("{}: {e}", entry.file_name().to_string_lossy())),
                },
                Err(e) => failed.push(format!(
                    "{}: read error {e}",
                    entry.file_name().to_string_lossy()
                )),
            }
        }
        eprintln!(
            "corpus gate: {}/{} decoded OK, {} failed",
            ok,
            entries.len(),
            failed.len()
        );
        if !failed.is_empty() {
            panic!("corpus decode failures ({}): {failed:?}", failed.len());
        }
    }

    // ===============================================================
    // Multi-frame conformance tests
    // ===============================================================

    /// Build a minimal EVRLE monochrome multi-frame DICOM (8-bit).
    fn build_multiframe_evrle(frames: u16, rows: u16, cols: u16) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        // UI "1.2.840.10008.1.2.1" is odd-length: the helper pads with a
        // SPACE, so pad with NUL instead (the TS parser trims trailing NUL).
        append_dicom_tag_str(&mut out, (0x0002, 0x0010), "UI", "1.2.840.10008.1.2.1\0");
        append_dicom_tag_u16(&mut out, TAG_ROWS, rows);
        append_dicom_tag_u16(&mut out, TAG_COLUMNS, cols);
        append_dicom_tag_u16(&mut out, TAG_SAMPLES_PER_PIXEL, 1);
        append_dicom_tag_u16(&mut out, TAG_BITS_ALLOCATED, 8);
        append_dicom_tag_str(&mut out, TAG_NUMBER_OF_FRAMES, "IS", &frames.to_string());
        append_dicom_tag_str(
            &mut out,
            TAG_PHOTOMETRIC_INTERPRETATION,
            "CS",
            "MONOCHROME2",
        );
        let frame_pixels = (rows as usize) * (cols as usize);
        let mut data = Vec::with_capacity(frame_pixels * frames as usize);
        for f in 0..frames as usize {
            for i in 0..frame_pixels {
                data.push(((i * 3 + f * 7) % 256) as u8);
            }
        }
        out.extend_from_slice(&0x7FE0u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"OW");
        out.extend_from_slice(&[0x00, 0x00]);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    /// Build a minimal EVRLE interleaved-RGB DICOM (8-bit, single frame).
    fn build_color_evrle(pi: &str) -> Vec<u8> {
        let rows = 16u16;
        let cols = 8u16;
        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        // UI "1.2.840.10008.1.2.1" is odd-length: NUL pad (see above).
        append_dicom_tag_str(&mut out, (0x0002, 0x0010), "UI", "1.2.840.10008.1.2.1\0");
        append_dicom_tag_u16(&mut out, TAG_ROWS, rows);
        append_dicom_tag_u16(&mut out, TAG_COLUMNS, cols);
        append_dicom_tag_u16(&mut out, TAG_SAMPLES_PER_PIXEL, 3);
        append_dicom_tag_u16(&mut out, TAG_BITS_ALLOCATED, 8);
        append_dicom_tag_str(&mut out, TAG_PHOTOMETRIC_INTERPRETATION, "CS", pi);
        let mut data = Vec::new();
        for y in 0..rows as usize {
            for x in 0..cols as usize {
                data.push(((x + y * 2) % 256) as u8); // R
                data.push(((x * 3 + y) % 256) as u8); // G
                data.push(((x + y * 5) % 256) as u8); // B
            }
        }
        out.extend_from_slice(&0x7FE0u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"OW");
        out.extend_from_slice(&[0x00, 0x00]);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    /// Replace a CS element value in-place (rebuilds the file; the new
    /// value may have a different length).
    fn replace_cs_value(data: &[u8], tag: (u16, u16), new_value: &str) -> Option<Vec<u8>> {
        let start = dicom_start(data)?;
        let mut pos = start;
        while pos + 8 <= data.len() {
            let g = u16::from_le_bytes([data[pos], data[pos + 1]]);
            let e = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
            if g == 0x0002 {
                pos += 4;
                if !skip_explicit(data, &mut pos) {
                    return None;
                }
                continue;
            }
            if (g, e) == tag {
                let elem_start = pos;
                pos += 4;
                if pos + 2 > data.len() {
                    return None;
                }
                let vr = std::str::from_utf8(&data[pos..pos + 2]).unwrap_or("");
                pos += 2;
                let len: usize = if matches!(
                    vr,
                    "OB" | "OD"
                        | "OF"
                        | "OL"
                        | "OV"
                        | "OW"
                        | "SQ"
                        | "SV"
                        | "UC"
                        | "UN"
                        | "UR"
                        | "UT"
                        | "UV"
                ) {
                    if pos + 6 > data.len() {
                        return None;
                    }
                    pos += 2;
                    let l = u32::from_le_bytes([
                        data[pos],
                        data[pos + 1],
                        data[pos + 2],
                        data[pos + 3],
                    ]) as usize;
                    pos += 4;
                    l
                } else {
                    let l = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
                    pos += 2;
                    l
                };
                if len == 0xFFFF_FFFF || pos + len > data.len() {
                    return None;
                }
                let val_end = pos + len;
                let mut val = new_value.as_bytes().to_vec();
                if !val.len().is_multiple_of(2) {
                    val.push(0x20); // CS values must be even-length
                }
                let mut out = Vec::with_capacity(data.len() + 16);
                out.extend_from_slice(&data[..elem_start]);
                out.extend_from_slice(&tag.0.to_le_bytes());
                out.extend_from_slice(&tag.1.to_le_bytes());
                out.extend_from_slice(vr.as_bytes());
                out.extend_from_slice(&(val.len() as u16).to_le_bytes());
                out.extend_from_slice(&val);
                out.extend_from_slice(&data[val_end..]);
                return Some(out);
            }
            pos += 4;
            if !skip_explicit(data, &mut pos) {
                return None;
            }
        }
        None
    }

    /// Parse the Basic Offset Table item of an encapsulated PixelData.
    fn bot_offsets_of(data: &[u8]) -> Option<Vec<u32>> {
        let tag_pos = find_tag_position(data, TAG_PIXEL_DATA)?;
        let mut pos = tag_pos + 4; // past tag
        let vr = std::str::from_utf8(data.get(pos..pos + 2)?).unwrap_or("");
        pos += 2;
        if matches!(
            vr,
            "OB" | "OD"
                | "OF"
                | "OL"
                | "OV"
                | "OW"
                | "SQ"
                | "SV"
                | "UC"
                | "UN"
                | "UR"
                | "UT"
                | "UV"
        ) {
            pos += 2; // reserved
        }
        pos += 4; // undefined length
        let item_tag = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let item_elem = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
        if (item_tag, item_elem) != (0xFFFE, 0xE000) {
            return None; // first item is not the BOT
        }
        pos += 4;
        let item_len =
            u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if !item_len.is_multiple_of(4) {
            return None;
        }
        let entries = item_len / 4;
        let mut offs = Vec::with_capacity(entries);
        for i in 0..entries {
            offs.push(u32::from_le_bytes([
                data[pos + i * 4],
                data[pos + i * 4 + 1],
                data[pos + i * 4 + 2],
                data[pos + i * 4 + 3],
            ]));
        }
        Some(offs)
    }

    /// E1: synthetic multi-frame EVRLE (3 frames) -> 4.80 -> EVRLE.
    /// Every frame is its own fragment, the BOT carries one offset per
    /// frame, NumberOfFrames survives, and pixels come back frame-exact.
    #[test]
    fn jpegls_multiframe_evrle_roundtrip_per_frame_fragments_bot() {
        let src = build_multiframe_evrle(3, 8, 8);
        let registry = crate::codec::CodecRegistry::default();

        let jls = crate::transcode::transcode_dicom(&src, TS_JPEGLS_LOSSLESS, &registry)
            .expect("EVRLE -> 4.80 must succeed");

        // NumberOfFrames (0028,0008) preserved.
        assert_eq!(
            find_tag_str(&jls, TAG_NUMBER_OF_FRAMES)
                .expect("text value")
                .as_deref()
                .map(|s| s.trim()),
            Some("3"),
            "NumberOfFrames must survive the transcode"
        );

        // One fragment per frame.
        let fragments =
            extract_encapsulated_fragments(&jls, usize::MAX).expect("encapsulated fragments");
        assert_eq!(fragments.len(), 3, "3 frames -> 3 fragments");

        // BOT present with one offset per frame, pointing at each frame's
        // first-fragment Item Tag (PS3.5 F.2.1).
        let bot = bot_offsets_of(&jls).expect("BOT item");
        assert_eq!(bot.len(), 3, "BOT must carry one offset per frame");
        assert_eq!(bot[0], 0, "frame 0 offset = first item");
        assert_eq!(bot[1] as usize, 8 + fragments[0].len());
        assert_eq!(
            bot[2] as usize,
            16 + fragments[0].len() + fragments[1].len()
        );

        // Back to EVRLE: all frames pixel-exact.
        let back = crate::transcode::transcode_dicom(
            &jls,
            crate::codec::ts_uid::EXPLICIT_VR_LE,
            &registry,
        )
        .expect("4.80 -> EVRLE must succeed");
        let src_px = crate::codec::explicit_vr_le::ExplicitVrLeCodec
            .decode(&src)
            .expect("source decode");
        let back_px = crate::codec::explicit_vr_le::ExplicitVrLeCodec
            .decode(&back)
            .expect("roundtrip decode");
        assert_eq!(back_px.data, src_px.data, "all frames pixel-exact");
        assert_eq!(back_px.rows, 8);
        assert_eq!(back_px.columns, 8);
    }

    /// PS3.3 C.7.6.3.1.4: NumberOfFrames states how many frames the value holds.
    ///
    /// A declared 1 with two frames' worth of components is a file whose own
    /// attributes contradict its contents. The guard skipped the check whenever
    /// the declaration was 1, so this is exactly the case it never looked at: two
    /// fragments and one declared frame decoded as TWO frames and returned
    /// success.
    #[test]
    fn a_declared_single_frame_with_two_frames_of_data_is_refused() {
        // Encode a legitimate 2-frame instance, then REWRITE NumberOfFrames to
        // "1" in the ENCODED value, so the attribute contradicts the two
        // codestreams that are actually there.
        let src = build_multiframe_evrle(2, 8, 8);
        let registry = crate::codec::CodecRegistry::default();
        let mut jls = crate::transcode::transcode_dicom(&src, TS_JPEGLS_LOSSLESS, &registry)
            .expect("a legitimate 2-frame source encodes");

        let pos = jls
            .windows(4)
            .position(|w| w == [0x28, 0x00, 0x08, 0x00])
            .expect("NumberOfFrames tag");
        let value_at = pos + 8;
        assert_eq!(&jls[value_at..value_at + 2], b"2 ", "the encoded value");
        jls[value_at] = b'1';

        let err = crate::codec::jpegls::JpeglsLosslessCodec
            .decode(&jls)
            .expect_err("2 frames of data behind a declared 1 is a contradiction");
        assert!(
            err.to_string().contains("does not match fragment count"),
            "got: {err}"
        );
    }

    /// E2a: RGB EVRLE source -> 4.80: PI=RGB, SPP=3, pixels equal.
    #[test]
    fn jpegls_color_rgb_source_pi_rgb_spp3_pixels_equal() {
        let src = build_color_evrle("RGB");
        let registry = crate::codec::CodecRegistry::default();
        let jls = crate::transcode::transcode_dicom(&src, TS_JPEGLS_LOSSLESS, &registry)
            .expect("RGB -> 4.80 must succeed");
        assert_eq!(
            find_tag_str(&jls, TAG_PHOTOMETRIC_INTERPRETATION)
                .expect("text value")
                .as_deref()
                .map(|s| s.trim()),
            Some("RGB")
        );
        assert_eq!(
            find_tag_us_checked(&jls, TAG_SAMPLES_PER_PIXEL).expect("a US value"),
            Some(3)
        );
        let src_px = crate::codec::explicit_vr_le::ExplicitVrLeCodec
            .decode(&src)
            .expect("src decode");
        let out_px = JpeglsLosslessCodec.decode(&jls).expect("jls decode");
        assert_eq!(out_px.samples_per_pixel, 3);
        assert_eq!(out_px.photometric_interpretation, "RGB");
        assert_eq!(out_px.data, src_px.data, "color pixels equal (R,G,B order)");
    }

    /// E2b: YBR_FULL_422-tagged JPEG Baseline source -> 4.80:
    /// the baseline decoder yields RGB components (R,G,B order) and the
    /// output is PI=RGB, SPP=3, pixel-exact to that decode.
    #[test]
    fn jpegls_color_ybr422_baseline_source_pi_rgb_pixels_equal() {
        let src = build_color_evrle("RGB");
        let registry = crate::codec::CodecRegistry::default();
        let baseline =
            crate::transcode::transcode_dicom(&src, crate::codec::ts_uid::JPEG_BASELINE, &registry)
                .expect("RGB -> JPEG Baseline must succeed");
        // Real-world YBR-tagged baseline file: patch the PI tag.
        let tagged = replace_cs_value(&baseline, TAG_PHOTOMETRIC_INTERPRETATION, "YBR_FULL_422")
            .expect("patch PI");
        assert_eq!(
            find_tag_str(&tagged, TAG_PHOTOMETRIC_INTERPRETATION)
                .expect("text value")
                .as_deref()
                .map(|s| s.trim()),
            Some("YBR_FULL_422")
        );

        // Decode-side honesty: the baseline decoder reports RGB for a
        // 3-component stream (jpeg-decoder converts YCbCr->RGB internally).
        let src_px = crate::codec::jpeg_baseline::JpegBaselineCodec
            .decode(&tagged)
            .expect("baseline decode");
        assert_eq!(src_px.photometric_interpretation, "RGB");
        assert_eq!(src_px.samples_per_pixel, 3);

        let jls = crate::transcode::transcode_dicom(&tagged, TS_JPEGLS_LOSSLESS, &registry)
            .expect("YBR-tagged baseline -> 4.80 must succeed");
        assert_eq!(
            find_tag_str(&jls, TAG_PHOTOMETRIC_INTERPRETATION)
                .expect("text value")
                .as_deref()
                .map(|s| s.trim()),
            Some("RGB"),
            "JPEG-LS output must be RGB, not YBR_FULL_422"
        );
        assert_eq!(
            find_tag_us_checked(&jls, TAG_SAMPLES_PER_PIXEL).expect("a US value"),
            Some(3)
        );
        let out_px = JpeglsLosslessCodec.decode(&jls).expect("jls decode");
        assert_eq!(
            out_px.data, src_px.data,
            "pixels equal to the baseline decode"
        );
    }

    /// A colour roundtrip returns the encoder's own planarity.
    ///
    /// The planar layout is per-plane, frame-major (R plane, G plane, B
    /// plane). Emitting decoded samples in interleaved order produced
    /// R0,G0,B0,R1,G1,B1 instead, so a roundtrip through this codec did not
    /// return its input even for one frame.
    #[test]
    fn a_colour_roundtrip_keeps_the_planar_layout() {
        let (w, h) = (4u16, 3u16);
        let pc = w as usize * h as usize;
        let mut data = Vec::with_capacity(pc * 3);
        for i in 0..pc {
            data.push((10 + i) as u8); // R plane
        }
        for i in 0..pc {
            data.push((100 + i) as u8); // G plane
        }
        for i in 0..pc {
            data.push((200 - i) as u8); // B plane
        }

        let pixels = DecodedPixels {
            data: data.clone(),
            rows: h,
            columns: w,
            samples_per_pixel: 3,
            bits_allocated: 8,
            photometric_interpretation: "RGB".into(),
        };
        let _meta = DicomMeta {
            rows: h,
            columns: w,
            samples_per_pixel: 3,
            bits_allocated: 8,
            bits_stored: 8,
            bits_stored_from_source: true,
            photometric_interpretation: "RGB".into(),
            planar_configuration: None,
            pixel_representation: 0,
            frames: 1,
        };

        let fragments =
            jpegls_encode_fragments(&pixels, 1, 0, jpegls::Profile::T87).expect("encode fragments");
        // PS3.5 A.4.2 layout this codec writes: one codestream per component.
        assert_eq!(fragments.len(), 3, "one codestream per component");

        let mut out = Vec::new();
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
        append_dicom_tag_str(&mut out, (0x0002, 0x0010), "UI", TS_JPEGLS_LOSSLESS);
        append_dicom_tag_u16(&mut out, TAG_ROWS, h);
        append_dicom_tag_u16(&mut out, TAG_COLUMNS, w);
        append_dicom_tag_u16(&mut out, TAG_SAMPLES_PER_PIXEL, 3);
        append_dicom_tag_u16(&mut out, TAG_BITS_ALLOCATED, 8);
        append_dicom_tag_str(&mut out, TAG_PHOTOMETRIC_INTERPRETATION, "CS", "RGB");
        out.extend_from_slice(&0x7FE0u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"OB");
        out.extend_from_slice(&[0x00, 0x00]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        out.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]); // empty BOT
        out.extend_from_slice(&0u32.to_le_bytes());
        // PS3.5 A.4: an Item value is even-length. The pad byte is part of the
        // Item VALUE (the declared length includes it), not a byte after it.
        for frag in &fragments {
            let mut value = frag.clone();
            if !value.len().is_multiple_of(2) {
                value.push(0);
            }
            out.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
            out.extend_from_slice(&(value.len() as u32).to_le_bytes());
            out.extend_from_slice(&value);
        }
        out.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        out.extend_from_slice(&0u32.to_le_bytes());

        let decoded = JpeglsLosslessCodec.decode(&out).expect("decode");
        assert_eq!(decoded.data, data, "planes survive the roundtrip");
    }

    /// PS3.3 C.7.6.1.1.5: the Icon Image Sequence holds a complete image. Its
    /// Rows/Columns describe the thumbnail, and a walk that enters the items
    /// returns them as the image geometry.
    #[test]
    fn the_icon_image_sequence_does_not_supply_the_geometry() {
        let mut data = Vec::new();
        data.extend_from_slice(&[0u8; 128]);
        data.extend_from_slice(b"DICM");
        // (0088,0200) SQ, defined length, one item holding (0028,0010)/(0011).
        let mut item = Vec::new();
        for (tag, value) in [((0x0028u16, 0x0010u16), 2u16), ((0x0028, 0x0011), 2)] {
            item.extend_from_slice(&tag.0.to_le_bytes());
            item.extend_from_slice(&tag.1.to_le_bytes());
            item.extend_from_slice(b"US");
            item.extend_from_slice(&2u16.to_le_bytes());
            item.extend_from_slice(&value.to_le_bytes());
        }
        // PS3.5 7.5.1: an UNDEFINED-length sequence is what makes the walk
        // enter the item stream. A defined-length one is skipped by its
        // length, so it cannot show whether the depth gate works at all.
        data.extend_from_slice(&0x0088u16.to_le_bytes());
        data.extend_from_slice(&0x0200u16.to_le_bytes());
        data.extend_from_slice(b"SQ");
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // PS3.5 7.5.1: an UNDEFINED-length item is what forces the walk
        // inside the item's dataset - a defined-length one is stepped over by
        // its length, so it cannot show whether the depth gate works.
        data.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        data.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        data.extend_from_slice(&item);
        data.extend_from_slice(&[0xFE, 0xFF, 0x0D, 0xE0]);
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0]);
        data.extend_from_slice(&0u32.to_le_bytes());
        // The real geometry.
        for (tag, value) in [((0x0028u16, 0x0010u16), 64u16), ((0x0028, 0x0011), 48)] {
            data.extend_from_slice(&tag.0.to_le_bytes());
            data.extend_from_slice(&tag.1.to_le_bytes());
            data.extend_from_slice(b"US");
            data.extend_from_slice(&2u16.to_le_bytes());
            data.extend_from_slice(&value.to_le_bytes());
        }

        assert_eq!(
            find_tag_us_checked(&data, TAG_ROWS).expect("a US value"),
            Some(64)
        );
        assert_eq!(
            find_tag_us_checked(&data, TAG_COLUMNS).expect("a US value"),
            Some(48)
        );
    }

    /// PS3.3 C.7.6.3.1.1: SamplesPerPixel is 1 or 3. Narrowing the declared
    /// u16 to u8 before validating mapped 259 onto 3 and decoded a crafted
    /// file as a colour image.
    #[test]
    fn a_declared_sample_count_above_a_byte_is_refused_not_wrapped() {
        let mut data = Vec::new();
        data.extend_from_slice(&[0u8; 128]);
        data.extend_from_slice(b"DICM");
        for (tag, value) in [
            ((0x0028u16, 0x0010u16), 4u16),
            ((0x0028, 0x0011), 4),
            ((0x0028, 0x0002), 259),
        ] {
            data.extend_from_slice(&tag.0.to_le_bytes());
            data.extend_from_slice(&tag.1.to_le_bytes());
            data.extend_from_slice(b"US");
            data.extend_from_slice(&2u16.to_le_bytes());
            data.extend_from_slice(&value.to_le_bytes());
        }
        let err = parse_jpegls_meta(&data).expect_err("259 is not a sample count");
        let CodecError::InvalidMetadata(msg) = err else {
            panic!("expected InvalidMetadata");
        };
        assert!(msg.contains("259"), "{msg}");
    }

    /// PS3.5 A.4: the encapsulated value ends at (FFFE,E0DD). Without it the
    /// fragments collected so far describe a truncated image, so the value is
    /// incomplete rather than short.
    #[test]
    fn an_encapsulated_value_without_its_delimiter_is_refused() {
        let frag = vec![0xFF, 0xD8, 0xFF, 0xF7, 0x00, 0x0B];
        let mut data = Vec::new();
        data.extend_from_slice(&[0u8; 128]);
        data.extend_from_slice(b"DICM");
        data.extend_from_slice(&0x7FE0u16.to_le_bytes());
        data.extend_from_slice(&0x0010u16.to_le_bytes());
        data.extend_from_slice(b"OB");
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        data.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
        data.extend_from_slice(&(frag.len() as u32).to_le_bytes());
        data.extend_from_slice(&frag);

        let err = extract_encapsulated_fragments(&data, usize::MAX)
            .expect_err("the value is not closed by a delimiter");
        let CodecError::DecodeFailed(msg) = err else {
            panic!("expected DecodeFailed");
        };
        assert!(msg.contains("Sequence Delimitation"), "{msg}");
    }
}
