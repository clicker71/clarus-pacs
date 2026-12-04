// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! One table for the Photometric Interpretation each encapsulated codec accepts.
//!
//! Every decoder used to decide this for itself: a `match` on the source
//! interpretation per codec, each one written from the previous review's
//! finding. The result was four rounds of accepting one variant and being told
//! about the next, because the rules live in per-syntax TABLES and a `match`
//! arm cannot express "YBR_ICT for .91 and .203 but not .90".
//!
//! The authority is PS3.5 tables 8.2.1-1 / 8.2.1-2 (JPEG), 8.2.3-1 (JPEG-LS),
//! 8.2.4-1 (JPEG 2000), 8.2.14-1 (HTJ2K) and 8.2.15-1 (JPEG XL). This module
//! is that table and nothing else: what the decoders DO with the samples is
//! recorded per cell in `Outcome` so the reason a variant is accepted (and how
//! it is labelled) is visible next to the rule that accepts it.

use super::CodecError;
use super::ts_uid;

// The per-UID allowance lists, transcribed from PS3.5 tables 8.2.1-1/-2,
// 8.2.3-1, 8.2.4-1, 8.2.14-1 and 8.2.15-1. Kept as a static table - not
// generated at build time - so the build reads no file outside this crate.
// Decoder-specific output labels stay in Rust.
pub(crate) const PHOTOMETRIC_ALLOWANCE: &[(&str, &[&str])] = &[
    (
        crate::codec::ts_uid::JPEG_BASELINE,
        &["MONOCHROME1", "MONOCHROME2", "YBR_FULL_422", "RGB"],
    ),
    (
        crate::codec::ts_uid::JPEG_LOSSLESS,
        &[
            "MONOCHROME1",
            "MONOCHROME2",
            "PALETTE COLOR",
            "YBR_FULL",
            "RGB",
        ],
    ),
    (
        crate::codec::ts_uid::JPEG_LOSSLESS_SV1,
        &[
            "MONOCHROME1",
            "MONOCHROME2",
            "PALETTE COLOR",
            "YBR_FULL",
            "RGB",
        ],
    ),
    (
        crate::codec::ts_uid::JPEGLS_LOSSLESS,
        &[
            "MONOCHROME1",
            "MONOCHROME2",
            "PALETTE COLOR",
            "YBR_FULL",
            "RGB",
        ],
    ),
    (
        crate::codec::ts_uid::JPEGLS_NEAR_LOSSLESS,
        &["MONOCHROME1", "MONOCHROME2", "YBR_FULL", "RGB"],
    ),
    (
        crate::codec::ts_uid::JPEG2000_LOSSLESS,
        &[
            "MONOCHROME1",
            "MONOCHROME2",
            "PALETTE COLOR",
            "YBR_RCT",
            "RGB",
            "YBR_FULL",
        ],
    ),
    (
        crate::codec::ts_uid::JPEG2000_LOSSY,
        &[
            "MONOCHROME1",
            "MONOCHROME2",
            "YBR_RCT",
            "YBR_ICT",
            "RGB",
            "YBR_FULL",
        ],
    ),
    (
        crate::codec::ts_uid::HTJ2K_LOSSLESS,
        &[
            "MONOCHROME1",
            "MONOCHROME2",
            "PALETTE COLOR",
            "YBR_RCT",
            "RGB",
            "YBR_FULL",
        ],
    ),
    (
        crate::codec::ts_uid::HTJ2K_LOSSLESS_RPCL,
        &[
            "MONOCHROME1",
            "MONOCHROME2",
            "PALETTE COLOR",
            "YBR_RCT",
            "RGB",
            "YBR_FULL",
        ],
    ),
    (
        crate::codec::ts_uid::HTJ2K_LOSSY,
        &[
            "MONOCHROME1",
            "MONOCHROME2",
            "YBR_RCT",
            "YBR_ICT",
            "RGB",
            "YBR_FULL",
        ],
    ),
    (
        crate::codec::ts_uid::JXL_LOSSLESS,
        &["MONOCHROME1", "MONOCHROME2", "XYB", "YBR_RCT", "RGB"],
    ),
    (
        crate::codec::ts_uid::JXL_JPEG_RECOMPRESSION,
        &["MONOCHROME2", "YBR_FULL_422", "XYB", "RGB"],
    ),
    (
        crate::codec::ts_uid::JXL,
        &["MONOCHROME1", "MONOCHROME2", "XYB", "YBR_RCT", "RGB"],
    ),
];

