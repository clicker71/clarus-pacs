// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! Shared DICOM metadata reader (the checked walker) consumed by the codecs.
//!
//! Not feature-gated: RLE needs it in the default build, while the JPEG-LS /
//! JPEG 2000 / JPEG Baseline / JPEG XL codecs (all behind `transcode`) read
//! the same attributes through the same walker. It lived in `jpegls`, which
//! is gated behind `transcode` because it depends on `pure_jpegls`, so the
//! default build failed once `rle` reached across the gate. Splitting the
//! parser out keeps `pure_jpegls` out of the default build without
//! duplicating the walker.

#![forbid(unsafe_code)]

use super::{
    CodecError, DicomMeta, TAG_BITS_ALLOCATED, TAG_BITS_STORED, TAG_COLUMNS, TAG_NUMBER_OF_FRAMES,
    TAG_PHOTOMETRIC_INTERPRETATION, TAG_PIXEL_REPRESENTATION, TAG_ROWS, TAG_SAMPLES_PER_PIXEL,
};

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

/// EightOrSixteen policy wrapper used by the JPEG-LS and JPEG XL decoders,
/// both gated behind `transcode`; the default build reaches the reader through
/// [`parse_meta_with_policy`] directly, so the wrapper is dead without the
/// feature.
#[cfg_attr(not(feature = "transcode"), allow(dead_code))]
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
            // PS3.5 6.2 Table 6.2-1: IS is at most 12 characters, sign
            // included. Parsing "00000000000001" as i32 yields 1 and hid a
            // 14-byte value behind a legal frame count, so the length is
            // checked on the trimmed value BEFORE the parse.
            if trimmed.len() > 12 {
                return Err(CodecError::InvalidMetadata(format!(
                    "NumberOfFrames (0028,0008) is {} characters, above the 12-character IS \
                     maximum (PS3.5 Table 6.2-1)",
                    trimmed.len()
                )));
            }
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

