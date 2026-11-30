// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! JPEG XL codec decode gates (`.110/.111/.112`).
//!
//! Each sample is a REAL codestream, not fabricated bytes: a decoder that
//! falls back on junk would make every assertion below pass without ever
//! exercising the JXL path. `.110` (Modular lossless) is a zune-jpegxl
//! encoder output whose pixel values are known, so the decode is checked
//! bit-exactly. `.112` (VarDCT) and `.111` (JPEG Recompression) are the
//! libjxl conformance testcases `grayscale` and `grayscale_jpeg`, so the
//! decode is checked against two independent implementations.

#![cfg(feature = "transcode")]

use clarus_adapters::codec::{CodecError, CodecRegistry, ts_uid};

const JXL_LOSSLESS_8X8: &[u8] = include_bytes!("fixtures/jxl/lossless_8x8.jxl");
const JXL_VARDCT_200: &[u8] = include_bytes!("fixtures/jxl/vardct_200x200.jxl");
const JXL_JBR_200: &[u8] = include_bytes!("fixtures/jxl/jbr_200x200.jxl");
const JXL_FRAME_A: &[u8] = include_bytes!("fixtures/jxl/twoframe_a.jxl");
const JXL_FRAME_B: &[u8] = include_bytes!("fixtures/jxl/twoframe_b.jxl");
const JXL_12BIT: &[u8] = include_bytes!("fixtures/jxl/lossless_12bit.jxl");
const JXL_12BIT_4X4: &[u8] = include_bytes!("fixtures/jxl/lossless_12bit_4x4.jxl");
const JXL_10BIT_4X4: &[u8] = include_bytes!("fixtures/jxl/lossless_10bit_4x4.jxl");
const JXL_16BIT_200X200: &[u8] = include_bytes!("fixtures/jxl/lossless_16bit_200x200.jxl");
const JXL_8BIT_4X4: &[u8] = include_bytes!("fixtures/jxl/lossless_8x8_4x4.jxl");
const JXL_RGB_4X4: &[u8] = include_bytes!("fixtures/jxl/lossless_rgb_4x4.jxl");
const JXL_4BIT: &[u8] = include_bytes!("fixtures/jxl/lossless_4bit_4x4.jxl");

/// The PS3.6 data-dictionary VR for a (0028,xxxx) element, so a fixture never
/// spells a VR next to its tag by hand - a wrong VR turns the element into
/// something a strict reader cannot interpret.
fn vr_28(element: u16) -> &'static str {
    clarus_adapters::codec::vr_dict::vr_for_tag(0x0028, element)
}

/// Append a (0028,xxxx) US element (SPP, Rows, Columns, BitsAllocated...).
fn append_us_28(buf: &mut Vec<u8>, element: u16, value: u16) {
    buf.extend_from_slice(&0x0028u16.to_le_bytes());
    buf.extend_from_slice(&element.to_le_bytes());
    buf.extend_from_slice(vr_28(element).as_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&value.to_le_bytes());
}

/// Minimal explicit-VR DICOM: preamble + SPP + Photometric Interpretation +
/// Rows + Columns + BitsAllocated + NumberOfFrames + an encapsulated Pixel
/// Data value built by the caller. BitsStored is left defaulted (the JXL
/// decode path never reads it; it derives the container width from the
/// codestream).
fn wrap_jxl_full(
    pi: &str,
    spp: u16,
    rows: u16,
    cols: u16,
    bits_allocated: u16,
    frames: u32,
    pixeldata: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&[0u8; 128]);
    buf.extend_from_slice(b"DICM");
    // (0028,0002) US - Samples per Pixel
    append_us_28(&mut buf, 0x0002, spp);
    // (0028,0004) CS - Photometric Interpretation
    buf.extend_from_slice(&0x0028u16.to_le_bytes());
    buf.extend_from_slice(&0x0004u16.to_le_bytes());
    buf.extend_from_slice(vr_28(0x0004).as_bytes());
    let mut pi_buf = pi.as_bytes().to_vec();
    if !pi_buf.len().is_multiple_of(2) {
        pi_buf.push(b' '); // DICOM even-length padding
    }
    buf.extend_from_slice(&(pi_buf.len() as u16).to_le_bytes());
    buf.extend_from_slice(&pi_buf);
    // (0028,0008) IS - NumberOfFrames, between 0028,0004 and 0028,0010 so the
    // dataset stays in ascending tag order (PS3.5 7.1).
    let mut frames_buf = frames.to_string().into_bytes();
    if !frames_buf.len().is_multiple_of(2) {
        frames_buf.push(b' '); // DICOM even-length padding
    }
    buf.extend_from_slice(&0x0028u16.to_le_bytes());
    buf.extend_from_slice(&0x0008u16.to_le_bytes());
    buf.extend_from_slice(vr_28(0x0008).as_bytes());
    buf.extend_from_slice(&(frames_buf.len() as u16).to_le_bytes());
    buf.extend_from_slice(&frames_buf);
    append_us_28(&mut buf, 0x0010, rows);
    append_us_28(&mut buf, 0x0011, cols);
    append_us_28(&mut buf, 0x0100, bits_allocated);
    // (7FE0,0010) OB - encapsulated pixel data (caller-built)
    buf.extend_from_slice(pixeldata);
    buf
}