/// The decoder family, which selects the PS3.5 table that governs the syntax.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CodecFamily {
    /// JPEG 2000 and HTJ2K (5/3 and 9/7 wavelets, block coder per CAP marker).
    Jpeg2000,
    /// JPEG XL.
    Jxl,
    /// JPEG Baseline (Sequential DCT, SOF0).
    JpegBaseline,
    /// JPEG Lossless Process 14 / 14.1 (SOF3).
    JpegLossless,
    /// JPEG-LS.
    Jpegls,
}

/// What the samples in the decoded buffer actually are, and the label that
/// describes them truthfully.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Outcome {
    /// Samples are display RGB.
    Rgb,
    /// Grayscale, white-means-minimum.
    Monochrome1,
    /// Grayscale, white-means-maximum.
    Monochrome2,
    /// Palette indices; the transcode pipeline applies the lookup table.
    Palette,
    /// Samples are raw Y, Cb, Cr, unconverted.
    YbrFull,
}

impl Outcome {
    /// The Photometric Interpretation to report for this outcome.
    fn label(self) -> &'static str {
        match self {
            Outcome::Rgb => "RGB",
            Outcome::Monochrome1 => "MONOCHROME1",
            Outcome::Monochrome2 => "MONOCHROME2",
            Outcome::Palette => "PALETTE COLOR",
            Outcome::YbrFull => "YBR_FULL",
        }
    }
}

/// Trim the insignificant padding of a CS value (PS3.5 6.2).
///
/// A CS value is padded with SPACE, and NUL appears in real files where a
/// writer reached for the PS3.5 7.1 generic pad byte. Both are insignificant at
/// BOTH ends: the earlier readers trimmed only the tail, so " RGB" (a source
/// that padded to a fixed field width) matched nothing and fell through to the
/// default - silently reading a colour image as monochrome.
pub(crate) fn trim_cs(bytes: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = bytes.len();
    while start < end && (bytes[start] == b' ' || bytes[start] == 0) {
        start += 1;
    }
    while end > start && (bytes[end - 1] == b' ' || bytes[end - 1] == 0) {
        end -= 1;
    }
    &bytes[start..end]
}

/// Map a raw CS value to its canonical name, or `None` if it is not one of the
/// interpretations the standard defines for encapsulated pixel data.
///
/// The names are the PS3.3 C.7.6.3.1.1 Table C.7-11.4 defined terms. A private
/// or misspelt value has no table row to look up and is reported as unknown, so
/// the caller refuses rather than guessing a polarity or a colour space.
pub(crate) fn normalize_pi(raw: &[u8]) -> Option<&'static str> {
    let trimmed = trim_cs(raw);
    // CS values are upper-case ASCII (PS3.5 6.2); the comparison is exact
    // rather than case-insensitive because a lower-case value is not the
    // defined term.
    Some(match trimmed {
        b"MONOCHROME1" => "MONOCHROME1",
        b"MONOCHROME2" => "MONOCHROME2",
        b"PALETTE COLOR" => "PALETTE COLOR",
        b"RGB" => "RGB",
        b"YBR_FULL" => "YBR_FULL",
        b"YBR_FULL_422" => "YBR_FULL_422",
        b"YBR_RCT" => "YBR_RCT",
        b"YBR_ICT" => "YBR_ICT",
        b"XYB" => "XYB",
        b"YBR_PARTIAL_422" => "YBR_PARTIAL_422",
        b"YBR_PARTIAL_420" => "YBR_PARTIAL_420",
        _ => return None,
    })
}