pub(crate) fn dicom_start(data: &[u8]) -> Option<usize> {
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

pub(crate) fn skip_explicit(data: &[u8], pos: &mut usize) -> bool {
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
            // PS3.5 6.2 Table 6.2-1: the short-form VRs have a 2-byte length
            // and no undefined-length encoding, so 0xFFFF is not an Item
            // stream. Reading it as "undefined" returned success at the value
            // start and let the next iteration read value bytes as a new tag.
            if len == 0xFFFF {
                return false;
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
    // PS3.5 7.5: an undefined-length construct is closed by ITS delimiter -
    // an Item by (FFFE,E00D) and a Sequence by (FFFE,E0DD). A bare depth
    // counter let two Sequence delimiters close an Item whose own delimiter
    // was missing, so the kind of every open level is tracked and a mismatched
    // delimiter is refused.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum OpenKind {
        Item,
        Sequence,
    }
    let mut open_kinds: Vec<OpenKind> = Vec::new();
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
                    open_kinds.push(OpenKind::Item);
                    pos += 8;
                }
                (0xE000, _) => {
                    // PS3.5 7.5: a defined-length Item's value is the `len`
                    // bytes after its 8-byte header. A length that overruns
                    // the buffer is a TRUNCATED value, not the end of the
                    // search: saturating past EOF and then reporting the
                    // target absent defaulted the attribute looked for.
                    let item_end = pos
                        .checked_add(8)
                        .and_then(|p| p.checked_add(len))
                        .ok_or_else(|| {
                            CodecError::InvalidMetadata(format!(
                                "Item value length at offset {pos} overflows"
                            ))
                        })?;
                    if item_end > end {
                        return Err(CodecError::InvalidMetadata(format!(
                            "Item value at offset {pos} runs past the end of the dataset"
                        )));
                    }
                    pos = item_end;
                }
                (0xE00D, _) | (0xE0DD, _) => {
                    let expected = if e == 0xE00D {
                        OpenKind::Item
                    } else {
                        OpenKind::Sequence
                    };
                    match open_kinds.pop() {
                        Some(kind) if kind == expected => {
                            depth -= 1;
                        }
                        Some(kind) => {
                            return Err(CodecError::InvalidMetadata(format!(
                                "delimiter ({g:04X},{e:04X}) closes an open {:?} construct; \
                                 the delimiter does not match the construct it opened",
                                kind
                            )));
                        }
                        None => {
                            return Err(CodecError::InvalidMetadata(format!(
                                "delimiter ({g:04X},{e:04X}) has no matching opening construct"
                            )));
                        }
                    }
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
                open_kinds.push(OpenKind::Sequence);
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
            // A skipped implicit value that declares more bytes than remain
            // is a TRUNCATED value, not the end of the search: saturating
            // past EOF and then reporting the target absent defaulted the
            // attribute. `pos` is within the buffer here (the 8-byte header
            // was validated above), so the subtraction cannot underflow.
            if len > end - pos {
                return Err(CodecError::InvalidMetadata(format!(
                    "({g:04X},{e:04X}) value runs past the end of the dataset"
                )));
            }
            pos += len;
            if !len.is_multiple_of(2) {
                pos += 1; // PS3.5 7.1 pad byte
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
            open_kinds.push(OpenKind::Sequence);
        } else {
            pos = pos
                .saturating_add(value.header_len)
                .saturating_add(value.len);
            if !value.len.is_multiple_of(2) {
                pos = pos.saturating_add(1); // PS3.5 7.1 pad byte
            }
        }
    }

    // PS3.5 7.1: a dataset is a whole number of elements. The loop's
    // `pos + 4 <= end` condition leaves 1..=3 bytes unexamined when the
    // buffer ends inside the next tag; reporting that as an absent attribute
    // let the caller default NumberOfFrames=1 for a truncated file.
    if pos != end {
        return Err(CodecError::InvalidMetadata(format!(
            "{} trailing byte(s) at offset {pos} do not form a complete element header",
            end - pos
        )));
    }

    // PS3.5 6.2.2: every undefined-length SQ/Item opened with a start
    // delimiter must be closed by a Sequence Delimitation Item. Reaching the
    // end of the buffer with open delimiters is a TRUNCATED value, not an
    // absent attribute - reporting it absent let the caller default
    // NumberOfFrames=1 / PixelRepresentation=0 for a file that simply does
    // not end.
    if depth != 0 {
        return Err(CodecError::InvalidMetadata(format!(
            "undefined-length sequence or Item is not closed before the end of the dataset (depth {depth})"
        )));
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
///
/// The element's VR is validated against the character-string VRs of PS3.5
/// Table 6.2-1: reading a US element's two bytes as text accepted b"2 " as a
/// NumberOfFrames value, and the attribute must be IS.
pub(crate) fn find_tag_str(data: &[u8], target: (u16, u16)) -> Result<Option<String>, CodecError> {
    let Some((bytes, vr)) = find_tag_bytes_with_vr(data, target)? else {
        return Ok(None);
    };
    // PS3.5 Table 6.2-1 with PS3.3 C.7.6.3.1.x: each text attribute this
    // reader looks up has a FIXED VR - NumberOfFrames is IS (C.7.6.3.1.4) and
    // PhotometricInterpretation is CS (C.7.6.3.1.2). Accepting ANY character
    // string VR let a NumberOfFrames encoded as LO read as "2" and a
    // PhotometricInterpretation encoded as SH read as a colour label. UN is
    // the lenient case: an undefined-length UN hides its VR inside the Item
    // stream and the walker reports the element's declared VR as UN.
    let expected_vr: Option<&'static [u8; 2]> = match target {
        TAG_NUMBER_OF_FRAMES => Some(b"IS"),
        TAG_PHOTOMETRIC_INTERPRETATION => Some(b"CS"),
        _ => None,
    };
    if &vr != b"UN" {
        match expected_vr {
            Some(expected) if &vr != expected => {
                return Err(CodecError::InvalidMetadata(format!(
                    "({:04X},{:04X}) has VR {:?}, expected {} (PS3.5 Table 6.2-1)",
                    target.0,
                    target.1,
                    String::from_utf8_lossy(&vr),
                    String::from_utf8_lossy(expected)
                )));
            }
            _ if !is_text_vr(&vr) => {
                return Err(CodecError::InvalidMetadata(format!(
                    "({:04X},{:04X}) has VR {:?}, expected a character-string VR",
                    target.0,
                    target.1,
                    String::from_utf8_lossy(&vr)
                )));
            }
            _ => {}
        }
    }
    Ok(Some(
        String::from_utf8_lossy(&bytes)
            .trim_end_matches([' ', '\0'])
            .to_string(),
    ))
}

/// PS3.5 Table 6.2-1: the character-string VRs.
fn is_text_vr(vr: &[u8; 2]) -> bool {
    matches!(
        vr,
        b"AE"
            | b"AS"
            | b"CS"
            | b"DA"
            | b"DS"
            | b"DT"
            | b"IS"
            | b"LO"
            | b"LT"
            | b"PN"
            | b"SH"
            | b"ST"
            | b"TM"
            | b"UI"
            | b"UC"
            | b"UR"
            | b"UT"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dicom_head(out: &mut Vec<u8>) {
        out.extend_from_slice(&[0u8; 128]);
        out.extend_from_slice(b"DICM");
    }

    /// (0008,1190) SQ undefined length, followed by `items` raw bytes.
    fn push_undefined_sq(out: &mut Vec<u8>, items: &[u8]) {
        out.extend_from_slice(&0x0008u16.to_le_bytes());
        out.extend_from_slice(&0x1190u16.to_le_bytes());
        out.extend_from_slice(b"SQ");
        out.extend_from_slice(&[0u8, 0u8]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        out.extend_from_slice(items);
    }

    /// (FFFE,E000) Item header with declared length `len` and value `value`.
    fn push_item(out: &mut Vec<u8>, len: u32, value: &[u8]) {
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE000u16.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(value);
    }

    /// F1: a SKIPPED defined-length Item whose value overruns the buffer is a
    /// truncated value, not an absent target. `saturating_add` slipped past
    /// EOF and the attribute looked up after the Item read as absent.
    #[test]
    fn a_skipped_item_value_that_overruns_the_dataset_is_refused() {
        let mut out = Vec::new();
        dicom_head(&mut out);
        let mut items = Vec::new();
        push_item(&mut items, 1000, &[0xAA; 4]);
        push_undefined_sq(&mut out, &items);

        let err = find_tag_us_checked(&out, TAG_ROWS)
            .expect_err("a skipped Item that overruns the dataset is refused");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("runs past the end"),
            "the refusal names the truncation: {err}"
        );
    }

    /// F1: a SKIPPED implicit-VR value that overruns the buffer is a truncated
    /// value. Inside an undefined-length UN the elements are read with an
    /// implicit 4-byte length; `saturating_add` slipped past EOF and the
    /// attribute looked up after it read as absent.
    #[test]
    fn a_skipped_implicit_value_that_overruns_the_dataset_is_refused() {
        let mut out = Vec::new();
        dicom_head(&mut out);
        // (0028,0004) UN undefined length -> the value is a Sequence of Items.
        out.extend_from_slice(&TAG_PHOTOMETRIC_INTERPRETATION.0.to_le_bytes());
        out.extend_from_slice(&TAG_PHOTOMETRIC_INTERPRETATION.1.to_le_bytes());
        out.extend_from_slice(b"UN");
        out.extend_from_slice(&[0u8, 0u8]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // An undefined-length Item, then an implicit element (0028,0010)
        // declaring 1000 bytes while only 2 remain.
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE000u16.to_le_bytes());
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        out.extend_from_slice(&TAG_ROWS.0.to_le_bytes());
        out.extend_from_slice(&TAG_ROWS.1.to_le_bytes());
        out.extend_from_slice(&1000u32.to_le_bytes());
        out.extend_from_slice(&[0x01, 0x00]);

        let err = find_tag_us_checked(&out, TAG_COLUMNS)
            .expect_err("a skipped implicit value that overruns the dataset is refused");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("runs past the end"),
            "the refusal names the truncation: {err}"
        );
    }

    /// F1: an undefined-length SQ/Item truncated before its Sequence
    /// Delimitation Item is a truncated value, not an absent attribute. The
    /// walker returned Ok(None) with open delimiters and the caller defaulted
    /// NumberOfFrames=1.
    #[test]
    fn an_unclosed_undefined_length_sequence_is_refused_not_absent() {
        let mut out = Vec::new();
        dicom_head(&mut out);
        // SQ undefined length, then an undefined-length Item, then EOF: no
        // Sequence Delimitation Item closes either level.
        out.extend_from_slice(&0x0008u16.to_le_bytes());
        out.extend_from_slice(&0x1190u16.to_le_bytes());
        out.extend_from_slice(b"SQ");
        out.extend_from_slice(&[0u8, 0u8]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE000u16.to_le_bytes());
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());

        let err = find_tag_us_checked(&out, TAG_ROWS)
            .expect_err("an unclosed undefined-length sequence is refused");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("not closed"),
            "the refusal names the missing delimiter: {err}"
        );
    }

    /// P4: a text attribute read through the WRONG VR is refused, not parsed.
    /// NumberOfFrames is IS (PS3.3 C.7.6.3.1.4) and PhotometricInterpretation
    /// is CS (C.7.6.3.1.2); a US NumberOfFrames and an LO one were both read
    /// as text before the per-tag VR check existed.
    #[test]
    fn a_text_attribute_with_the_wrong_vr_is_refused() {
        // NumberOfFrames declared US (not IS): refused.
        let mut out = Vec::new();
        dicom_head(&mut out);
        out.extend_from_slice(&TAG_NUMBER_OF_FRAMES.0.to_le_bytes());
        out.extend_from_slice(&TAG_NUMBER_OF_FRAMES.1.to_le_bytes());
        out.extend_from_slice(b"US");
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(b"2 ");
        let err = find_tag_str(&out, TAG_NUMBER_OF_FRAMES)
            .expect_err("a US NumberOfFrames is not an IS value");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("expected IS"),
            "the refusal names the required VR: {err}"
        );

        // NumberOfFrames declared LO: a TEXT VR, but not the IS the attribute
        // requires. `is_text_vr` alone let this through as a frame count.
        let mut lo = Vec::new();
        dicom_head(&mut lo);
        lo.extend_from_slice(&TAG_NUMBER_OF_FRAMES.0.to_le_bytes());
        lo.extend_from_slice(&TAG_NUMBER_OF_FRAMES.1.to_le_bytes());
        lo.extend_from_slice(b"LO");
        lo.extend_from_slice(&2u16.to_le_bytes());
        lo.extend_from_slice(b"2 ");
        let err = find_tag_str(&lo, TAG_NUMBER_OF_FRAMES)
            .expect_err("an LO NumberOfFrames is not an IS value");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("expected IS"),
            "the refusal names the required VR: {err}"
        );

        // PhotometricInterpretation declared SH (not CS): refused.
        let mut sh = Vec::new();
        dicom_head(&mut sh);
        sh.extend_from_slice(&TAG_PHOTOMETRIC_INTERPRETATION.0.to_le_bytes());
        sh.extend_from_slice(&TAG_PHOTOMETRIC_INTERPRETATION.1.to_le_bytes());
        sh.extend_from_slice(b"SH");
        sh.extend_from_slice(&2u16.to_le_bytes());
        sh.extend_from_slice(b"RGB");
        let err = find_tag_str(&sh, TAG_PHOTOMETRIC_INTERPRETATION)
            .expect_err("an SH PhotometricInterpretation is not a CS value");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("expected CS"),
            "the refusal names the required VR: {err}"
        );

        // Control: the same bytes under IS still read as text, so the gate is
        // the VR and not "any NumberOfFrames".
        let mut ok = Vec::new();
        dicom_head(&mut ok);
        ok.extend_from_slice(&TAG_NUMBER_OF_FRAMES.0.to_le_bytes());
        ok.extend_from_slice(&TAG_NUMBER_OF_FRAMES.1.to_le_bytes());
        ok.extend_from_slice(b"IS");
        ok.extend_from_slice(&2u16.to_le_bytes());
        ok.extend_from_slice(b"2 ");
        assert_eq!(
            find_tag_str(&ok, TAG_NUMBER_OF_FRAMES)
                .expect("an IS value reads")
                .as_deref(),
            Some("2"),
            "the same bytes under IS still parse"
        );
    }

    /// P4: an IS value longer than the 12-character maximum (PS3.5 Table
    /// 6.2-1) is refused, not parsed: "00000000000001" is 14 digits and would
    /// parse as 1, hiding the oversized value behind a legal frame count.
    #[test]
    fn an_is_value_longer_than_12_characters_is_refused() {
        let mut out = Vec::new();
        dicom_head(&mut out);
        // Minimal Image Pixel Module: Rows, Columns, SPP, BitsAllocated and
        // BitsStored as US, then the oversized NumberOfFrames as IS.
        for (tag, value) in [
            (TAG_ROWS, 2u16),
            (TAG_COLUMNS, 2),
            (TAG_SAMPLES_PER_PIXEL, 1),
            (TAG_BITS_ALLOCATED, 8),
            (TAG_BITS_STORED, 8),
        ] {
            out.extend_from_slice(&tag.0.to_le_bytes());
            out.extend_from_slice(&tag.1.to_le_bytes());
            out.extend_from_slice(b"US");
            out.extend_from_slice(&2u16.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&TAG_NUMBER_OF_FRAMES.0.to_le_bytes());
        out.extend_from_slice(&TAG_NUMBER_OF_FRAMES.1.to_le_bytes());
        out.extend_from_slice(b"IS");
        let value = b"00000000000001"; // 14 digits, above the 12-character cap
        out.extend_from_slice(&(value.len() as u16).to_le_bytes());
        out.extend_from_slice(value);

        let err = parse_meta_with_policy(&out, BitWidthPolicy::Eight)
            .expect_err("a 14-digit IS value is refused");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("12-character"),
            "the refusal names the IS length cap: {err}"
        );
    }

    /// P4: a Sequence Delimitation closing an open Item is a mismatched
    /// delimiter. An undefined-length Item must be closed by (FFFE,E00D); two
    /// (FFFE,E0DD) used to return the depth to zero and let the walker accept
    /// the malformed sequence as closed.
    #[test]
    fn a_sequence_delimiter_closing_an_open_item_is_refused() {
        let mut out = Vec::new();
        dicom_head(&mut out);
        let mut items = Vec::new();
        // An undefined-length Item, then a SEQUENCE delimiter where the Item's
        // own Item Delimitation is missing.
        items.extend_from_slice(&0xFFFEu16.to_le_bytes());
        items.extend_from_slice(&0xE000u16.to_le_bytes());
        items.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        items.extend_from_slice(&0xFFFEu16.to_le_bytes());
        items.extend_from_slice(&0xE0DDu16.to_le_bytes());
        items.extend_from_slice(&0u32.to_le_bytes());
        push_undefined_sq(&mut out, &items);

        let err = find_tag_us_checked(&out, TAG_ROWS)
            .expect_err("a Sequence delimiter closing an Item is refused");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("does not match"),
            "the refusal names the mismatch: {err}"
        );
    }

    /// P4: bytes left after the last whole element are a truncated tag, not an
    /// absent attribute. The loop stops at `pos + 4 > end`, and returning
    /// Ok(None) let the caller default the attribute it was looking for.
    #[test]
    fn a_partial_tag_at_the_end_of_the_dataset_is_refused() {
        let mut out = Vec::new();
        dicom_head(&mut out);
        // One valid US element (Rows), then two orphan bytes of the next tag.
        out.extend_from_slice(&TAG_ROWS.0.to_le_bytes());
        out.extend_from_slice(&TAG_ROWS.1.to_le_bytes());
        out.extend_from_slice(b"US");
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&[0x28, 0x00]);

        let err = find_tag_us_checked(&out, TAG_COLUMNS)
            .expect_err("a partial tag at EOF is refused, not absent");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("trailing byte"),
            "the refusal names the trailing bytes: {err}"
        );
    }

    /// P4: a short-form VR in the File Meta group has no undefined-length
    /// encoding, so 0xFFFF is an invalid length, not "walk the Item stream".
    /// Reading it as undefined returned success at the value start and let the
    /// next iteration read value bytes as a new tag.
    #[test]
    fn a_short_form_file_meta_length_of_0xffff_is_rejected() {
        let mut out = Vec::new();
        dicom_head(&mut out);
        // (0002,0000) UL (short-form VR) declaring the invalid 0xFFFF length.
        out.extend_from_slice(&0x0002u16.to_le_bytes());
        out.extend_from_slice(&0x0000u16.to_le_bytes());
        out.extend_from_slice(b"UL");
        out.extend_from_slice(&0xFFFFu16.to_le_bytes());
        out.extend_from_slice(&[0xAA, 0xAA, 0xAA, 0xAA]);

        let err = find_tag_us_checked(&out, TAG_ROWS)
            .expect_err("a 0xFFFF short-form File Meta length is rejected");
        assert!(matches!(err, CodecError::InvalidMetadata(_)), "got {err:?}");
        assert!(
            err.to_string().contains("malformed meta-header"),
            "the refusal names the malformed meta header: {err}"
        );
    }
}