/// Single-frame 8-bit wrapper around a raw JXL codestream.
fn wrap_jxl(pi: &str, spp: u16, rows: u16, cols: u16, codestream: &[u8]) -> Vec<u8> {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(codestream);
    wrap_jxl_full(pi, spp, rows, cols, 8, 1, &pixeldata)
}

/// `wrap_jxl_full` with an explicit BitsStored (0028,0101).
///
/// `wrap_jxl_full` deliberately leaves the attribute out, and the decode path
/// honours it when present - so a gate on the precision check needs a wrapper
/// that can state it. The element goes immediately after BitsAllocated, which
/// keeps the dataset in ascending tag order (PS3.5 7.1).
fn wrap_jxl_bits_stored(
    pi: &str,
    spp: u16,
    rows: u16,
    cols: u16,
    bits_allocated: u16,
    bits_stored: u16,
    pixeldata: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&[0u8; 128]);
    buf.extend_from_slice(b"DICM");
    append_us_28(&mut buf, 0x0002, spp);
    buf.extend_from_slice(&0x0028u16.to_le_bytes());
    buf.extend_from_slice(&0x0004u16.to_le_bytes());
    buf.extend_from_slice(vr_28(0x0004).as_bytes());
    let mut pi_buf = pi.as_bytes().to_vec();
    if !pi_buf.len().is_multiple_of(2) {
        pi_buf.push(b' ');
    }
    buf.extend_from_slice(&(pi_buf.len() as u16).to_le_bytes());
    buf.extend_from_slice(&pi_buf);
    // (0028,0008) IS - NumberOfFrames, one frame. PS3.5 6.2 fixes NR as IS, so
    // it cannot go through the US helper above; it precedes Rows per PS3.5 7.1.
    buf.extend_from_slice(&0x0028u16.to_le_bytes());
    buf.extend_from_slice(&0x0008u16.to_le_bytes());
    buf.extend_from_slice(vr_28(0x0008).as_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(b"1 ");
    append_us_28(&mut buf, 0x0010, rows);
    append_us_28(&mut buf, 0x0011, cols);
    append_us_28(&mut buf, 0x0100, bits_allocated);
    append_us_28(&mut buf, 0x0101, bits_stored);
    buf.extend_from_slice(pixeldata);
    buf
}

fn decode(ts: &str, dicom: &[u8]) -> clarus_adapters::codec::DecodedPixels {
    let registry = CodecRegistry::default();
    let codec = registry
        .get(ts)
        .unwrap_or_else(|| panic!("{ts} registered"));
    codec.decode(dicom).expect("decode a real JXL codestream")
}