/// The per-UID allowance inside a syntax family.
///
/// Several families split their legal interpretations by UID, and the split is
/// not "lossless vs lossy" in a way a boolean captures: JPEG 2000 allows
/// PALETTE COLOR only for the lossless UIDs and YBR_ICT only for the lossy one,
/// while YBR_FULL is allowed for BOTH. Encoding that as two booleans would need
/// two of them and still not name which UID is which, so the table is keyed by
/// UID and the caller passes the UID it is actually decoding.
///
/// Look up the interpretations allowed for `uid` within `family`.
///
/// Returns `None` when the UID is not one this family governs, which is a
/// programming error rather than a property of the file: the caller selected
/// the codec by UID, so the two must agree.
fn allowance(family: CodecFamily, uid: &str) -> Option<&'static [&'static str]> {
    // The family is the caller's contract: the codec is selected by UID, so a
    // (family, uid) pair that does not line up is a programming error, not a
    // property of the file. The list itself is the generated table.
    if !family_governs(family, uid) {
        return None;
    }
    PHOTOMETRIC_ALLOWANCE
        .iter()
        .find(|(u, _)| *u == uid)
        .map(|(_, allowed)| *allowed)
}

/// Whether `family` governs `uid`, i.e. whether the caller's codec family and
/// the transfer syntax it selected are the pair the standard tables describe.
fn family_governs(family: CodecFamily, uid: &str) -> bool {
    match family {
        CodecFamily::Jpeg2000 => matches!(
            uid,
            ts_uid::JPEG2000_LOSSLESS
                | ts_uid::JPEG2000_LOSSY
                | ts_uid::HTJ2K_LOSSLESS
                | ts_uid::HTJ2K_LOSSLESS_RPCL
                | ts_uid::HTJ2K_LOSSY
        ),
        CodecFamily::Jxl => matches!(
            uid,
            ts_uid::JXL_LOSSLESS | ts_uid::JXL | ts_uid::JXL_JPEG_RECOMPRESSION
        ),
        CodecFamily::JpegBaseline => uid == ts_uid::JPEG_BASELINE,
        CodecFamily::JpegLossless => {
            matches!(uid, ts_uid::JPEG_LOSSLESS | ts_uid::JPEG_LOSSLESS_SV1)
        }
        CodecFamily::Jpegls => {
            matches!(uid, ts_uid::JPEGLS_LOSSLESS | ts_uid::JPEGLS_NEAR_LOSSLESS)
        }
    }
}

/// Decide what to do with a declared interpretation, and what to call the result.
///
/// `spp` is the SamplesPerPixel (0028,0002) the DICOM object declares, i.e. how
/// many components the decoded buffer is expected to carry. The codestream's own
/// component count is checked separately by each decoder, because that is a
/// property of the file rather than of the attribute.
///
/// The two refusal classes are different and the message says which:
///
/// - a PI that contradicts SamplesPerPixel has no reading at all (PS3.3
///   C.7.6.3.1.1/C.7.6.3.1.2), so it is refused whatever the syntax;
/// - a PI that is self-consistent but not listed for this UID is a file whose
///   interpretation the syntax does not permit (PS3.5 8.2.x), which is a
///   conformance fault rather than a contradiction.
pub(crate) fn resolve_pi(
    codec: CodecFamily,
    uid: &str,
    pi: &str,
    spp: u8,
) -> Result<&'static str, CodecError> {
    let Some(canonical) = normalize_pi(pi.as_bytes()) else {
        return Err(CodecError::NonConformantCodestream(format!(
            "PhotometricInterpretation {pi:?} is not one of the defined terms of PS3.3 \
             Table C.7-11.4"
        )));
    };

    // PS3.3 C.7.6.3.1.1: a colour interpretation describes three samples and a
    // monochrome or palette one describes a single sample. This holds for every
    // syntax, so it is checked before the per-UID table - a contradiction is not
    // made legal by being listed.
    let wants_colour = matches!(
        canonical,
        "RGB"
            | "YBR_FULL"
            | "YBR_FULL_422"
            | "YBR_RCT"
            | "YBR_ICT"
            | "XYB"
            | "YBR_PARTIAL_422"
            | "YBR_PARTIAL_420"
    );
    let expected_spp = if wants_colour { 3 } else { 1 };
    if spp != expected_spp {
        return Err(CodecError::NonConformantCodestream(format!(
            "PhotometricInterpretation {canonical} requires SamplesPerPixel {expected_spp}, but \
             the object declares {spp} (PS3.3 C.7.6.3.1.1/C.7.6.3.1.2)"
        )));
    }

    let allowed = allowance(codec, uid).ok_or_else(|| {
        CodecError::NonConformantCodestream(format!(
            "internal: transfer syntax {uid} is not governed by the {codec:?} photometric table"
        ))
    })?;
    if !allowed.contains(&canonical) {
        return Err(CodecError::NonConformantCodestream(format!(
            "PhotometricInterpretation {canonical} is not permitted for transfer syntax {uid} \
             (PS3.5 8.2; allowed: {})",
            allowed.join(", ")
        )));
    }

    Ok(outcome_for(canonical)?.label())
}

