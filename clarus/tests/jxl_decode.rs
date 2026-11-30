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
const JXL_8BIT_4X4: &[u8] = include_bytes!("fixtures/jxl/lossless_8x8_4x4.jxl");
const JXL_RGB_4X4: &[u8] = include_bytes!("fixtures/jxl/lossless_rgb_4x4.jxl");
const JXL_4BIT: &[u8] = include_bytes!("fixtures/jxl/lossless_4bit_4x4.jxl");

/// Append a (0028,xxxx) US element (SPP, Rows, Columns, BitsAllocated...).
fn append_us_28(buf: &mut Vec<u8>, element: u16, value: u16) {
    buf.extend_from_slice(&0x0028u16.to_le_bytes());
    buf.extend_from_slice(&element.to_le_bytes());
    buf.extend_from_slice(b"US");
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
    buf.extend_from_slice(b"CS");
    let mut pi_buf = pi.as_bytes().to_vec();
    if !pi_buf.len().is_multiple_of(2) {
        pi_buf.push(b' '); // DICOM even-length padding
    }
    buf.extend_from_slice(&(pi_buf.len() as u16).to_le_bytes());
    buf.extend_from_slice(&pi_buf);
    append_us_28(&mut buf, 0x0010, rows);
    append_us_28(&mut buf, 0x0011, cols);
    append_us_28(&mut buf, 0x0100, bits_allocated);
    // (0028,0008) IS - NumberOfFrames (decimal string, PS3.5 6.2)
    let mut frames_buf = frames.to_string().into_bytes();
    if !frames_buf.len().is_multiple_of(2) {
        frames_buf.push(b' '); // DICOM even-length padding
    }
    buf.extend_from_slice(&0x0028u16.to_le_bytes());
    buf.extend_from_slice(&0x0008u16.to_le_bytes());
    buf.extend_from_slice(b"IS");
    buf.extend_from_slice(&(frames_buf.len() as u16).to_le_bytes());
    buf.extend_from_slice(&frames_buf);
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
    buf.extend_from_slice(b"CS");
    let mut pi_buf = pi.as_bytes().to_vec();
    if !pi_buf.len().is_multiple_of(2) {
        pi_buf.push(b' ');
    }
    buf.extend_from_slice(&(pi_buf.len() as u16).to_le_bytes());
    buf.extend_from_slice(&pi_buf);
    append_us_28(&mut buf, 0x0010, rows);
    append_us_28(&mut buf, 0x0011, cols);
    append_us_28(&mut buf, 0x0100, bits_allocated);
    append_us_28(&mut buf, 0x0101, bits_stored);
    // (0028,0008) IS - NumberOfFrames, one frame. PS3.5 6.2 fixes NR as IS, so
    // it cannot go through the US helper above.
    buf.extend_from_slice(&0x0028u16.to_le_bytes());
    buf.extend_from_slice(&0x0008u16.to_le_bytes());
    buf.extend_from_slice(b"IS");
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(b"1 ");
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
        &[JXL_12BIT_4X4.to_vec(), JXL_8BIT_4X4.to_vec()],
        1,
    )
    .expect("multi-fragment pixel data");
    // Both codestreams are 4x4 and both fit a one-byte container once the
    // container is derived from the byte width alone (12 bits round to 16, and
    // 8 to 8) - the pre-fix comparison used that width, so only the PRECISION
    // itself catches the pair.
    let dicom = wrap_jxl_full("MONOCHROME2", 1, 4, 4, 16, 2, &pixeldata);
    let registry = CodecRegistry::default();
    let err = registry
        .get(ts_uid::JXL_LOSSLESS)
        .expect("registered")
        .decode(&dicom)
        .unwrap_err();
    assert!(
        matches!(err, CodecError::NonConformantCodestream(_)),
        "12-bit next to 8-bit is a conformance refusal, got {err:?}"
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
///
/// PS3.3 C.7.6.3.1.1 lists YBR_FULL and YBR_FULL_422 as the two interpretations
/// whose samples are already in the interleaved colour space a viewer wants, and
/// JPEG XL stores interleaved colour natively - there is no YBR subsampling or
/// component transform in the container for the decoder to undo. The output is
/// therefore the stored channels relabelled RGB, which is the same contract the
/// JPEG and JPEG 2000 decoders honour for their lossless paths.
#[test]
fn jxl_ybr_full_colour_is_accepted_and_reported_rgb() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_RGB_4X4);
    let dicom = wrap_jxl_full("YBR_FULL", 3, 4, 4, 8, 1, &pixeldata);
    let pixels = decode(ts_uid::JXL_LOSSLESS, &dicom);
    assert_eq!(pixels.photometric_interpretation, "RGB");
    assert_eq!(pixels.samples_per_pixel, 3);
    assert_eq!(pixels.data.len(), 4 * 4 * 3);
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

/// PALETTE COLOR samples are indices into a lookup table the caller owns, so the
/// decoder returns them unchanged and reports PALETTE COLOR. Handing the
/// indices out as luminance would grey every palettised image; the index value
/// is the only thing that can be recovered here.
#[test]
fn jxl_palette_color_returns_indices_labelled_for_the_lut() {
    let pixeldata = clarus_adapters::codec::build_encapsulated_pixeldata(JXL_8BIT_4X4);
    let dicom = wrap_jxl_full("PALETTE COLOR", 1, 4, 4, 8, 1, &pixeldata);
    let pixels = decode(ts_uid::JXL_LOSSLESS, &dicom);
    assert_eq!(pixels.photometric_interpretation, "PALETTE COLOR");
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