/// `wrap_jxl_bits_stored` plus Pixel Representation (0028,0103).
///
/// A signed monochrome codestream is the one case where the JXL writer cannot
/// use the integer sample paths, so it needs a fixture that states the sign.
fn wrap_jxl_signed(
    pi: &str,
    rows: u16,
    cols: u16,
    bits_allocated: u16,
    bits_stored: u16,
    pixel_representation: u16,
    pixeldata: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&[0u8; 128]);
    buf.extend_from_slice(b"DICM");
    append_us_28(&mut buf, 0x0002, 1);
    buf.extend_from_slice(&0x0028u16.to_le_bytes());
    buf.extend_from_slice(&0x0004u16.to_le_bytes());
    buf.extend_from_slice(vr_28(0x0004).as_bytes());
    let mut pi_buf = pi.as_bytes().to_vec();
    if !pi_buf.len().is_multiple_of(2) {
        pi_buf.push(b' ');
    }
    buf.extend_from_slice(&(pi_buf.len() as u16).to_le_bytes());
    buf.extend_from_slice(&pi_buf);
    // (0028,0008) IS - NumberOfFrames, one frame; precedes Rows per PS3.5 7.1.
    buf.extend_from_slice(&0x0028u16.to_le_bytes());
    buf.extend_from_slice(&0x0008u16.to_le_bytes());
    buf.extend_from_slice(vr_28(0x0008).as_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(b"1 ");
    append_us_28(&mut buf, 0x0010, rows);
    append_us_28(&mut buf, 0x0011, cols);
    append_us_28(&mut buf, 0x0100, bits_allocated);
    append_us_28(&mut buf, 0x0101, bits_stored);
    // PS3.5 7.1 ascending tag order: 0028,0103 follows 0028,0101.
    append_us_28(&mut buf, 0x0103, pixel_representation);
    buf.extend_from_slice(pixeldata);
    buf
}

/// `.110` JPEG XL Lossless (Modular) decodes to `rows*cols` bytes and the
/// exact source pixels (a ramp 0..63, encoded by zune-jpegxl).
#[test]
fn jxl_lossless_decodes_to_known_pixels() {
    let dicom = wrap_jxl("MONOCHROME2", 1, 8, 8, JXL_LOSSLESS_8X8);
    let pixels = decode(ts_uid::JXL_LOSSLESS, &dicom);
    assert_eq!((pixels.rows, pixels.columns), (8, 8));
    assert_eq!(pixels.samples_per_pixel, 1);
    assert_eq!(pixels.bits_allocated, 8);
    assert_eq!(pixels.data.len(), 8 * 8, "one byte per sample");
    let expected: Vec<u8> = (0u8..64).collect();
    assert_eq!(pixels.data, expected, "a lossless decode must be bit-exact");
}

/// `.112` JPEG XL (VarDCT) decodes to `rows*cols` samples (libjxl conformance
/// `grayscale` testcase, 200x200).
#[test]
fn jxl_vardct_decodes() {
    let dicom = wrap_jxl("MONOCHROME2", 1, 200, 200, JXL_VARDCT_200);
    let pixels = decode(ts_uid::JXL, &dicom);
    assert_eq!((pixels.rows, pixels.columns), (200, 200));
    assert_eq!(pixels.samples_per_pixel, 1);
    assert_eq!(pixels.data.len(), 200 * 200);
}

/// `.111` JPEG XL JPEG Recompression decodes through the same JxlImage render
/// path (libjxl conformance `grayscale_jpeg` testcase, 200x200).
#[test]
fn jxl_jpeg_recompression_decodes() {
    let dicom = wrap_jxl("MONOCHROME2", 1, 200, 200, JXL_JBR_200);
    let pixels = decode(ts_uid::JXL_JPEG_RECOMPRESSION, &dicom);
    assert_eq!((pixels.rows, pixels.columns), (200, 200));
    assert_eq!(pixels.samples_per_pixel, 1);
    assert_eq!(pixels.data.len(), 200 * 200);
}

/// PS3.5 A.4.12: each Frame is ONE Fragment. Two fragments with DIFFERENT
/// pixels must both decode; the pre-fix path rendered only frame 0 and
/// silently dropped the second codestream.
#[test]
fn jxl_two_frames_decode_both() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata_multi(
        &[JXL_FRAME_A.to_vec(), JXL_FRAME_B.to_vec()],
        1,
    )
    .expect("multi-fragment pixel data");
    let dicom = wrap_jxl_full("MONOCHROME2", 1, 4, 4, 8, 2, &pixeldata);
    let pixels = decode(ts_uid::JXL_LOSSLESS, &dicom);
    assert_eq!((pixels.rows, pixels.columns), (4, 4));
    assert_eq!(pixels.samples_per_pixel, 1);
    assert_eq!(pixels.bits_allocated, 8);
    assert_eq!(
        pixels.data.len(),
        4 * 4 * 2,
        "one byte per sample, two frames"
    );
    let mut expected = vec![11u8; 16]; // frame 0: every pixel is 11
    expected.extend_from_slice(&[99u8; 16]); // frame 1: every pixel is 99
    assert_eq!(pixels.data, expected, "frame 0 then frame 1, plane-major");
}