/// What the decoder's samples are, given a permitted interpretation.
///
/// The distinction the resolver makes is between an interpretation the DECODER
/// has already undone and one it has not:
///
/// - JPEG 2000 YBR_RCT / YBR_ICT declare a multiple-component transform in COD,
///   and the engine applies its inverse during decode (`j2k` 0.10:
///   `tile.mct = cod.mct`, then `direct_plan.rs` applies it), so the samples
///   come out RGB and must be labelled RGB.
/// - JPEG Lossless and JPEG-LS carry no component transform at all, so the
///   samples are exactly as stored. A YBR_FULL object therefore yields raw
///   Y,Cb,Cr and must be labelled YBR_FULL, not RGB: relabelling would put Cb
///   in green and Cr in blue. The transcode pipeline converts it in its
///   colour-space step, which is the only place that conversion belongs.
/// - YBR_FULL_422 under JPEG Baseline is the same shape: `jpeg-decoder`
///   up-samples and converts it to RGB itself (`color_convert_line_ycbcr`), so
///   the samples really are RGB.
fn outcome_for(canonical: &'static str) -> Result<Outcome, CodecError> {
    Ok(match canonical {
        "RGB" => Outcome::Rgb,
        "YBR_RCT" | "YBR_ICT" | "XYB" | "YBR_FULL_422" => Outcome::Rgb,
        "MONOCHROME1" => Outcome::Monochrome1,
        "MONOCHROME2" => Outcome::Monochrome2,
        "PALETTE COLOR" => Outcome::Palette,
        "YBR_FULL" => Outcome::YbrFull,
        other => {
            return Err(CodecError::NonConformantCodestream(format!(
                "PhotometricInterpretation {other} is listed for this transfer syntax but this \
                 decoder has no output contract for it"
            )));
        }
    })
}

/// [`resolve_pi`] for a codec that returns Y,Cb,Cr UNCONVERTED.
///
/// JPEG Lossless and JPEG-LS store whatever the encoder wrote and apply no
/// transform, so the two colour interpretations they may declare end up as
/// different samples: RGB stays RGB, YBR_FULL stays YCbCr. The generic
/// [`resolve_pi`] would have to relabel one of them, so those two codecs call
/// this instead and keep the distinction. Splitting it out rather than adding a
/// boolean keeps the decision in the table where it can be read.
pub(crate) fn resolve_pi_untransformed(
    codec: CodecFamily,
    uid: &str,
    pi: &str,
    spp: u8,
) -> Result<&'static str, CodecError> {
    let canonical = normalize_pi(pi.as_bytes())
        .ok_or_else(|| {
            CodecError::NonConformantCodestream(format!(
                "PhotometricInterpretation {pi:?} is not one of the defined terms of PS3.3 \
                 Table C.7-11.4"
            ))
        })
        .and_then(|canonical| {
            // Share the contradiction and allowance checks with `resolve_pi`
            // by running it first: a refusal there is authoritative, and a pass
            // means the interpretation is legal for this UID.
            resolve_pi(codec, uid, canonical, spp)?;
            Ok(canonical)
        })?;
    Ok(outcome_for_untransformed(canonical))
}