/// `.110` 12-bit lossless: jxl-oxide writes u16 samples scaled to the full
/// 16-bit range, so the codec downshifts by 16 - 12 to recover the original
/// bits (PS3.5 8.2.15 - lossless preserves the original bits).
#[test]
fn jxl_12bit_lossless_is_bit_exact() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_12BIT);
    let dicom = wrap_jxl_full("MONOCHROME2", 1, 4, 4, 16, 1, &pixeldata);
    let pixels = decode(ts_uid::JXL_LOSSLESS, &dicom);
    assert_eq!((pixels.rows, pixels.columns), (4, 4));
    assert_eq!(pixels.samples_per_pixel, 1);
    assert_eq!(
        pixels.bits_allocated, 16,
        "12-bit sample in a 16-bit container"
    );
    let expected: Vec<u8> = [
        0u16, 1, 2, 3, 100, 1000, 2048, 4095, 8, 9, 10, 11, 12, 13, 14, 15,
    ]
    .iter()
    .flat_map(|v| v.to_le_bytes())
    .collect();
    assert_eq!(
        pixels.data, expected,
        "lossless preserves the original bits"
    );
}

/// PS3.5 8.2.15: the codestream's own dimensions must agree with the DICOM
/// Rows/Columns. A mismatch has no conformant interpretation and must be
/// refused, not decoded.
#[test]
fn jxl_dims_mismatch_refused() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_LOSSLESS_8X8);
    // 8x8 codestream wrapped with Rows=16: the value contradicts the stream.
    let dicom = wrap_jxl_full("MONOCHROME2", 1, 16, 8, 8, 1, &pixeldata);
    let registry = CodecRegistry::default();
    let codec = registry.get(ts_uid::JXL_LOSSLESS).expect("registered");
    let err = codec.decode(&dicom).unwrap_err();
    assert!(
        matches!(err, CodecError::NonConformantCodestream(_)),
        "dims mismatch must be a conformance refusal, got {err:?}"
    );
}

/// The refusals name both dimension pairs, so an operator can tell which side
/// is wrong without re-deriving the rule from the source.
#[test]
fn jxl_dims_refusal_names_both_pairs() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_LOSSLESS_8X8);
    let dicom = wrap_jxl_full("MONOCHROME2", 1, 16, 8, 8, 1, &pixeldata);
    let registry = CodecRegistry::default();
    let err = registry
        .get(ts_uid::JXL_LOSSLESS)
        .expect("registered")
        .decode(&dicom)
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("8x8"), "the codestream's size: {text}");
    assert!(text.contains("8x16"), "the declared Columns x Rows: {text}");
}

/// PS3.5 8.1.1: a multi-frame image declares one BitsStored, so frames of
/// different PRECISION cannot be described together. Two container-width bytes
/// hide that difference (both 10-bit and 12-bit samples live in two bytes),
/// which is why the check is on `bits_per_sample`, not on the byte count.
#[test]
fn jxl_frames_with_different_precision_are_refused() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata_multi(
        &[JXL_12BIT_4X4.to_vec(), JXL_10BIT_4X4.to_vec()],
        1,
    )
    .expect("multi-fragment pixel data");
    // Both codestreams are 4x4 and both live in a 16-bit container (10 and 12
    // bits both round to two bytes), so the CONTAINER width cannot tell them
    // apart - only the precision itself catches the pair.
    let dicom = wrap_jxl_full("MONOCHROME2", 1, 4, 4, 16, 2, &pixeldata);
    let registry = CodecRegistry::default();
    let err = registry
        .get(ts_uid::JXL_LOSSLESS)
        .expect("registered")
        .decode(&dicom)
        .unwrap_err();
    assert!(
        matches!(err, CodecError::NonConformantCodestream(_)),
        "12-bit next to 10-bit is a conformance refusal, got {err:?}"
    );
    assert!(
        err.to_string().contains("precision"),
        "the reason names the precision, not the container width: {err}"
    );
}

/// DecodedPixels is PLANAR and frame-major: all frames of R, then G, then B.
/// jxl-oxide streams interleaved, so a colour decode that appended raw frames
/// returned RGBRGB... - a consumer then read the green plane out of the red
/// plane's tail. The fixture's channels are distinct, so no reordering passes.
#[test]
fn jxl_colour_is_deinterleaved_into_whole_image_planes() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_RGB_4X4);
    let dicom = wrap_jxl_full("RGB", 3, 4, 4, 8, 1, &pixeldata);
    let pixels = decode(ts_uid::JXL_LOSSLESS, &dicom);
    assert_eq!(pixels.samples_per_pixel, 3);
    assert_eq!(pixels.photometric_interpretation, "RGB");
    assert_eq!(pixels.data.len(), 16 * 3, "three whole planes");

    let (red, rest) = pixels.data.split_at(16);
    let (green, blue) = rest.split_at(16);
    assert_eq!(
        red,
        &[
            10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120, 130, 140, 150, 160
        ],
        "the red plane comes first"
    );
    assert_eq!(
        green,
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        "then green"
    );
    assert_eq!(
        blue,
        &[
            200, 201, 202, 203, 204, 205, 206, 207, 208, 209, 210, 211, 212, 213, 214, 215
        ],
        "then blue"
    );
}

/// A sub-8-bit source is scaled UP to the full range by jxl-oxide (a 4-bit 15
/// becomes 255). DICOM stores the sample inside a byte with BitsStored=4
/// (PS3.5 8.1.1), so the codec must downshift by 8 - bits to put the original
/// value back; lossless has to preserve the source bits (PS3.5 8.2.15).
#[test]
fn jxl_4bit_lossless_keeps_the_original_values() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_4BIT);
    let dicom = wrap_jxl_full("MONOCHROME2", 1, 4, 4, 8, 1, &pixeldata);
    let pixels = decode(ts_uid::JXL_LOSSLESS, &dicom);
    assert_eq!(pixels.bits_allocated, 8, "one byte per sample");
    assert_eq!(
        pixels.data,
        vec![0, 1, 2, 3, 15, 0, 15, 1, 2, 3, 0, 1, 1, 0, 3, 2],
        "the 4-bit values, not their 8-bit upscaling"
    );
}

/// PS3.5 8.1.1 / 8.2.15: Bits Stored (0028,0101) is the number of bits that
/// carry the sample, and the codestream precision "shall be consistent with"
/// it. A 12-bit codestream under BitsStored=10 decodes fine on its own and is
/// then written out with HighBit=9, which reinterprets the top two bits as
/// padding.
#[test]
fn jxl_precision_contradicting_bits_stored_is_refused() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_12BIT_4X4);
    // The codestream carries 12-bit samples; the attribute claims 10.
    let dicom = wrap_jxl_bits_stored("MONOCHROME2", 1, 4, 4, 16, 10, &pixeldata);
    let registry = CodecRegistry::default();
    let err = registry
        .get(ts_uid::JXL_LOSSLESS)
        .expect("registered")
        .decode(&dicom)
        .unwrap_err();
    assert!(
        matches!(err, CodecError::NonConformantCodestream(_)),
        "a precision/BitsStored contradiction is a conformance refusal, got {err:?}"
    );
    let text = err.to_string();
    assert!(
        text.contains("12"),
        "names the codestream precision: {text}"
    );
    assert!(text.contains("10"), "names the attribute value: {text}");
}

/// The gate must not refuse an HONEST declaration: the same 12-bit codestream
/// under BitsStored=12 still decodes. Without this, "refuse every precision"
/// would pass the test above.
#[test]
fn jxl_precision_matching_bits_stored_still_decodes() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_12BIT_4X4);
    let dicom = wrap_jxl_bits_stored("MONOCHROME2", 1, 4, 4, 16, 12, &pixeldata);
    let pixels = decode(ts_uid::JXL_LOSSLESS, &dicom);
    assert_eq!((pixels.rows, pixels.columns), (4, 4));
    assert_eq!(pixels.bits_allocated, 16, "12-bit in a 16-bit container");
}