/// The label for a permitted interpretation whose samples are as stored.
fn outcome_for_untransformed(canonical: &'static str) -> &'static str {
    match canonical {
        "YBR_FULL" => "YBR_FULL",
        "PALETTE COLOR" => "PALETTE COLOR",
        "MONOCHROME1" => "MONOCHROME1",
        // MONOCHROME2 fell into the `_` arm and came back labelled RGB, so a
        // one-channel JPEG Lossless / JPEG-LS object whose samples are
        // grayscale was reported as three-channel colour. The polarity is a
        // property of the attribute, not of the decode, and must survive it.
        "MONOCHROME2" => "MONOCHROME2",
        // RGB is the only remaining term the untransformed codecs may declare
        // (the allowance check already refused everything else).
        _ => "RGB",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PS3.5 6.2: leading AND trailing SPACE and NUL are insignificant.
    #[test]
    fn cs_padding_is_trimmed_at_both_ends() {
        assert_eq!(normalize_pi(b"RGB"), Some("RGB"));
        assert_eq!(normalize_pi(b" RGB"), Some("RGB"));
        assert_eq!(normalize_pi(b"RGB "), Some("RGB"));
        assert_eq!(normalize_pi(b"  RGB  "), Some("RGB"));
        assert_eq!(normalize_pi(b" MONOCHROME1"), Some("MONOCHROME1"));
        assert_eq!(normalize_pi(b"MONOCHROME2\0"), Some("MONOCHROME2"));
        assert_eq!(normalize_pi(b"\0PALETTE COLOR\0"), Some("PALETTE COLOR"));
        // A private value is not a defined term.
        assert_eq!(normalize_pi(b"MY_COLOUR"), None);
        assert_eq!(normalize_pi(b""), None);
        assert_eq!(normalize_pi(b"   "), None);
    }

    /// PS3.3 C.7.6.3.1.1: a colour interpretation needs three samples.
    #[test]
    fn a_pi_contradicting_samples_per_pixel_is_refused_in_every_family() {
        for family in [
            CodecFamily::Jpeg2000,
            CodecFamily::Jxl,
            CodecFamily::JpegBaseline,
            CodecFamily::JpegLossless,
            CodecFamily::Jpegls,
        ] {
            let uid = match family {
                CodecFamily::Jpeg2000 => ts_uid::JPEG2000_LOSSLESS,
                CodecFamily::Jxl => ts_uid::JXL_LOSSLESS,
                CodecFamily::JpegBaseline => ts_uid::JPEG_BASELINE,
                CodecFamily::JpegLossless => ts_uid::JPEG_LOSSLESS,
                CodecFamily::Jpegls => ts_uid::JPEGLS_LOSSLESS,
            };
            let err = resolve_pi(family, uid, "RGB", 1).unwrap_err();
            assert!(
                matches!(err, CodecError::NonConformantCodestream(_)),
                "{family:?} RGB with spp=1: {err:?}"
            );
            let err = resolve_pi(family, uid, "MONOCHROME2", 3).unwrap_err();
            assert!(
                matches!(err, CodecError::NonConformantCodestream(_)),
                "{family:?} MONOCHROME2 with spp=3: {err:?}"
            );
        }
    }

    /// The per-UID deltas are the reason this is a table: no single boolean can
    /// express them. Every row below is a cell of a PS3.5 8.2.x table.
    #[test]
    fn the_per_uid_deltas_match_the_standard_tables() {
        // PS3.5 8.2.4-1: YBR_ICT is the lossy UIDs only.
        assert!(resolve_pi(CodecFamily::Jpeg2000, ts_uid::JPEG2000_LOSSY, "YBR_ICT", 3).is_ok());
        assert!(resolve_pi(CodecFamily::Jpeg2000, ts_uid::HTJ2K_LOSSY, "YBR_ICT", 3).is_ok());
        assert!(
            resolve_pi(
                CodecFamily::Jpeg2000,
                ts_uid::JPEG2000_LOSSLESS,
                "YBR_ICT",
                3
            )
            .is_err(),
            ".90 must refuse YBR_ICT"
        );
        assert!(
            resolve_pi(CodecFamily::Jpeg2000, ts_uid::HTJ2K_LOSSLESS, "YBR_ICT", 3).is_err(),
            ".201 must refuse YBR_ICT"
        );

        // PS3.5 8.2.4-1 / 8.2.14-1: PALETTE COLOR is the lossless UIDs only.
        for uid in [
            ts_uid::JPEG2000_LOSSLESS,
            ts_uid::HTJ2K_LOSSLESS,
            ts_uid::HTJ2K_LOSSLESS_RPCL,
        ] {
            assert_eq!(
                resolve_pi(CodecFamily::Jpeg2000, uid, "PALETTE COLOR", 1).unwrap(),
                "PALETTE COLOR",
                "{uid} must accept PALETTE COLOR"
            );
        }
        for uid in [ts_uid::JPEG2000_LOSSY, ts_uid::HTJ2K_LOSSY] {
            assert!(
                resolve_pi(CodecFamily::Jpeg2000, uid, "PALETTE COLOR", 1).is_err(),
                "{uid} must refuse PALETTE COLOR"
            );
        }

        // YBR_FULL is allowed on BOTH sides of the JPEG 2000 split.
        for uid in [
            ts_uid::JPEG2000_LOSSLESS,
            ts_uid::JPEG2000_LOSSY,
            ts_uid::HTJ2K_LOSSLESS,
            ts_uid::HTJ2K_LOSSLESS_RPCL,
            ts_uid::HTJ2K_LOSSY,
        ] {
            assert_eq!(
                resolve_pi(CodecFamily::Jpeg2000, uid, "YBR_FULL", 3).unwrap(),
                "YBR_FULL",
                "{uid} must preserve YBR_FULL"
            );
        }

        // PS3.5 8.2.1-1: YBR_FULL_422 for baseline, not plain YBR_FULL.
        assert!(
            resolve_pi(
                CodecFamily::JpegBaseline,
                ts_uid::JPEG_BASELINE,
                "YBR_FULL_422",
                3
            )
            .is_ok()
        );
        assert!(
            resolve_pi(
                CodecFamily::JpegBaseline,
                ts_uid::JPEG_BASELINE,
                "YBR_FULL",
                3
            )
            .is_err()
        );

        // PS3.5 8.2.15-1: no JPEG XL UID lists PALETTE COLOR or YBR_FULL.
        for uid in [
            ts_uid::JXL_LOSSLESS,
            ts_uid::JXL_JPEG_RECOMPRESSION,
            ts_uid::JXL,
        ] {
            assert!(
                resolve_pi(CodecFamily::Jxl, uid, "PALETTE COLOR", 1).is_err(),
                "{uid} must refuse PALETTE COLOR"
            );
            assert!(
                resolve_pi(CodecFamily::Jxl, uid, "YBR_FULL", 3).is_err(),
                "{uid} must refuse YBR_FULL"
            );
        }
        // .111 is the narrow row: MONOCHROME1 and YBR_RCT are not listed.
        assert!(
            resolve_pi(
                CodecFamily::Jxl,
                ts_uid::JXL_JPEG_RECOMPRESSION,
                "MONOCHROME1",
                1
            )
            .is_err()
        );
        assert!(
            resolve_pi(
                CodecFamily::Jxl,
                ts_uid::JXL_JPEG_RECOMPRESSION,
                "YBR_RCT",
                3
            )
            .is_err()
        );
        assert!(
            resolve_pi(
                CodecFamily::Jxl,
                ts_uid::JXL_JPEG_RECOMPRESSION,
                "MONOCHROME2",
                1
            )
            .is_ok()
        );
        // .110 and .112 do list them.
        assert!(resolve_pi(CodecFamily::Jxl, ts_uid::JXL_LOSSLESS, "MONOCHROME1", 1).is_ok());
        assert!(resolve_pi(CodecFamily::Jxl, ts_uid::JXL, "YBR_RCT", 3).is_ok());

        // PS3.5 8.2.3-1: PALETTE COLOR is .80 only.
        assert!(
            resolve_pi(
                CodecFamily::Jpegls,
                ts_uid::JPEGLS_LOSSLESS,
                "PALETTE COLOR",
                1
            )
            .is_ok()
        );
        assert!(
            resolve_pi(
                CodecFamily::Jpegls,
                ts_uid::JPEGLS_NEAR_LOSSLESS,
                "PALETTE COLOR",
                1
            )
            .is_err()
        );
    }

    /// The transform a decoder applies decides the label, not the source name.
    #[test]
    fn a_decoder_that_undoes_the_transform_labels_rgb() {
        // j2k applies the inverse RCT/ICT during decode.
        assert_eq!(
            resolve_pi(
                CodecFamily::Jpeg2000,
                ts_uid::JPEG2000_LOSSLESS,
                "YBR_RCT",
                3
            )
            .unwrap(),
            "RGB"
        );
        assert_eq!(
            resolve_pi(CodecFamily::Jpeg2000, ts_uid::JPEG2000_LOSSY, "YBR_ICT", 3).unwrap(),
            "RGB"
        );
        // A codestream with no MCT returns Y,Cb,Cr unchanged.
        assert_eq!(
            resolve_pi(
                CodecFamily::Jpeg2000,
                ts_uid::JPEG2000_LOSSLESS,
                "YBR_FULL",
                3
            )
            .unwrap(),
            "YBR_FULL"
        );
        // jpeg-decoder converts baseline YCbCr to RGB itself.
        assert_eq!(
            resolve_pi(
                CodecFamily::JpegBaseline,
                ts_uid::JPEG_BASELINE,
                "YBR_FULL_422",
                3
            )
            .unwrap(),
            "RGB"
        );
    }

    /// JPEG Lossless / JPEG-LS store the components as written, so YBR_FULL
    /// stays YBR_FULL and RGB stays RGB.
    #[test]
    fn an_untransformed_decoder_keeps_ybr_full_distinct_from_rgb() {
        assert_eq!(
            resolve_pi_untransformed(
                CodecFamily::JpegLossless,
                ts_uid::JPEG_LOSSLESS,
                "YBR_FULL",
                3
            )
            .unwrap(),
            "YBR_FULL"
        );
        assert_eq!(
            resolve_pi_untransformed(CodecFamily::JpegLossless, ts_uid::JPEG_LOSSLESS, "RGB", 3)
                .unwrap(),
            "RGB"
        );
        // MONOCHROME2 single-channel stays MONOCHROME2: the fall-through arm
        // used to relabel a grayscale sample as three-channel RGB.
        assert_eq!(
            resolve_pi_untransformed(
                CodecFamily::JpegLossless,
                ts_uid::JPEG_LOSSLESS,
                "MONOCHROME2",
                1
            )
            .unwrap(),
            "MONOCHROME2"
        );
        assert_eq!(
            resolve_pi_untransformed(CodecFamily::Jpegls, ts_uid::JPEGLS_LOSSLESS, "YBR_FULL", 3)
                .unwrap(),
            "YBR_FULL"
        );
        // The contradiction rules still apply through the shared path.
        assert!(
            resolve_pi_untransformed(CodecFamily::Jpegls, ts_uid::JPEGLS_LOSSLESS, "RGB", 1)
                .is_err()
        );
    }

    /// A UID outside the family's table is a caller error, not a file property.
    #[test]
    fn a_uid_outside_the_family_is_refused_internally() {
        let err = resolve_pi(
            CodecFamily::JpegBaseline,
            ts_uid::JPEG2000_LOSSLESS,
            "RGB",
            3,
        )
        .unwrap_err();
        assert!(matches!(err, CodecError::NonConformantCodestream(_)));
        assert!(err.to_string().contains("not governed"));
    }

    /// The generated table must cover every transfer syntax the codec registry
    /// can select, keyed by its own UID, with at least one allowed PI - and no
    /// family may claim a UID it does not govern.
    #[test]
    fn the_generated_table_covers_every_governed_uid() {
        for (family, uids) in [
            (
                CodecFamily::Jpeg2000,
                &[
                    ts_uid::JPEG2000_LOSSLESS,
                    ts_uid::JPEG2000_LOSSY,
                    ts_uid::HTJ2K_LOSSLESS,
                    ts_uid::HTJ2K_LOSSLESS_RPCL,
                    ts_uid::HTJ2K_LOSSY,
                ][..],
            ),
            (
                CodecFamily::Jxl,
                &[
                    ts_uid::JXL_LOSSLESS,
                    ts_uid::JXL,
                    ts_uid::JXL_JPEG_RECOMPRESSION,
                ][..],
            ),
            (CodecFamily::JpegBaseline, &[ts_uid::JPEG_BASELINE][..]),
            (
                CodecFamily::JpegLossless,
                &[ts_uid::JPEG_LOSSLESS, ts_uid::JPEG_LOSSLESS_SV1][..],
            ),
            (
                CodecFamily::Jpegls,
                &[ts_uid::JPEGLS_LOSSLESS, ts_uid::JPEGLS_NEAR_LOSSLESS][..],
            ),
        ] {
            for uid in uids {
                assert!(family_governs(family, uid), "{family:?} governs {uid}");
                let allowed =
                    allowance(family, uid).expect("every governed UID has a generated row");
                assert!(!allowed.is_empty(), "{uid} has a non-empty allowance");
            }
        }
        assert!(!family_governs(
            CodecFamily::JpegBaseline,
            ts_uid::JPEG2000_LOSSLESS
        ));
    }
}