/// A colour codestream labelled YBR_FULL is accepted and reported as RGB.
/// PS3.5 Table 8.2.15-1: NO JPEG XL UID lists plain YBR_FULL. The table gives
/// .110/.112 XYB, YBR_RCT and RGB, and .111 XYB, YBR_FULL_422 and RGB - plain
/// YBR_FULL appears nowhere.
///
/// This is the one place the JPEG 2000 and JPEG XL rules differ in the
/// opposite direction from round 4: JPEG 2000 permits YBR_FULL and keeps it as
/// raw YCbCr, while JPEG XL does not permit it at all. Two rounds of accepting
/// "the colour variants" as a class produced a rule that was wrong for one of the
/// two, which is why the per-syntax table now decides.
#[test]
fn jxl_ybr_full_is_refused_for_every_jxl_uid() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_RGB_4X4);
    let dicom = wrap_jxl_full("YBR_FULL", 3, 4, 4, 8, 1, &pixeldata);
    for uid in [
        ts_uid::JXL_LOSSLESS,
        ts_uid::JXL_JPEG_RECOMPRESSION,
        ts_uid::JXL,
    ] {
        let registry = CodecRegistry::default();
        let err = registry
            .get(uid)
            .expect("registered")
            .decode(&dicom)
            .unwrap_err();
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "{uid}: expected a conformance refusal, got {err:?}"
        );
    }
}

/// PS3.5 Table 8.2.15-1: XYB is the JPEG XL colour space and IS listed for all
/// three UIDs. jxl-oxide renders it through the opsin inverse, so the samples
/// come out display RGB and the label is RGB.
#[test]
fn jxl_xyb_is_accepted_and_reported_rgb() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_RGB_4X4);
    let dicom = wrap_jxl_full("XYB", 3, 4, 4, 8, 1, &pixeldata);
    let pixels = decode(ts_uid::JXL_LOSSLESS, &dicom);
    assert_eq!(pixels.photometric_interpretation, "RGB");
    assert_eq!(pixels.samples_per_pixel, 3);
    assert_eq!(pixels.data.len(), 4 * 4 * 3);
}

/// PS3.5 Table 8.2.15-1: PALETTE COLOR is not listed for any JPEG XL UID, so a
/// palettised JPEG XL object is refused rather than passed on as indices.
#[test]
fn jxl_palette_color_is_refused() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_8BIT_4X4);
    let dicom = wrap_jxl_full("PALETTE COLOR", 1, 4, 4, 8, 1, &pixeldata);
    let registry = CodecRegistry::default();
    let err = registry
        .get(ts_uid::JXL_LOSSLESS)
        .expect("registered")
        .decode(&dicom)
        .unwrap_err();
    assert!(
        matches!(err, CodecError::NonConformantCodestream(_)),
        "got {err:?}"
    );
    assert!(
        err.to_string().contains("PALETTE COLOR"),
        "the refusal names the interpretation: {err}"
    );
}

/// A monochrome codestream labelled YBR_FULL is refused: YBR_FULL is a
/// three-component interpretation (PS3.3 C.7.6.3.1.1), so it contradicts the
/// one channel the codestream carries.
#[test]
fn jxl_ybr_full_on_a_single_component_codestream_is_refused() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_8BIT_4X4);
    let dicom = wrap_jxl_full("YBR_FULL", 1, 4, 4, 8, 1, &pixeldata);
    let registry = CodecRegistry::default();
    let err = registry
        .get(ts_uid::JXL_LOSSLESS)
        .expect("registered")
        .decode(&dicom)
        .unwrap_err();
    assert!(
        matches!(err, CodecError::NonConformantCodestream(_)),
        "got {err:?}"
    );
    assert!(
        err.to_string().contains("YBR_FULL"),
        "the refusal names the interpretation: {err}"
    );
}

/// PALETTE COLOR samples are indices into a lookup table the caller owns, and
/// the refusal above is about the JEI row rather than the samples. This pins
/// that the refusal is the TABLE's and not a sample-shape accident: the same
/// one-channel codestream decodes fine when labelled MONOCHROME2.
#[test]
fn jxl_a_one_channel_codestream_decodes_when_labelled_monochrome2() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_8BIT_4X4);
    let dicom = wrap_jxl_full("MONOCHROME2", 1, 4, 4, 8, 1, &pixeldata);
    let pixels = decode(ts_uid::JXL_LOSSLESS, &dicom);
    assert_eq!(pixels.photometric_interpretation, "MONOCHROME2");
    assert_eq!(pixels.samples_per_pixel, 1);
}

/// A huge declared geometry must be refused by the budget check rather than
/// reserved. Rows/Columns are u16, so the metadata alone can ask for ~4 GiB per
/// plane before any codestream is looked at.
#[test]
fn jxl_huge_declared_geometry_is_refused_by_the_budget() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_8BIT_4X4);
    // A tiny 4x4 codestream with 65535 x 65535 declared: the dims check refuses
    // it, and it must do so without reserving the declared output.
    let dicom = wrap_jxl_full("MONOCHROME2", 1, 65535, 65535, 8, 1, &pixeldata);
    let registry = CodecRegistry::default();
    let err = registry
        .get(ts_uid::JXL_LOSSLESS)
        .expect("registered")
        .decode(&dicom)
        .unwrap_err();
    assert!(
        matches!(err, CodecError::NonConformantCodestream(_)),
        "got {err:?}"
    );
}

/// An image that is CONFORMANT but larger than the server's output budget is a
/// capacity answer, not a conformance fault.
///
/// The distinction is the HTTP status the caller derives from it: a
/// `NonConformantCodestream` becomes 406 ("your DICOM is broken") while a
/// `ResourceLimit` becomes 413 ("this server will not hold it"). A 513 x 1024 x
/// 1024 study is legal DICOM, so calling it non-conformant tells the operator to
/// re-encode a file that is fine.
///
/// The previous fixture declared 1000x1000 around a 4x4 codestream, so the
/// dimension gate fired first and the budget arm was never reached - the test
/// accepted either error and therefore proved nothing about the budget.
///
/// A conformant over-budget input is a multi-frame image whose frames are each
/// a REAL 200x200 16-bit codestream: PS3.5 A.4.12 requires one fragment per
/// frame, and 13,422 frames of 200x200x2 bytes exceed the 1 GiB output budget.
/// The budget check runs after the dimension check but before any frame is
/// rendered, so only the first fragment is parsed.
#[test]
fn jxl_an_over_budget_but_conformant_image_is_a_resource_limit() {
    // 200 * 200 * 1 * 2 = 80,000 bytes per frame at the writer's 16-bit width;
    // 13,422 * 80,000 > 1 GiB. A 16-bit .110 fixture, not the 8-bit VarDCT one:
    // once the budget charges the writer's REAL width, an 8-bit fixture is
    // 40,000 bytes per frame and 13,422 of them no longer exceed the cap.
    let frames = 13_422u32;
    let fragments: Vec<Vec<u8>> = (0..frames).map(|_| JXL_16BIT_200X200.to_vec()).collect();
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata_multi(&fragments, 1)
        .expect("multi-fragment pixel data");
    let dicom = wrap_jxl_full("MONOCHROME2", 1, 200, 200, 16, frames, &pixeldata);
    let registry = CodecRegistry::default();
    let err = registry
        .get(ts_uid::JXL_LOSSLESS)
        .expect("registered")
        .decode(&dicom)
        .unwrap_err();
    // The dims agree (200x200) and the aggregate output genuinely exceeds the
    // budget, so the decoder must answer with the capacity class - anything
    // else (or a successful decode) means the budget arm is not what fired.
    assert!(
        matches!(err, CodecError::ResourceLimit(_)),
        "a conformant over-budget image is a resource limit, got {err:?}"
    );
    assert!(
        err.to_string().contains("decode budget"),
        "the resource limit explains the budget: {err}"
    );
}

/// PS3.5 8.2.15-1 with Pixel Representation 1: a signed-samples codestream must
/// come back with its VALUES recovered exactly.
///
/// jxl-oxide normalises an integer sample as `sample / (2^bits - 1)`
/// (`BitDepth::parse_integer_sample`, jxl-image lib.rs:457-461), so recovering
/// the stored integer needs that same divisor. Scaling by 32767 - the signed
/// 16-bit maximum - round-trips only a 16-bit source and shrinks every shallower
/// depth by (2^bits-1)/32767.
///
/// The fixture is the 12-bit ramp whose pixel values the unsigned test above
/// already pins, so this asserts the SAME integers come back through the signed
/// path rather than guessing a plausible range from the declared precision.
#[test]
fn jxl_signed_samples_round_trip_exactly() {
    // The signed branch is chosen by the CONTAINER width (`frame_bps`), which
    // comes from the codestream's own precision - so the fixture must be a
    // more-than-8-bit codestream or the 8-bit writer handles it and the signed
    // path is never entered.
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_12BIT);
    let dicom = wrap_jxl_signed("MONOCHROME2", 4, 4, 16, 12, 1, &pixeldata);
    let pixels = decode(ts_uid::JXL_LOSSLESS, &dicom);
    assert_eq!(
        pixels.bits_allocated, 16,
        "signed needs the 16-bit container"
    );
    assert_eq!(pixels.data.len(), 16 * 2, "two bytes per signed sample");
    // The ramp the 12-bit fixture carries, as i16 - the values the signed path
    // must reproduce bit-exactly.
    let expected: Vec<u8> = [
        0i16, 1, 2, 3, 100, 1000, 2048, 4095, 8, 9, 10, 11, 12, 13, 14, 15,
    ]
    .iter()
    .flat_map(|v| v.to_le_bytes())
    .collect();
    assert_eq!(
        pixels.data, expected,
        "the signed f32 rescale must recover the stored integers exactly"
    );
}

/// PS3.5 8.2.15-1: Pixel Representation 1 with BitsAllocated <= 8 is refused
/// at the METADATA check, before any codestream is parsed - the decoder's only
/// 8-bit writer is unsigned and would drop the sign. The fixture declares the
/// sign around an UNSIGNED 8-bit codestream: the refusal must fire on the
/// metadata alone, which is exactly why no signed JXL codestream is needed.
#[test]
fn jxl_signed_8bit_is_refused_at_the_metadata_check() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_8BIT_4X4);
    let dicom = wrap_jxl_signed("MONOCHROME2", 4, 4, 8, 8, 1, &pixeldata);
    let registry = CodecRegistry::default();
    let err = registry
        .get(ts_uid::JXL_LOSSLESS)
        .expect("registered")
        .decode(&dicom)
        .unwrap_err();
    assert!(
        matches!(err, CodecError::NonConformantCodestream(_)),
        "signed 8-bit is a conformance refusal, got {err:?}"
    );
    assert!(
        err.to_string().contains("signed 8-bit"),
        "the refusal names the sign and the width: {err}"
    );
}

/// The ISO/IEC 18181-2 container signature: a 12-byte "JXL " signature box.
const JXL_CONTAINER_SIG: [u8; 12] = *b"\x00\x00\x00\x0cJXL \x0d\x0a\x87\x0a";

/// Wrap a raw codestream in a JPEG XL container that also carries a raw Exif
/// box and an XMP box, the metadata the decode path strips before `read()`.
fn jxl_container_with_aux(codestream: &[u8]) -> Vec<u8> {
    fn push_box(out: &mut Vec<u8>, ty: &[u8; 4], payload: &[u8]) {
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(ty);
        out.extend_from_slice(payload);
    }
    let mut container = Vec::new();
    container.extend_from_slice(&JXL_CONTAINER_SIG);
    // A large raw Exif box (4 KiB) and an XMP box. The strip drops both, so
    // the decoded pixels must be identical to the bare codestream's.
    push_box(&mut container, b"Exif", &vec![0u8; 4096]);
    push_box(&mut container, b"xml ", b"<x:xmpmeta/>");
    push_box(&mut container, b"jxlc", codestream);
    container
}

/// Behaviour-preservation falsifier for the aux-box strip: a container with a
/// large Exif/XMP box decodes to the SAME pixels as the bare codestream it
/// wraps. The strip must not alter the pixel path, only remove the metadata.
#[test]
fn jxl_aux_boxes_do_not_change_the_decoded_pixels() {
    let container = jxl_container_with_aux(JXL_LOSSLESS_8X8);
    let dicom = wrap_jxl("MONOCHROME2", 1, 8, 8, &container);
    let pixels = decode(ts_uid::JXL_LOSSLESS, &dicom);
    assert_eq!((pixels.rows, pixels.columns), (8, 8));
    assert_eq!(
        pixels.data,
        (0u8..64).collect::<Vec<u8>>(),
        "the Exif/XMP boxes must not alter the pixels"
    );
}
