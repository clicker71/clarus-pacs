// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! Pixel bytes and their geometry.
//!
//! The fetch contract asks the origin for explicit VR little endian, so
//! the pixel data arrives already in the form this module reads: a byte
//! range to borrow and a set of geometry attributes. Nothing here decodes
//! anything, and nothing here allocates - the buffer is borrowed from the
//! fetched instance and travels as a slice.
//!
//! Attributes are read straight from the instance header by tag rather
//! than through the parser's typed metadata, because the parser's
//! `InstanceMeta` carries Rows and Columns but not bits, samples or
//! photometric interpretation, and widening that struct for one consumer
//! would make it a different thing.

use std::fmt;

/// The failure shapes the pixel-geometry reader names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// One instance's header is missing something the caller needs.
    Instance(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Instance(message) => f.write_str(message),
        }
    }
}

// Geometry tags, PS3.3 C.7.6.3.
const TAG_SAMPLES_PER_PIXEL: (u16, u16) = (0x0028, 0x0002);
const TAG_PHOTOMETRIC_INTERPRETATION: (u16, u16) = (0x0028, 0x0004);
const TAG_ROWS: (u16, u16) = (0x0028, 0x0010);
const TAG_COLUMNS: (u16, u16) = (0x0028, 0x0011);
const TAG_BITS_ALLOCATED: (u16, u16) = (0x0028, 0x0100);
const TAG_BITS_STORED: (u16, u16) = (0x0028, 0x0101);
const TAG_PIXEL_REPRESENTATION: (u16, u16) = (0x0028, 0x0103);
const TAG_NUMBER_OF_FRAMES: (u16, u16) = (0x0028, 0x0008);
const TAG_SOP_CLASS_UID: (u16, u16) = (0x0008, 0x0016);
const TAG_MODALITY: (u16, u16) = (0x0008, 0x0060);
/// (0020,0052) Frame of Reference UID: the coordinate system the image
/// lives in. A segmentation has to share its source's (PS3.3 A.51.1), so
/// the frames path reads it here rather than making the encoder guess.
const TAG_FRAME_OF_REFERENCE_UID: (u16, u16) = (0x0020, 0x0052);
/// (0028,0030) Pixel Spacing. A DS pair with no binary form, so it is read
/// as text and parsed.
const TAG_PIXEL_SPACING: (u16, u16) = (0x0028, 0x0030);
/// (0020,0032) Image Position Patient: where the image sits in the frame
/// of reference, again a DS triple read as text.
const TAG_IMAGE_POSITION_PATIENT: (u16, u16) = (0x0020, 0x0032);
/// The Image Orientation Patient tag (0020,0037).
const TAG_IMAGE_ORIENTATION_PATIENT: (u16, u16) = (0x0020, 0x0037);
/// (0018,0088) Spacing Between Slices.
const TAG_SPACING_BETWEEN_SLICES: (u16, u16) = (0x0018, 0x0088);
/// (0002,0010) Transfer Syntax UID, from the file meta group.
const TAG_TRANSFER_SYNTAX_UID: (u16, u16) = (0x0002, 0x0010);
/// (0028,1053) Rescale Slope: the `m` of `m*SV + b` (PS3.3 C.11.1.1.1).
///
/// The tag numbers run opposite to the roles: the INTERCEPT is (0028,1052)
/// and the SLOPE is (0028,1053), so a reader that trusted counting order
/// would apply the pair backwards.
const TAG_RESCALE_SLOPE: (u16, u16) = (0x0028, 0x1053);
/// (0028,1052) Rescale Intercept: the `b` of `m*SV + b` (PS3.3 C.11.1.1.1).
const TAG_RESCALE_INTERCEPT: (u16, u16) = (0x0028, 0x1052);
/// (0028,1054) Rescale Type: the units the transformed output is in, `HU`
/// for CT. Part of the same table as the pair above.
const TAG_RESCALE_TYPE: (u16, u16) = (0x0028, 0x1054);
/// (0028,3000) Modality LUT Sequence: the OTHER Modality LUT form, a table
/// rather than a line. C.11.1 makes the two mutually exclusive.
const TAG_MODALITY_LUT_SEQUENCE: (u16, u16) = (0x0028, 0x3000);

/// The deepest undefined-length nesting the top-level scanner will follow.
///
/// The skip walk is recursive: one undefined-length item inside another
/// adds one stack frame per level, and a crafted dataset could nest them
/// far enough to exhaust the sidecar's stack. No conformant instance nests
/// anywhere near this deep - PS3.5 7.5 lets sequences hold items that hold
/// sequences, but real objects stay in single digits - so the bound only
/// cuts off a hostile or corrupt file, and the caller reports that as a
/// parse error, never as an absent attribute.
const MAX_SEQUENCE_NESTING: usize = 64;

/// How a frame's samples are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleWidth {
    /// 8 bits per sample, unsigned.
    U8,
    /// 16 bits per sample.
    U16,
}

impl SampleWidth {
    #[must_use]
    pub fn bytes(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::U16 => 2,
        }
    }
}

/// A frame's pixels, borrowed from the fetched instance.
///
/// The borrow is the point: the pixel stage hands the same bytes to resize
/// without a copy, which is what makes its zero-allocation gate honest
/// rather than aspirational.
#[derive(Debug, Clone, Copy)]
pub struct Pixels<'a> {
    bytes: &'a [u8],
    pub rows: u32,
    pub cols: u32,
    pub samples: u32,
    pub width: SampleWidth,
    pub bits_stored: u8,
    /// True for MONOCHROME1, where higher stored values are darker.
    pub inverted: bool,
    /// True when the samples are signed.
    pub signed: bool,
}

impl<'a> Pixels<'a> {
    #[must_use]
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// The sample at a flat index, widened to `i32`.
    ///
    /// Returning a signed value in one signed type is what keeps the later
    /// stages from branching on the width: the window and the float
    /// conversion both work on `i32`, and the sign extension happens once,
    /// here, where the width is known.
    ///
    /// The extension is from BITS STORED, not from the allocated word. PS3.5
    /// Table 7.1-1 makes Bits Stored the number of bits that are significant
    /// ("the number of bits stored for each pixel sample") and Bits Allocated
    /// the field width; the two differ for a 12-bit acquisition carried in a
    /// 16-bit word, and the unused high bits are not part of the value. A
    /// 12-bit signed sample of -1 is stored as 0x0FFF, and extending from
    /// bit 15 reads it as +4095: the whole range collapses to positive, which
    /// on a CT is the difference between air and dense bone. Unused high bits
    /// are also not guaranteed zero (PS3.5 8.1.1 says they are "not
    /// considered significant"), so they are masked off before extending.
    #[must_use]
    pub fn sample(&self, index: usize) -> Option<i32> {
        match self.width {
            SampleWidth::U8 => {
                let byte = *self.bytes.get(index)?;
                Some(self.extend(i32::from(byte)))
            }
            SampleWidth::U16 => {
                let low = *self.bytes.get(index * 2)?;
                let high = *self.bytes.get(index * 2 + 1)?;
                let raw = u16::from_le_bytes([low, high]);
                Some(self.extend(i32::from(raw)))
            }
        }
    }

    /// Mask a raw sample to its stored width, then sign-extend it if signed.
    ///
    /// `stored` is clamped to the word width so a malformed Bits Stored
    /// larger than Bits Allocated cannot shift out of range; the geometry
    /// reader already refuses the impossible pair, and this is the belt to
    /// that braces.
    fn extend(&self, raw: i32) -> i32 {
        let width = self.width.bytes() * 8;
        let stored = usize::from(self.bits_stored).clamp(1, width);
        if stored == width {
            return if self.signed && width == 16 {
                i32::from(raw as u16 as i16)
            } else if self.signed {
                i32::from(raw as u8 as i8)
            } else {
                raw
            };
        }
        let mask = (1i32 << stored) - 1;
        let value = raw & mask;
        if self.signed && (value >> (stored - 1)) & 1 == 1 {
            value - (1i32 << stored)
        } else {
            value
        }
    }

    /// A grayscale frame's sample at `(row, column)`.
    #[must_use]
    pub fn gray(&self, row: u32, col: u32) -> Option<i32> {
        if row >= self.rows || col >= self.cols {
            return None;
        }
        self.sample((row * self.cols + col) as usize)
    }

    /// The number of samples the geometry implies.
    #[must_use]
    pub fn expected_samples(&self) -> usize {
        (self.rows as usize) * (self.cols as usize) * (self.samples as usize)
    }

    /// Whether the buffer holds at least the samples the geometry needs.
    ///
    /// A short buffer is a malformed instance, and catching it here means
    /// the resize stage never has to wonder whether a read is in range.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.len() >= self.expected_samples() * self.width.bytes()
    }
}

/// The shape of a decoded instance, before any pixels are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub rows: u32,
    pub cols: u32,
    pub samples: u32,
    pub bits_allocated: u16,
    pub bits_stored: u8,
    pub frames: u32,
    pub inverted: bool,
    pub signed: bool,
}

/// Read the geometry attributes out of an instance header.
///
/// Only the tags present are used; the ones with a single legal value are
/// defaulted rather than required, because a device that omits
/// SamplesPerPixel means one sample per pixel.
///
/// Every attribute is read from the TOP LEVEL. Geometry tags are top-level
/// by definition (PS3.3 C.7.6.3), and reading them through `number`/`text`
/// would walk into an undefined-length sequence, where a nested item's copy
/// of the same tag wins over the image's own declaration. A nested item
/// declaring 12 bits while the image declares 16 would mask every 16-bit
/// sample down to 12 (PS3.5 8.1.1), so an unsigned sample of 5000 would
/// decode as 904.
pub fn geometry(data: &[u8]) -> Result<Geometry, Error> {
    let rows = top_level_number(data, TAG_ROWS)?
        .ok_or_else(|| Error::Instance("no Rows (0028,0010)".to_string()))?;
    let cols = top_level_number(data, TAG_COLUMNS)?
        .ok_or_else(|| Error::Instance("no Columns (0028,0011)".to_string()))?;
    if rows == 0 || cols == 0 {
        return Err(Error::Instance("Rows or Columns is zero".to_string()));
    }
    let bits_allocated = top_level_number(data, TAG_BITS_ALLOCATED)?
        .ok_or_else(|| Error::Instance("no BitsAllocated (0028,0100)".to_string()))?;
    let bits_allocated = u16::try_from(bits_allocated).map_err(|_| {
        Error::Instance(format!(
            "BitsAllocated {bits_allocated} does not fit 16 bits"
        ))
    })?;
    let bits_stored = match top_level_number(data, TAG_BITS_STORED)? {
        Some(value) => u8::try_from(value)
            .map_err(|_| Error::Instance(format!("BitsStored {value} does not fit 8 bits")))?,
        // Absent is not the same as wrong. A device that omits (0028,0101)
        // means the usual value for the allocation size; one that states a
        // value this reader cannot parse has stated something it is unsafe to
        // guess at, because the guess silently changes how every pixel of the
        // instance is interpreted.
        None if find_top_level_tag(data, TAG_BITS_STORED)?.is_some() => {
            return Err(Error::Instance(
                "malformed BitsStored (0028,0101)".to_string(),
            ));
        }
        None => bits_allocated.min(16) as u8,
    };
    // PS3.5 8.1.1: Bits Stored is the number of significant bits and cannot
    // exceed Bits Allocated, and zero is not a width. A declared BitsStored
    // of 0 that is silently read as one bit turns a 16-bit word holding 1024
    // into 0 - a wrong value under a right name. Absent keeps its fallback;
    // present-but-out-of-range is a malformed declaration.
    if bits_stored == 0 || u16::from(bits_stored) > bits_allocated {
        return Err(Error::Instance(format!(
            "BitsStored {bits_stored} is outside 1..={bits_allocated} (PS3.5 8.1.1)"
        )));
    }

    let samples = top_level_number(data, TAG_SAMPLES_PER_PIXEL)?.unwrap_or(1);
    let samples = u32::try_from(samples)
        .map_err(|_| Error::Instance(format!("SamplesPerPixel {samples} is out of range")))?;
    let frames = top_level_number(data, TAG_NUMBER_OF_FRAMES)?.unwrap_or(1);
    let frames = u32::try_from(frames)
        .map_err(|_| Error::Instance(format!("NumberOfFrames {frames} is out of range")))?;

    let photometric = top_level_text(data, TAG_PHOTOMETRIC_INTERPRETATION)?.unwrap_or_default();
    // MONOCHROME1 inverts the display convention: the higher a stored
    // value, the darker the pixel. A model trained on MONOCHROME2 data
    // sees the negative of the image unless this is corrected.
    let inverted = photometric.trim().eq_ignore_ascii_case("MONOCHROME1");
    // (0028,0103) tells the reader whether the stored values are two's
    // complement. Deferring to unsigned when the attribute is PRESENT but
    // unparseable turns a signed instance into an unsigned one, and every
    // negative value then reads as a large positive one - a defect that
    // produces numbers rather than an error, so nothing downstream notices.
    let signed = match top_level_number(data, TAG_PIXEL_REPRESENTATION)? {
        Some(value) => value == 1,
        None if find_top_level_tag(data, TAG_PIXEL_REPRESENTATION)?.is_some() => {
            return Err(Error::Instance(
                "malformed PixelRepresentation (0028,0103)".to_string(),
            ));
        }
        // Absent: PS3.3 C.7.6.3 gives the attribute a default of 0.
        None => false,
    };

    Ok(Geometry {
        rows: u32::try_from(rows)
            .map_err(|_| Error::Instance(format!("Rows {rows} is out of range")))?,
        cols: u32::try_from(cols)
            .map_err(|_| Error::Instance(format!("Columns {cols} is out of range")))?,
        samples,
        bits_allocated,
        bits_stored,
        frames,
        inverted,
        signed,
    })
}

/// The instance's SOP Class UID (0008,0016), read from the TOP LEVEL.
///
/// The result object's (0008,1150) Referenced SOP Class UID needs it:
/// Type 1 in the reference item (PS3.3 C.7.6.1), carried by the frozen
/// Python reference, and what a viewer like Weasis binds the annotation
/// to an image by.
///
/// `Ok(None)` is the tag's genuine absence at the top level; `Err` is a
/// walk that could not stay aligned, which the caller must refuse rather
/// than read as absent.
pub fn sop_class_uid(data: &[u8]) -> Result<Option<String>, Error> {
    top_level_uid(data, TAG_SOP_CLASS_UID)
}

/// (0028,0004) Photometric Interpretation, read from the TOP LEVEL.
///
/// A derived image copies this from its source: a processor that returns
/// pixels of the same shape produces an image of the same kind, and
/// writing a different value would tell a viewer to interpret the output
/// under a convention it was not produced in.
///
/// `Ok(None)` means the attribute is absent, which is legal for a single
/// MONOCHROME2 image; the caller decides what to do about it rather than
/// this function guessing on its behalf.
pub fn photometric_interpretation(data: &[u8]) -> Result<Option<String>, Error> {
    top_level_text(data, TAG_PHOTOMETRIC_INTERPRETATION)
}

/// (0008,0060) Modality, read from the TOP LEVEL.
///
/// A derived image carries the modality of the image it replaces: the
/// processor changed the pixels, not the kind of examination they came
/// from, and a derived CT image that declared itself `OT` would drop out
/// of every modality-filtered series list.
pub fn modality(data: &[u8]) -> Result<Option<String>, Error> {
    top_level_text(data, TAG_MODALITY)
}

/// The instance's Frame of Reference UID (0020,0052), read from the TOP
/// LEVEL, when it declares one.
///
/// Optional by design: a single-frame DX image commonly carries none, and
/// a segmentation of it then carries none either - writing an invented
/// value would claim the masks share a coordinate system with nothing.
pub fn frame_of_reference_uid(data: &[u8]) -> Result<Option<String>, Error> {
    top_level_uid(data, TAG_FRAME_OF_REFERENCE_UID)
}

/// A DS-valued attribute read from the TOP LEVEL as `N` finite numbers.
///
/// DS is one VR that carries several numbers in one value (PS3.5 6.2), so
/// the same parse serves Pixel Spacing (2), Image Position (3) and Image
/// Orientation (6). `Ok(None)` is the tag's genuine absence; a present value
/// with too few components, a component that does not parse, or a non-finite
/// component is refused by name - the old reader dropped every one of those
/// to `None`, so a truncated spacing silently travelled as "no spacing" and
/// the encoder substituted its own.
fn ds_components<const N: usize>(
    data: &[u8],
    tag: (u16, u16),
    name: &'static str,
) -> Result<Option<[f64; N]>, Error> {
    let malformed = || Error::Instance(format!("malformed {name} ({:04X},{:04X})", tag.0, tag.1));
    let Some(value) = top_level_text(data, tag)? else {
        // `top_level_text` reports BOTH a genuinely absent tag and a
        // present-but-empty value as None. The two are not the same: a
        // zero-length Image Position (0020,0032) is a malformed value the
        // SEG writer must refuse rather than drop the frame position, while
        // an absent tag is the legal "not declared" case. This mirrors the
        // BitsStored/PixelRepresentation pattern in `geometry`.
        if find_top_level_tag(data, tag)?.is_some() {
            return Err(malformed());
        }
        return Ok(None);
    };
    let mut parts = value.split('\\');
    let mut out = [0.0; N];
    for component in &mut out {
        let part = parts.next().ok_or_else(malformed)?;
        let number = part.trim().parse::<f64>().map_err(|_| malformed())?;
        if !number.is_finite() {
            return Err(malformed());
        }
        *component = number;
    }
    // C.7.6.2 Pixel Spacing is a pair and Image Position a triple: a value
    // with a component left after the destination array is full is a
    // DIFFERENT value, not a shorter spelling of the same one. `0.7\\0.7\\9`
    // must not read as the pair [0.7, 0.7].
    if parts.next().is_some() {
        return Err(malformed());
    }
    Ok(Some(out))
}

/// The instance's Pixel Spacing (0028,0030), read from the TOP LEVEL, when
/// it declares two finite numbers: `[row, column]`, the order the standard
/// defines.
///
/// A segmentation copies this so a reader can MEASURE a mask instead of
/// only counting its pixels. A value that is present but malformed is
/// refused by name rather than dropped to `None`: a spacing of `NaN` would
/// otherwise travel into `Pixel Measures` as text no reader can use.
pub fn pixel_spacing(data: &[u8]) -> Result<Option<[f64; 2]>, Error> {
    ds_components(data, TAG_PIXEL_SPACING, "PixelSpacing")
}

/// The instance's Image Position Patient (0020,0032), read from the TOP
/// LEVEL, when it declares three finite numbers.
///
/// This is what places a frame in the frame of reference, so a mask frame
/// copies its source's position rather than being left unplaced. A present
/// but malformed value is refused by name rather than dropped to `None`.
pub fn image_position_patient(data: &[u8]) -> Result<Option<[f64; 3]>, Error> {
    ds_components(data, TAG_IMAGE_POSITION_PATIENT, "ImagePositionPatient")
}

/// The instance's Image Orientation Patient (0020,0037), read from the TOP
/// LEVEL, when it declares six finite direction cosines: row direction then
/// column direction.
///
/// A segmentation copies this into the shared functional group's Plane
/// Orientation (Patient) so a reader can ROTATE the mask onto the source's
/// image plane; without it the mask has a position but no rotation, and a
/// reader cannot align the bit plane with the pixels it covers. A present
/// but malformed value is refused by name rather than dropped to `None`.
pub fn image_orientation_patient(data: &[u8]) -> Result<Option<[f64; 6]>, Error> {
    ds_components(
        data,
        TAG_IMAGE_ORIENTATION_PATIENT,
        "ImageOrientationPatient",
    )
}

/// The instance's Spacing Between Slices (0018,0088), read from the TOP
/// LEVEL, when it declares one finite number.
pub fn spacing_between_slices(data: &[u8]) -> Result<Option<f64>, Error> {
    let Some(value) = top_level_text(data, TAG_SPACING_BETWEEN_SLICES)? else {
        return Ok(None);
    };
    let parsed = value
        .trim()
        .parse::<f64>()
        .map_err(|_| Error::Instance("malformed SpacingBetweenSlices (0018,0088)".to_string()))?;
    if !parsed.is_finite() {
        return Err(Error::Instance(
            "malformed SpacingBetweenSlices (0018,0088)".to_string(),
        ));
    }
    Ok(Some(parsed))
}

/// (0002,0010) Transfer Syntax UID, borrowed from the instance.
///
/// This is what names how the rest of the dataset is encoded, and it is
/// the only way to tell an uncompressed instance from a compressed one
/// when the transport did not say. The value is returned as a borrowed
/// slice rather than a `String`: the caller is reading it to compare it
/// against a known UID, so owning a copy would be an allocation on a path
/// that only needs to look at bytes it already holds.
///
/// `None` means the attribute is absent or unreadable, which is itself a
/// fact the caller acts on - an instance whose encoding cannot be
/// established must not be read as if it were uncompressed.
#[must_use]
pub fn transfer_syntax_uid(data: &[u8]) -> Option<&[u8]> {
    let offset = find_top_level_tag(data, TAG_TRANSFER_SYNTAX_UID)
        .ok()
        .flatten()?;
    let (_, value_offset, length) = element_header(data, offset)?;
    // UI is a short VR and carries no sentinel, so an undefined length here
    // would mean the header was not a UI header; refusing is the honest
    // answer, because a transfer syntax borrowed from a guess is worse than
    // an absent one the caller has to handle.
    let Length::Defined(length) = length else {
        return None;
    };
    let bytes = data.get(value_offset..value_offset.checked_add(length)?)?;
    // UI pads with NUL (PS3.5 6.2): trim the padding and any stray space,
    // which is what some writers emit instead.
    let end = bytes
        .iter()
        .position(|byte| *byte == 0 || *byte == b' ')
        .unwrap_or(bytes.len());
    let trimmed = &bytes[..end];
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// The linear Modality LUT an instance declares, PS3.3 C.11.1.
///
/// `Output units = m*SV + b`, where `m` is Rescale Slope (0028,1053) and
/// `b` is Rescale Intercept (0028,1052). The tag numbers run opposite to
/// the roles, which is why this reads them by name.
#[derive(Debug, Clone, PartialEq)]
pub struct Rescale {
    /// (0028,1053) Rescale Slope: the `m` of `m*SV + b`.
    pub slope: f64,
    /// (0028,1052) Rescale Intercept: the `b` of `m*SV + b`.
    pub intercept: f64,
    /// (0028,1054) Rescale Type: the output units, `HU` for CT.
    pub units: Option<String>,
}

/// The instance's linear Modality LUT, PS3.3 C.11.1.
///
/// `Ok(None)` is ONLY the genuine absence: neither Rescale Slope nor Rescale
/// Intercept is present, which C.11 C.11-1 makes the identity transform. A
/// pair that is present but malformed, non-finite, or only half-declared is
/// an `Err`: the old reader dropped every one of those to `None`, so the
/// manifest omitted the rescale and a consumer read stored samples as
/// modality units - the one failure that produces numbers instead of a
/// refusal.
///
/// Table C.11-1b makes each half 1C "Required if" the other is present, so
/// an intercept without a slope is a truncated source, and applying either
/// half alone would hand a model the wrong units.
pub fn rescale(data: &[u8]) -> Result<Option<Rescale>, Error> {
    let slope_present = find_top_level_tag(data, TAG_RESCALE_SLOPE)?.is_some();
    let intercept_present = find_top_level_tag(data, TAG_RESCALE_INTERCEPT)?.is_some();
    if !slope_present && !intercept_present {
        return Ok(None);
    }
    let slope = rescale_component(data, TAG_RESCALE_SLOPE, "Rescale Slope (0028,1053)")?;
    let intercept =
        rescale_component(data, TAG_RESCALE_INTERCEPT, "Rescale Intercept (0028,1052)")?;
    Ok(Some(Rescale {
        slope,
        intercept,
        units: top_level_text(data, TAG_RESCALE_TYPE)?,
    }))
}

/// Whether the instance declares the Modality LUT SEQUENCE form.
///
/// A sequence and the slope/intercept pair are mutually exclusive
/// (C.11.1), and the sequence is a table rather than a line, so a consumer
/// that only implements `m*SV + b` must report it rather than approximate
/// it. Presence is all this asks: decoding the entries would be work
/// nothing here reads.
///
/// TOP LEVEL only. An instance that was updated carries the attributes it
/// REPLACED inside (0400,0561) Original Attributes Sequence (PS3.3 A.4), so
/// a history item may hold a Modality LUT Sequence the instance no longer
/// has. Reporting that as current makes every consumer refuse an image
/// whose live values are perfectly readable.
pub fn has_modality_lut_sequence(data: &[u8]) -> Result<bool, Error> {
    Ok(find_top_level_tag(data, TAG_MODALITY_LUT_SEQUENCE)?.is_some())
}

/// A text value read from the TOP LEVEL of the dataset.
fn top_level_text(data: &[u8], tag: (u16, u16)) -> Result<Option<String>, Error> {
    let Some(offset) = find_top_level_tag(data, tag)? else {
        return Ok(None);
    };
    let Some((_, value_offset, length)) = element_header(data, offset) else {
        return Ok(None);
    };
    let Length::Defined(length) = length else {
        return Ok(None);
    };
    let Some(end) = value_offset.checked_add(length) else {
        return Ok(None);
    };
    let Some(bytes) = data.get(value_offset..end) else {
        return Ok(None);
    };
    // Every textual VR pads with SPACE; trimming it back off is what makes
    // the value comparable, and an all-pad value is an absent one.
    let trimmed = String::from_utf8_lossy(bytes);
    let trimmed = trimmed.trim_matches([' ', '\0']);
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

/// A UID value read from the TOP LEVEL of the dataset, with its UI pad
/// stripped.
///
/// UI is the one string VR padded with NUL (PS3.5 6.2), and the text reader
/// above trims only the SPACE pad the character VRs carry. Reading a UID
/// through it would therefore return an odd-length UID with its NUL pad
/// attached - `"1.2.840.10008.5.1.4.1.1.7\0"` - which compares unequal to
/// the same UID written out. A writer that pads a UID with SPACE is
/// non-conformant but occurs, so the cut is at the first NUL or SPACE.
fn top_level_uid(data: &[u8], tag: (u16, u16)) -> Result<Option<String>, Error> {
    let Some(offset) = find_top_level_tag(data, tag)? else {
        return Ok(None);
    };
    let Some((_, value_offset, length)) = element_header(data, offset) else {
        return Ok(None);
    };
    let Length::Defined(length) = length else {
        return Ok(None);
    };
    let Some(end) = value_offset.checked_add(length) else {
        return Ok(None);
    };
    let Some(bytes) = data.get(value_offset..end) else {
        return Ok(None);
    };
    let end = bytes
        .iter()
        .position(|byte| *byte == 0 || *byte == b' ')
        .unwrap_or(bytes.len());
    let trimmed = &bytes[..end];
    // A zero-length value is an absent one here rather than an empty UID: a
    // UID of no characters identifies nothing, and the caller acts on the
    // same absence either way - which is what `transfer_syntax_uid` does
    // with the identical rule.
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(String::from_utf8_lossy(trimmed).to_string()))
    }
}

/// One half of the Modality LUT pair, read as a finite number.
///
/// The tag is REQUIRED to be present and parseable here: the caller only
/// reaches this when at least one half of the pair is present, and under
/// Table C.11-1b the other half is then required too. A value that does not
/// parse, or is not finite, is a truncated source the caller must refuse
/// rather than read as zero or as the identity.
fn rescale_component(data: &[u8], tag: (u16, u16), name: &'static str) -> Result<f64, Error> {
    let value = top_level_text(data, tag)?.ok_or_else(|| {
        Error::Instance(format!(
            "{name} is absent while the other half of the pair is present; \
             Table C.11-1b requires each half when the other is declared"
        ))
    })?;
    let parsed = value
        .parse::<f64>()
        .map_err(|_| Error::Instance(format!("{name} is '{value}', not a number")))?;
    if !parsed.is_finite() {
        return Err(Error::Instance(format!("{name} is {parsed}, not finite")));
    }
    Ok(parsed)
}

/// Borrow the first frame's pixel bytes out of an instance.
///
/// The whole pixel element is a borrow; a multi-frame instance is refused
/// rather than silently taking frame zero, because a study that should
/// have been one image and is not is a fact the caller needs to know.
pub fn frame<'a>(data: &'a [u8], geometry: &Geometry) -> Result<Pixels<'a>, Error> {
    if geometry.frames > 1 {
        return Err(Error::Instance(format!(
            "{} frames; this engine reads single-frame images",
            geometry.frames
        )));
    }
    if geometry.samples != 1 {
        return Err(Error::Instance(format!(
            "{} samples per pixel; this engine reads monochrome images",
            geometry.samples
        )));
    }
    let bytes = clarus_adapters::codec::pixel_data::extract_pixel_data(data)
        .ok_or_else(|| Error::Instance("no PixelData (7FE0,0010)".to_string()))?;
    pixels_from_bytes(bytes, geometry)
}

/// Build a [`Pixels`] view over ALREADY-EXTRACTED pixel bytes.
///
/// [`frame`] is the whole-instance entry point: it extracts the Pixel Data
/// element first and refuses multi-frame / multi-sample instances. This one
/// is for callers that already hold the extracted bytes - the workdir a
/// volume model is assembled from keeps exactly those bytes - so the decode
/// stays the one [`Pixels::sample`] and no second decoder is introduced.
pub fn pixels_from_bytes<'a>(bytes: &'a [u8], geometry: &Geometry) -> Result<Pixels<'a>, Error> {
    let width = match geometry.bits_allocated {
        8 => SampleWidth::U8,
        16 => SampleWidth::U16,
        other => {
            return Err(Error::Instance(format!(
                "BitsAllocated {other}; this engine reads 8 or 16 bit samples"
            )));
        }
    };

    let pixels = Pixels {
        bytes,
        rows: geometry.rows,
        cols: geometry.cols,
        samples: geometry.samples,
        width,
        bits_stored: geometry.bits_stored,
        inverted: geometry.inverted,
        signed: geometry.signed,
    };
    if !pixels.is_complete() {
        return Err(Error::Instance(format!(
            "pixel data is {} bytes; the geometry needs {}",
            pixels.len(),
            pixels.expected_samples() * width.bytes()
        )));
    }
    Ok(pixels)
}

/// Resolve and parse one integer attribute from the TOP LEVEL.
///
/// The production readers take geometry from the top level
/// ([`top_level_number`]); this entry point is what the tests use to exercise
/// the VR dispatch in [`number_value`] against hand-built instances whose tag
/// layout is simple enough for the top-level walk.
#[cfg(test)]
fn number(data: &[u8], tag: (u16, u16)) -> Option<i64> {
    let offset = find_top_level_tag(data, tag).ok().flatten()?;
    let (vr, value_offset, length) = element_header(data, offset)?;
    number_value(data, &vr, value_offset, length)
}

/// Read one integer attribute from the TOP LEVEL of the dataset.
///
/// Geometry attributes are top-level by definition (PS3.3 C.7.6.3). A walk
/// that descends INTO an undefined-length sequence lets a nested item's copy
/// of the tag win over the image's own declaration, so this walk skips every
/// sequence wholesale.
///
/// `Ok(None)` is the tag's genuine absence at the top level; `Err` is a
/// walk that could not stay aligned, which the caller must refuse rather
/// than read as absent.
fn top_level_number(data: &[u8], tag: (u16, u16)) -> Result<Option<i64>, Error> {
    let Some(offset) = find_top_level_tag(data, tag)? else {
        return Ok(None);
    };
    let Some((vr, value_offset, length)) = element_header(data, offset) else {
        return Ok(None);
    };
    Ok(number_value(data, &vr, value_offset, length))
}

/// Parse the value of one element header already split into its parts.
///
/// The VR decides how the value is encoded, not its length. An integer
/// attribute in the field is US, SS, UL or SL (binary) or IS (text, often
/// padded with a trailing space); dispatching on length alone read the text
/// form as binary - `"1 "` is two bytes, and two bytes of `0x31 0x20` are
/// the number 8241, so a padded IS silently became a coordinate nobody
/// entered (PS3.5 6.2, Table 6.2-1: the VR is the encoding, and IS is a
/// character string).
///
/// A binary VR whose length is not the one its VR prescribes is not read as
/// either form: the value is malformed, and guessing would place a landmark
/// in the wrong place.
fn number_value(data: &[u8], vr: &str, value_offset: usize, length: Length) -> Option<i64> {
    let Length::Defined(length) = length else {
        return None;
    };
    match vr {
        // Unsigned/signed short: two bytes little endian.
        "US" => {
            if length != 2 {
                return None;
            }
            let low = *data.get(value_offset)?;
            let high = *data.get(value_offset + 1)?;
            Some(i64::from(u16::from_le_bytes([low, high])))
        }
        "SS" => {
            if length != 2 {
                return None;
            }
            let low = *data.get(value_offset)?;
            let high = *data.get(value_offset + 1)?;
            Some(i64::from(i16::from_le_bytes([low, high])))
        }
        // Unsigned/signed long: four bytes little endian.
        "UL" => {
            if length != 4 {
                return None;
            }
            let bytes = data.get(value_offset..value_offset + 4)?;
            let raw = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            Some(i64::from(raw))
        }
        "SL" => {
            if length != 4 {
                return None;
            }
            let bytes = data.get(value_offset..value_offset + 4)?;
            let raw = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            Some(i64::from(raw))
        }
        // IS and every other VR: the value is text.
        _ => {
            let bytes = data.get(value_offset..value_offset.checked_add(length)?)?;
            let text = String::from_utf8_lossy(bytes);
            text.trim().parse::<i64>().ok()
        }
    }
}

/// The byte offset of a TOP-LEVEL element's header.
///
/// `Ok(None)` means the tag is genuinely absent; `Err` means the walk could
/// not stay aligned - a malformed element header, or a nesting depth beyond
/// [`MAX_SEQUENCE_NESTING`]. The two are deliberately distinct so a
/// depth-limit refusal is never read back as "no Modality LUT".
///
/// A walk that descends INTO an undefined-length sequence stays reachable
/// past the item stream, but it is wrong for anything read from a nested
/// dataset. When an instance
/// is updated, PS3.3 A.4 makes the replaced attributes part of the
/// (0400,0561) Original Attributes Sequence, and those items carry the OLD
/// Modality LUT SEQUENCE and the OLD Rescale pair. Reading the history as
/// if it were current reports a LUT the instance no longer has - and a
/// `modality_lut_sequence: true` flag raised by a sequence a vendor REMOVED
/// would make every consumer refuse an image whose current values are fine.
///
/// This walk therefore skips every sequence wholesale, defined or not: an
/// undefined one is bounded by its own (FFFE,E0DD) delimiter, which is what
/// the item-aware walk below tracks. Nothing outside a dataset's top level
/// is reported.
fn find_top_level_tag(data: &[u8], tag: (u16, u16)) -> Result<Option<usize>, Error> {
    let mut offset = 132; // past the preamble and the "DICM" magic
    while offset + 8 <= data.len() {
        let group = u16::from_le_bytes([data[offset], data[offset + 1]]);
        let element = u16::from_le_bytes([data[offset + 2], data[offset + 3]]);
        if group == 0xFFFE {
            // A delimiter at this level ends a structure that started
            // above it; the caller that entered already skipped past.
            offset += 8;
            continue;
        }
        let Some((vr, value_offset, length)) = element_header(data, offset) else {
            // A malformed header means the walk cannot stay aligned, so the
            // caller must refuse the instance rather than read the missed
            // attribute as absent.
            return Err(Error::Instance(format!(
                "malformed element header at byte {offset} while scanning for \
                 ({:04X},{:04X})",
                tag.0, tag.1
            )));
        };
        if (group, element) == tag {
            // A match is not enough on its own: the caller reads the value
            // that follows this header, and a DEFINED length that runs past
            // the end of the dataset is a truncated element, not an
            // attribute to read. The advance branch below refuses that
            // shape; the match branch must apply the same check, or a Pixel
            // Spacing whose header declares four bytes with only two left is
            // accepted as "no spacing" and the SEG writer substitutes 1\\1.
            // An undefined-length match is left alone: the text reader
            // already treats an undefined-length value as absent.
            if let Length::Defined(bytes) = length {
                let end = value_offset.checked_add(bytes).ok_or_else(|| {
                    Error::Instance(format!(
                        "element at byte {offset} declares a length that overflows"
                    ))
                })?;
                if end > data.len() {
                    return Err(Error::Instance(format!(
                        "element at byte {offset} declares {bytes} bytes ending at {end}, \
                         past the end of the {}-byte dataset",
                        data.len()
                    )));
                }
            }
            return Ok(Some(offset));
        }
        let advance = match length {
            Length::Defined(bytes) => {
                // A declared value that runs past the end of the dataset is a
                // truncated element, not an absent tag: advancing past EOF
                // and returning Ok(None) reads a cut-off rescale as "no
                // Modality LUT" and the consumer applies the identity. The
                // value must end within the buffer; ending exactly AT the
                // buffer's end is the last complete element, and the walk
                // then returns Ok(None) naturally.
                let end = value_offset.checked_add(bytes).ok_or_else(|| {
                    Error::Instance(format!(
                        "element at byte {offset} declares a length that overflows"
                    ))
                })?;
                if end > data.len() {
                    return Err(Error::Instance(format!(
                        "element at byte {offset} declares {bytes} bytes ending at {end}, \
                         past the end of the {}-byte dataset",
                        data.len()
                    )));
                }
                end - offset
            }
            // Undefined length: jump to the matching sequence delimiter. The
            // nesting counter is what keeps a NESTED (FFFE,E0DD) - one that
            // closes an item inside an item - from ending the outer walk
            // early and leaving the rest of the dataset unread.
            Length::Undefined => {
                // An undefined-length UN holds Implicit VR items even in an
                // Explicit VR dataset (PS3.5 6.2.2), so the item walk is
                // told the inner encoding rather than assuming explicit.
                let Some(end) = skip_undefined_sequence(data, value_offset, 0, vr == "UN") else {
                    return Err(Error::Instance(format!(
                        "an undefined-length sequence at byte {offset} has no closing \
                         delimiter within the nesting budget (PS3.5 7.5)"
                    )));
                };
                end - offset
            }
        };
        if advance == 0 {
            return Ok(None);
        }
        offset += advance;
    }
    // Fewer than eight bytes may remain without the cursor sitting exactly at
    // EOF: 1..7 trailing bytes cannot form an element header, so the walk
    // cannot stay aligned. Returning Ok(None) there would report a genuine
    // absence for a dataset whose last element was CUT OFF, and `rescale`
    // would then publish no linear transform instead of refusing the
    // truncated source.
    if offset != data.len() {
        return Err(Error::Instance(format!(
            "truncated element header at byte {offset} while scanning for \
             ({:04X},{:04X})",
            tag.0, tag.1
        )));
    }
    Ok(None)
}

/// Split one element header inside an item, honoring the item's encoding.
///
/// `implicit` is the encoding of the item's contents. An Explicit VR item
/// still has one exception: an element whose VR is UN and whose length is
/// undefined holds a Value Field encoded Implicit VR (PS3.5 6.2.2), so the
/// walker recurses into that element with the implicit flag set. The third
/// tuple element is the encoding of the element's OWN contents for that
/// recursion; it is meaningless when the length is defined.
fn item_element(data: &[u8], offset: usize, implicit: bool) -> Option<(usize, Length, bool)> {
    if implicit {
        let (value_offset, length) = element_header_implicit(data, offset)?;
        // In Implicit VR the only undefined-length elements are sequences;
        // the UN VR does not exist in that encoding, so nested content
        // stays implicit.
        Some((value_offset, length, true))
    } else {
        let (vr, value_offset, length) = element_header(data, offset)?;
        // PS3.5 6.2.2: an undefined-length UN holds Implicit VR content
        // even in an Explicit VR dataset.
        Some((value_offset, length, vr == "UN"))
    }
}

/// The offset just past the (FFFE,E0DD) closing an undefined-length sequence.
///
/// An undefined-length sequence's value is a flat run of ITEMS: each begins
/// with (FFFE,E000) and its length is either declared - skip by it - or
/// undefined, in which case the item runs to its own (FFFE,E00D) and may
/// itself contain further sequences. The run ends at the sequence's
/// (FFFE,E0DD).
///
/// Depth is therefore not a counter over one flat stream: an undefined item
/// is consumed by recursing into it and returning past ITS terminator, so
/// the only delimiters this loop sees at its own level are item starts and
/// the sequence end. A nested (FFFE,E00D) never reaches here.
///
/// `implicit` is the encoding of the item stream itself: an undefined-length
/// UN holds Implicit VR items even in an Explicit VR dataset (PS3.5 6.2.2),
/// while an ordinary SQ holds the dataset's own encoding.
fn skip_undefined_sequence(
    data: &[u8],
    mut offset: usize,
    depth: usize,
    implicit: bool,
) -> Option<usize> {
    if depth > MAX_SEQUENCE_NESTING {
        return None;
    }
    while offset + 8 <= data.len() {
        let group = u16::from_le_bytes([data[offset], data[offset + 1]]);
        let element = u16::from_le_bytes([data[offset + 2], data[offset + 3]]);
        if group != 0xFFFE {
            // An attribute directly inside the sequence (not wrapped in an
            // item) is malformed, but skipping it by its declared length is
            // still the only recovery that keeps the walk aligned.
            let (value_offset, length, inner_implicit) = item_element(data, offset, implicit)?;
            let advance = match length {
                Length::Defined(bytes) => value_offset + bytes - offset,
                Length::Undefined => {
                    skip_undefined_item(data, value_offset, depth + 1, inner_implicit)? - offset
                }
            };
            if advance == 0 {
                return None;
            }
            offset += advance;
            continue;
        }
        match element {
            // (FFFE,E000) item start.
            0xE000 => {
                let length = u32::from_le_bytes([
                    data[offset + 4],
                    data[offset + 5],
                    data[offset + 6],
                    data[offset + 7],
                ]);
                let length = usize::try_from(length).ok()?;
                if length == Length::SENTINEL {
                    // Undefined item: it runs to its own (FFFE,E00D), which
                    // the recursive walk consumes and reports past. The item
                    // inherits the sequence's encoding.
                    offset = skip_undefined_item(data, offset + 8, depth + 1, implicit)?;
                } else {
                    offset += 8 + length;
                }
                continue;
            }
            // (FFFE,E0DD) sequence delimiter: the sequence ends here.
            0xE0DD => return Some(offset + 8),
            // A stray item or sequence delimiter at this level: consume the
            // header and keep looking for the sequence's own terminator.
            _ => {
                offset += 8;
                continue;
            }
        }
    }
    None
}

/// The offset just past the (FFFE,E00D) closing an undefined-length item.
///
/// The item's contents are ordinary attributes, so an undefined-length
/// sequence INSIDE it is skipped by the same walk that skips one at the top
/// level, and the item's own terminator is the (FFFE,E00D) seen at THIS
/// level - one that a nested item has already consumed.
///
/// `implicit` is the encoding of this item's contents: the items of an
/// undefined-length UN are Implicit VR even in an Explicit VR dataset
/// (PS3.5 6.2.2).
fn skip_undefined_item(
    data: &[u8],
    mut offset: usize,
    depth: usize,
    implicit: bool,
) -> Option<usize> {
    if depth > MAX_SEQUENCE_NESTING {
        return None;
    }
    while offset + 8 <= data.len() {
        let group = u16::from_le_bytes([data[offset], data[offset + 1]]);
        let element = u16::from_le_bytes([data[offset + 2], data[offset + 3]]);
        if group == 0xFFFE {
            match element {
                // A nested item inside this one: skip it in place. The
                // nested item inherits this item's encoding.
                0xE000 => {
                    let length = u32::from_le_bytes([
                        data[offset + 4],
                        data[offset + 5],
                        data[offset + 6],
                        data[offset + 7],
                    ]);
                    let length = usize::try_from(length).ok()?;
                    if length == Length::SENTINEL {
                        offset = skip_undefined_item(data, offset + 8, depth + 1, implicit)?;
                    } else {
                        offset += 8 + length;
                    }
                    continue;
                }
                // This item's own terminator.
                0xE00D => return Some(offset + 8),
                // A sequence delimiter seen here closes a sequence that
                // started inside this item and was already skipped.
                _ => {
                    offset += 8;
                    continue;
                }
            }
        }
        let (value_offset, length, inner_implicit) = item_element(data, offset, implicit)?;
        let advance = match length {
            Length::Defined(bytes) => value_offset + bytes - offset,
            Length::Undefined => {
                skip_undefined_sequence(data, value_offset, depth + 1, inner_implicit)? - offset
            }
        };
        if advance == 0 {
            return None;
        }
        offset += advance;
    }
    None
}

/// An element's length, as PS3.5 7.5.1 defines it.
///
/// The sentinel is not an extreme length but the ABSENCE of one, and
/// treating it as a number is how a reader ends up 65535 bytes into a
/// structure it thinks it has skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Length {
    Defined(usize),
    Undefined,
}

impl Length {
    /// The undefined-length sentinel, `FFFFFFFF` (PS3.5 7.5.1).
    const SENTINEL: usize = 0xFFFF_FFFF;
}

/// Split an element header into `(vr, value offset, length)`.
///
/// The size of the length field is the VR's, not the caller's: a VR absent
/// from the long list has a plain 16-bit length with no reserved field, and
/// reading a 32-bit length where a 16-bit one belongs puts the value offset
/// four bytes off (PS3.5 Table 7.1-1, and its complement 7.1-2).
fn element_header(data: &[u8], offset: usize) -> Option<(String, usize, Length)> {
    let vr = String::from_utf8_lossy(data.get(offset + 4..offset + 6)?).into_owned();
    // The VRs with a 32-bit length use a two-byte reserved field first.
    let long = matches!(
        vr.as_str(),
        "OB" | "OW" | "OF" | "SQ" | "UT" | "UN" | "OD" | "OL" | "UC" | "UR" | "OV" | "SV" | "UV"
    );
    if long {
        let bytes = data.get(offset + 8..offset + 12)?;
        let length = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        // A long VR's length field is the only span that can reach the
        // sentinel: a 16-bit length cannot express it, and 65535 is a real
        // value length there.
        let length = match usize::try_from(length) {
            Ok(bytes) if bytes == Length::SENTINEL => Length::Undefined,
            Ok(bytes) => Length::Defined(bytes),
            Err(_) => return None,
        };
        Some((vr, offset + 12, length))
    } else {
        let bytes = data.get(offset + 6..offset + 8)?;
        let length = u16::from_le_bytes([bytes[0], bytes[1]]);
        Some((vr, offset + 8, Length::Defined(usize::from(length))))
    }
}

/// Split an Implicit VR element header into `(value offset, length)`.
///
/// Implicit VR has no VR field: the tag is followed by a 32-bit Value
/// Length (PS3.5 7.1.2), so the header is eight bytes and the undefined
/// sentinel still lives in that 32-bit field (PS3.5 7.5.1). This is the
/// header form the contents of an undefined-length UN use even inside an
/// Explicit VR dataset (PS3.5 6.2.2).
fn element_header_implicit(data: &[u8], offset: usize) -> Option<(usize, Length)> {
    let bytes = data.get(offset + 4..offset + 8)?;
    let length = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let length = match usize::try_from(length) {
        Ok(bytes) if bytes == Length::SENTINEL => Length::Undefined,
        Ok(bytes) => Length::Defined(bytes),
        Err(_) => return None,
    };
    Some((offset + 8, length))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal explicit VR little endian instance with the given
    /// attributes, so the reader is exercised on bytes rather than on a
    /// struct a test constructed.
    pub(crate) fn instance(attrs: &[(&str, u16, u16, Vec<u8>)], pixels: Option<&[u8]>) -> Vec<u8> {
        let mut out = vec![0u8; 128];
        out.extend_from_slice(b"DICM");
        for (vr, group, element, value) in attrs {
            out.extend_from_slice(&group.to_le_bytes());
            out.extend_from_slice(&element.to_le_bytes());
            let long = matches!(
                *vr,
                "OB" | "OW" | "OF" | "SQ" | "UT" | "UN" | "OD" | "OL" | "UC" | "UR"
            );
            out.extend_from_slice(vr.as_bytes());
            if long {
                out.extend_from_slice(&[0, 0]);
                out.extend_from_slice(&(value.len() as u32).to_le_bytes());
            } else {
                // A short-VR header carries a 16-bit length, so a fixture
                // value beyond it would be written with a wrapped length -
                // the same defect the serializer's own header writer
                // refuses. A test that silently built such a file would
                // pin behaviour on bytes no writer should produce.
                assert!(
                    value.len() <= crate::pr::SHORT_VR_MAX,
                    "fixture value of {} bytes does not fit a short VR",
                    value.len()
                );
                out.extend_from_slice(&(value.len() as u16).to_le_bytes());
            }
            out.extend_from_slice(value);
        }
        if let Some(pixels) = pixels {
            out.extend_from_slice(&0x7FE0u16.to_le_bytes());
            out.extend_from_slice(&0x0010u16.to_le_bytes());
            out.extend_from_slice(b"OW");
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
            out.extend_from_slice(pixels);
        }
        out
    }

    fn us(value: u16) -> Vec<u8> {
        value.to_le_bytes().to_vec()
    }

    /// One undefined-length sequence holding a single item, as the derived
    /// encoder writes (0008,2112): an `SQ` header whose length is the
    /// sentinel, then an item that is itself undefined-length, then the
    /// item's own elements, then the two delimiters that close it.
    ///
    /// Written out byte by byte rather than through the serializer, because
    /// the reader is the subject: a fixture built by the code under test
    /// would agree with it by construction.
    fn undefined_length_sequence(
        group: u16,
        element: u16,
        item_attrs: &[(&str, u16, u16, Vec<u8>)],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&group.to_le_bytes());
        out.extend_from_slice(&element.to_le_bytes());
        out.extend_from_slice(b"SQ");
        out.extend_from_slice(&[0, 0]); // reserved, then the 32-bit length
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // PS3.5 7.5.1
        // (FFFE,E000) item with an undefined length of its own.
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE000u16.to_le_bytes());
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        for (vr, item_group, item_element, value) in item_attrs {
            out.extend_from_slice(&item_group.to_le_bytes());
            out.extend_from_slice(&item_element.to_le_bytes());
            out.extend_from_slice(vr.as_bytes());
            let long = matches!(*vr, "OB" | "OW" | "OF" | "SQ" | "UT" | "UN");
            if long {
                out.extend_from_slice(&[0, 0]);
                out.extend_from_slice(&(value.len() as u32).to_le_bytes());
            } else {
                out.extend_from_slice(&(value.len() as u16).to_le_bytes());
            }
            out.extend_from_slice(value);
        }
        // (FFFE,E00D) item delimiter, then (FFFE,E0DD) sequence delimiter.
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE00Du16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE0DDu16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }

    /// A derived instance, byte for byte as `derived.rs` writes one: the
    /// undefined-length (0008,2112) Source Image Sequence sits between the
    /// instance identity and the pixel geometry, so the geometry tags the
    /// reader wants come AFTER the sequence it has to skip.
    fn derived_shaped_instance(rows: u16, cols: u16) -> Vec<u8> {
        let mut out = vec![0u8; 128];
        out.extend_from_slice(b"DICM");
        // The identity, in the tag order `derived.rs` writes it. The UID is
        // padded to an even length with NUL, the rule `write_string`
        // applies: an odd length would make every later offset odd and the
        // fixture would stop resembling a real file.
        for (vr, group, element, value) in [
            ("UI", 0x0008u16, 0x0016u16, "1.2.840.10008.5.1.4.1.1.7"),
            ("CS", 0x0008, 0x0060, "DX"),
        ] {
            let mut bytes = value.as_bytes().to_vec();
            if !bytes.len().is_multiple_of(2) {
                bytes.push(b'\0');
            }
            out.extend_from_slice(&group.to_le_bytes());
            out.extend_from_slice(&element.to_le_bytes());
            out.extend_from_slice(vr.as_bytes());
            out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&bytes);
        }
        out.extend_from_slice(&undefined_length_sequence(
            0x0008,
            0x2112,
            &[
                ("UI", 0x0008, 0x1150, b"1.2.840.10008.5.1.4.1.1.1".to_vec()),
                ("UI", 0x0008, 0x1155, b"1.2.3.4.9".to_vec()),
            ],
        ));
        // The geometry the reader is looking for, written AFTER the
        // sequence - if the skip lands anywhere but the delimiter, these
        // four bytes are never reached.
        for (vr, group, element, value) in geometry_attrs(rows, cols, 16) {
            out.extend_from_slice(&group.to_le_bytes());
            out.extend_from_slice(&element.to_le_bytes());
            out.extend_from_slice(vr.as_bytes());
            out.extend_from_slice(&(value.len() as u16).to_le_bytes());
            out.extend_from_slice(&value);
        }
        out
    }

    #[test]
    fn geometry_is_read_past_an_undefined_length_sequence() {
        // The defect this pins: the sentinel clamped to 65535 put the walk
        // 65535 bytes into the file, from where it read item contents as
        // top-level elements and reported "no Rows" for an instance whose
        // Rows is right there. clinfer's own derived output carries an
        // undefined-length (0008,2112), so this is the second pass over a
        // study the first pass wrote.
        let data = derived_shaped_instance(1024, 1024);
        let g = geometry(&data).expect("geometry past the undefined-length sequence");
        assert_eq!(g.rows, 1024);
        assert_eq!(g.cols, 1024);
        assert_eq!(g.bits_allocated, 16);
        assert_eq!(g.samples, 1);
    }

    #[test]
    fn the_tags_after_an_undefined_length_sequence_are_all_reachable() {
        // Not only Rows: every reader that walks the dataset has to get past
        // the same sequence, and a walk that resynchronises by luck would
        // leave some of them behind.
        let data = derived_shaped_instance(512, 640);
        // The identity, before the sequence. The UID is returned WITHOUT the
        // NUL pad the writer added to make its odd length even (PS3.5 6.2):
        // the reader strips the padding, so the value is the UID itself and
        // compares equal to the same UID spelled out anywhere else.
        assert_eq!(
            sop_class_uid(&data)
                .expect("the walk stays aligned")
                .as_deref(),
            Some("1.2.840.10008.5.1.4.1.1.7"),
            "the identity before the sequence"
        );
        assert_eq!(
            modality(&data).expect("the walk stays aligned").as_deref(),
            Some("DX"),
            "also before the sequence"
        );
        assert_eq!(
            pixel_spacing(&data).expect("the walk stays aligned"),
            None,
            "absent, and absent is not a miss"
        );
        assert_eq!(
            top_level_number(&data, TAG_ROWS).expect("the walk stays aligned"),
            Some(512),
            "the Rows after the sequence"
        );
        assert_eq!(
            top_level_number(&data, TAG_COLUMNS).expect("the walk stays aligned"),
            Some(640),
            "the Columns after the sequence"
        );
        assert_eq!(
            top_level_number(&data, TAG_BITS_STORED).expect("the walk stays aligned"),
            Some(16),
            "BitsStored after the sequence"
        );
    }

    /// An instance declaring the tags whose padding rules differ: a UID of
    /// odd length that must be padded with NUL, and a CS of odd length that
    /// must be padded with SPACE (PS3.5 6.2).
    fn instance_with_padded_strings() -> Vec<u8> {
        let mut out = vec![0u8; 128];
        out.extend_from_slice(b"DICM");
        // 27 characters, so odd, so one NUL pad -> 28 bytes.
        let uid = b"1.2.840.10008.5.1.4.1.1.7";
        assert!(!uid.len().is_multiple_of(2), "the fixture UID must be odd");
        let mut padded_uid = uid.to_vec();
        padded_uid.push(0);
        // 5 characters, so odd, so one SPACE pad -> 6 bytes.
        let mut padded_cs = b"DERIV".to_vec();
        padded_cs.push(b' ');
        for (vr, group, element, value) in [
            ("UI", 0x0008u16, 0x0016u16, padded_uid.as_slice()),
            ("CS", 0x0008, 0x0008, padded_cs.as_slice()),
        ] {
            out.extend_from_slice(&group.to_le_bytes());
            out.extend_from_slice(&element.to_le_bytes());
            out.extend_from_slice(vr.as_bytes());
            out.extend_from_slice(&(value.len() as u16).to_le_bytes());
            out.extend_from_slice(value);
        }
        out
    }

    #[test]
    fn a_uid_is_returned_without_the_nul_pad_its_odd_length_asked_for() {
        // The latent mine this closes: `text` trims whitespace and not NUL,
        // so an odd-length UID came back with its pad byte attached and
        // compared unequal to the same UID written out. Nothing compares a
        // UID against a constant today, which is the only reason this had
        // not surfaced.
        let data = instance_with_padded_strings();
        assert_eq!(
            sop_class_uid(&data)
                .expect("the walk stays aligned")
                .as_deref(),
            Some("1.2.840.10008.5.1.4.1.1.7"),
            "the pad byte is the writer's, not part of the UID"
        );
        assert_eq!(
            sop_class_uid(&data)
                .expect("the walk stays aligned")
                .as_deref(),
            Some("1.2.840.10008.5.1.4.1.1.7"),
            "and it compares equal to the same UID spelled out"
        );
    }

    #[test]
    fn a_uid_reader_strips_a_space_pad_too() {
        // A writer that pads a UID with SPACE is non-conformant, and it
        // occurs. The UID is what precedes the pad, whichever byte it is.
        let mut out = vec![0u8; 128];
        out.extend_from_slice(b"DICM");
        let mut value = b"1.2.840.10008.5.1.4.1.1.7".to_vec();
        value.push(b' ');
        out.extend_from_slice(&0x0008u16.to_le_bytes());
        out.extend_from_slice(&0x0016u16.to_le_bytes());
        out.extend_from_slice(b"UI");
        out.extend_from_slice(&(value.len() as u16).to_le_bytes());
        out.extend_from_slice(&value);
        assert_eq!(
            sop_class_uid(&out)
                .expect("the walk stays aligned")
                .as_deref(),
            Some("1.2.840.10008.5.1.4.1.1.7")
        );
    }

    #[test]
    fn the_top_level_text_reader_keeps_its_space_trim() {
        // CS, LO and PN are SPACE-padded (PS3.5 6.2); the top-level text
        // reader trims that back off so the value is comparable.
        let data = instance_with_padded_strings();
        assert_eq!(
            top_level_text(&data, (0x0008, 0x0008))
                .expect("the walk stays aligned")
                .as_deref(),
            Some("DERIV"),
            "the SPACE pad is trimmed"
        );
    }

    #[test]
    fn an_empty_uid_reads_as_absent_rather_than_as_an_empty_string() {
        // A UID of no characters identifies nothing, so it is reported the
        // same way an absent one is - which is what every caller already
        // does with `None`.
        let mut out = vec![0u8; 128];
        out.extend_from_slice(b"DICM");
        out.extend_from_slice(&0x0008u16.to_le_bytes());
        out.extend_from_slice(&0x0016u16.to_le_bytes());
        out.extend_from_slice(b"UI");
        out.extend_from_slice(&0u16.to_le_bytes());
        assert_eq!(sop_class_uid(&out).expect("the walk stays aligned"), None);
    }

    #[test]
    fn a_defined_length_sequence_is_still_skipped_by_its_length() {
        // The fix must not turn every sequence into a walk: a defined length
        // is still the cheaper skip, and a walk that descends into a defined
        // sequence would be reading a length the writer already promised.
        // The item here says its value is 8 bytes, and the sequence says its
        // value is the whole item, so the walk must land exactly on the
        // element that follows - a byte either way and Rows is missed.
        let mut out = vec![0u8; 128];
        out.extend_from_slice(b"DICM");
        out.extend_from_slice(&0x0008u16.to_le_bytes());
        out.extend_from_slice(&0x2112u16.to_le_bytes());
        out.extend_from_slice(b"SQ");
        out.extend_from_slice(&[0, 0]);
        // The sequence's own value: an 8-byte item header plus 8 bytes of
        // item value = 16, so the element ends 16 bytes after the value
        // begins and never needs a delimiter.
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE000u16.to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(b"1.2.3.4\0");
        for (vr, group, element, value) in geometry_attrs(3, 9, 16) {
            out.extend_from_slice(&group.to_le_bytes());
            out.extend_from_slice(&element.to_le_bytes());
            out.extend_from_slice(vr.as_bytes());
            out.extend_from_slice(&(value.len() as u16).to_le_bytes());
            out.extend_from_slice(&value);
        }
        assert_eq!(number(&out, TAG_ROWS), Some(3));
        assert_eq!(number(&out, TAG_COLUMNS), Some(9));
    }

    /// A short-VR element and its neighbour, so a reader that gets the
    /// length width wrong for one of them is caught.
    #[test]
    fn the_length_width_follows_the_vr_and_not_the_element() {
        // UL is a SHORT VR (PS3.5 Table 7.1-2 lists it), unlike OB/OW/UN:
        // reading four length bytes where two belong puts the value offset
        // four bytes off, and the next element is read from the middle of a
        // value.
        let mut out = vec![0u8; 128];
        out.extend_from_slice(b"DICM");
        // (0002,0000) UL, a short VR whose value happens to be four bytes.
        out.extend_from_slice(&0x0002u16.to_le_bytes());
        out.extend_from_slice(&0x0000u16.to_le_bytes());
        out.extend_from_slice(b"UL");
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        // Then the attribute the reader wants.
        out.extend_from_slice(&0x0028u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"US");
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&7u16.to_le_bytes());
        assert_eq!(number(&out, TAG_ROWS), Some(7));
    }

    fn geometry_attrs(rows: u16, cols: u16, bits: u16) -> Vec<(&'static str, u16, u16, Vec<u8>)> {
        vec![
            ("US", 0x0028, 0x0010, us(rows)),
            ("US", 0x0028, 0x0011, us(cols)),
            ("US", 0x0028, 0x0100, us(bits)),
            ("US", 0x0028, 0x0101, us(bits)),
            ("US", 0x0028, 0x0002, us(1)),
            ("CS", 0x0028, 0x0004, b"MONOCHROME2".to_vec()),
        ]
    }

    #[test]
    fn geometry_is_read_from_the_instance() {
        let data = instance(&geometry_attrs(4, 5, 16), None);
        let g = geometry(&data).expect("geometry");
        assert_eq!(g.rows, 4);
        assert_eq!(g.cols, 5);
        assert_eq!(g.samples, 1);
        assert_eq!(g.bits_allocated, 16);
        assert_eq!(g.bits_stored, 16);
        assert_eq!(g.frames, 1);
        assert!(!g.inverted);
        assert!(!g.signed);
    }

    #[test]
    fn bits_stored_is_read_from_the_top_level_not_a_nested_item() {
        // A nested sequence item declaring 12 bits must not mask the image's
        // own 16-bit declaration. A walk that descends INTO an undefined-
        // length sequence reads the item's BitsStored first, and an unsigned
        // sample of 5000 decodes through 12 bits as 904. The geometry reader
        // must take BitsStored from the top level only.
        let mut out = vec![0u8; 128];
        out.extend_from_slice(b"DICM");
        // An undefined-length sequence whose item declares 12 bits, BEFORE
        // the image's own geometry.
        out.extend_from_slice(&undefined_length_sequence(
            0x0008,
            0x2112,
            &[("US", 0x0028, 0x0101, us(12))],
        ));
        // The image's own geometry declares 16 bits on a 1x1 grid.
        for (vr, group, element, value) in geometry_attrs(1, 1, 16) {
            out.extend_from_slice(&group.to_le_bytes());
            out.extend_from_slice(&element.to_le_bytes());
            out.extend_from_slice(vr.as_bytes());
            out.extend_from_slice(&(value.len() as u16).to_le_bytes());
            out.extend_from_slice(&value);
        }
        // One 16-bit unsigned sample, 5000.
        out.extend_from_slice(&0x7FE0u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"OW");
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&5000u16.to_le_bytes());

        let g = geometry(&out).expect("geometry");
        assert_eq!(g.bits_stored, 16, "the top-level BitsStored wins");
        let pixels = frame(&out, &g).expect("the single frame");
        assert_eq!(
            pixels.sample(0),
            Some(5000),
            "5000 under 16 bits stays 5000"
        );
    }

    #[test]
    fn an_undefined_length_un_is_walked_as_implicit_vr() {
        // PS3.5 6.2.2: an undefined-length UN holds Implicit VR content even
        // in an Explicit VR dataset. The item walker must read 8-byte
        // Implicit VR headers there; reading the explicit form desyncs and
        // never reaches the top-level Rows after the UN.
        let mut out = vec![0u8; 128];
        out.extend_from_slice(b"DICM");
        // (7FE1,0010) UN, undefined length.
        out.extend_from_slice(&0x7FE1u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"UN");
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // Item (FFFE,E000), undefined length.
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE000u16.to_le_bytes());
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // One Implicit VR US element: tag + 32-bit length, NO VR bytes.
        out.extend_from_slice(&0x0028u16.to_le_bytes());
        out.extend_from_slice(&0x0101u16.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&12u16.to_le_bytes());
        // Item delimiter, then sequence delimiter.
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE00Du16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&0xE0DDu16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        // The top-level Rows AFTER the UN.
        out.extend_from_slice(&0x0028u16.to_le_bytes());
        out.extend_from_slice(&0x0010u16.to_le_bytes());
        out.extend_from_slice(b"US");
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&1024u16.to_le_bytes());

        let offset = find_top_level_tag(&out, TAG_ROWS)
            .expect("the walk stays aligned through the UN")
            .expect("Rows is present after the UN");
        let (vr, value_offset, length) = element_header(&out, offset).expect("Rows header");
        assert_eq!(vr, "US", "the element after the UN is the top-level Rows");
        let Length::Defined(2) = length else {
            panic!("Rows is a defined two-byte US");
        };
        let rows = u16::from_le_bytes([out[value_offset], out[value_offset + 1]]);
        assert_eq!(rows, 1024);
    }

    /// A (0028,0103) that is PRESENT but not readable as a US is not the same
    /// as an absent one: defaulting it to unsigned reads every negative value
    /// as a large positive one, and the instance decodes into plausible
    /// numbers that mean the wrong thing. A four-byte US is exactly that
    /// shape - the attribute is there, its length is not US's.
    #[test]
    fn a_malformed_pixel_representation_is_an_error_not_unsigned() {
        let mut attrs = geometry_attrs(4, 5, 16);
        attrs.push(("US", 0x0028, 0x0103, vec![1, 0, 0, 0]));
        let data = instance(&attrs, None);

        let message = match geometry(&data) {
            Err(Error::Instance(message)) => message,
            Ok(g) => panic!(
                "a present-but-unreadable PixelRepresentation must not be defaulted, got signed={}",
                g.signed
            ),
        };
        assert!(
            message.contains("PixelRepresentation"),
            "the error names the attribute: {message}"
        );
    }

    /// The same rule for (0028,0101): a value that does not fit the reader's
    /// type is a stated-but-unreadable attribute, not a missing one.
    #[test]
    fn a_malformed_bits_stored_is_an_error_not_the_allocated_default() {
        let mut attrs = geometry_attrs(4, 5, 16);
        // Replace the well-formed BitsStored with a value over 255.
        attrs.retain(|(_, g, e, _)| !(*g == 0x0028 && *e == 0x0101));
        attrs.push(("US", 0x0028, 0x0101, us(300)));
        let data = instance(&attrs, None);

        let message = match geometry(&data) {
            Err(Error::Instance(message)) => message,
            Ok(g) => panic!(
                "a BitsStored of 300 must not fall back to BitsAllocated, got {}",
                g.bits_stored
            ),
        };
        assert!(
            message.contains("BitsStored"),
            "the error names the attribute: {message}"
        );
    }

    #[test]
    fn a_bits_stored_outside_the_allocated_range_is_refused() {
        // PS3.5 8.1.1: Bits Stored cannot exceed Bits Allocated, and zero is
        // not a width. A declared BitsStored of 0 silently read as one bit
        // turns a 16-bit word holding 1024 into 0 - a wrong value under a
        // right name. Both edges are refused by name, not clamped.
        let mut zero = geometry_attrs(2, 2, 16);
        zero.retain(|(_, g, e, _)| !(*g == 0x0028 && *e == 0x0101));
        zero.push(("US", 0x0028, 0x0101, us(0)));
        let data = instance(&zero, None);
        let message = match geometry(&data) {
            Err(Error::Instance(message)) => message,
            Ok(g) => panic!("BitsStored 0 must be refused, got {}", g.bits_stored),
        };
        assert!(message.contains("BitsStored"), "{message}");

        let mut too_wide = geometry_attrs(2, 2, 8);
        too_wide.retain(|(_, g, e, _)| !(*g == 0x0028 && *e == 0x0101));
        too_wide.push(("US", 0x0028, 0x0101, us(16)));
        let data = instance(&too_wide, None);
        let message = match geometry(&data) {
            Err(Error::Instance(message)) => message,
            Ok(g) => panic!(
                "BitsStored 16 over 8 allocated bits must be refused, got {}",
                g.bits_stored
            ),
        };
        assert!(message.contains("BitsStored"), "{message}");
    }

    /// The default is still applied when the attribute is genuinely ABSENT -
    /// the fix distinguishes the two cases rather than refusing both.
    #[test]
    fn an_absent_bits_stored_and_pixel_representation_keep_their_defaults() {
        let mut attrs = geometry_attrs(4, 5, 16);
        attrs.retain(|(_, g, e, _)| !(*g == 0x0028 && (*e == 0x0101 || *e == 0x0103)));
        let data = instance(&attrs, None);

        let g = geometry(&data).expect("omitted attributes are legal");
        assert_eq!(g.bits_stored, 16, "absent BitsStored follows BitsAllocated");
        assert!(!g.signed, "absent PixelRepresentation means unsigned");
    }

    #[test]
    fn the_sop_class_uid_is_read_from_the_instance() {
        let mut attrs = geometry_attrs(2, 2, 8);
        attrs.push((
            "UI",
            0x0008,
            0x0016,
            b"1.2.840.10008.5.1.4.1.1.1.1".to_vec(),
        ));
        let data = instance(&attrs, None);
        assert_eq!(
            sop_class_uid(&data)
                .expect("the walk stays aligned")
                .as_deref(),
            Some("1.2.840.10008.5.1.4.1.1.1.1"),
            "the result object's (0008,1150) value"
        );
    }

    #[test]
    fn image_orientation_is_read_from_the_top_level_not_a_nested_item() {
        // A nested copy of (0020,0037) inside an undefined-length sequence,
        // placed BEFORE the image's own declaration. A walk that descends
        // into the sequence reads the nested value first and reports it as
        // the image's orientation; the reader must skip the sequence and take
        // the top-level value only - the shape an updated instance has after
        // PS3.3 A.4 moves the replaced attributes into (0400,0561).
        let mut data = instance(&[], None);
        data.extend_from_slice(&undefined_length_sequence(
            0x0400,
            0x0561,
            &[("DS", 0x0020, 0x0037, b"0\\1\\0\\0\\0\\1".to_vec())],
        ));
        let top = b"1\\0\\0\\0\\1\\0";
        data.extend_from_slice(&0x0020u16.to_le_bytes());
        data.extend_from_slice(&0x0037u16.to_le_bytes());
        data.extend_from_slice(b"DS");
        data.extend_from_slice(&(top.len() as u16).to_le_bytes());
        data.extend_from_slice(top);

        assert_eq!(
            image_orientation_patient(&data).expect("the walk stays aligned"),
            Some([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]),
            "the top-level orientation wins over the nested copy"
        );
    }

    #[test]
    fn a_nested_only_pixel_spacing_falls_back_to_absence() {
        // (0028,0030) declared ONLY inside an undefined-length sequence item.
        // The image itself declares no spacing at the top level, so the
        // reader must report absence rather than let the nested value leak
        // in: a segmentation would otherwise claim a measurement scale the
        // image does not actually declare at its own level.
        let mut data = instance(&[], None);
        data.extend_from_slice(&undefined_length_sequence(
            0x0400,
            0x0561,
            &[("DS", 0x0028, 0x0030, b"0.25\\0.25".to_vec())],
        ));

        assert_eq!(
            pixel_spacing(&data).expect("the walk stays aligned"),
            None,
            "a nested-only spacing is not a top-level declaration"
        );
    }

    #[test]
    fn monochrome1_is_recorded_as_inverted() {
        let mut attrs = geometry_attrs(2, 2, 8);
        attrs[5] = ("CS", 0x0028, 0x0004, b"MONOCHROME1".to_vec());
        let data = instance(&attrs, None);
        assert!(geometry(&data).expect("geometry").inverted);
    }

    #[test]
    fn a_missing_geometry_attribute_is_named() {
        let attrs: Vec<_> = geometry_attrs(4, 5, 16)
            .into_iter()
            .filter(|(_, _, element, _)| *element != 0x0011)
            .collect();
        let data = instance(&attrs, None);
        let err = geometry(&data).expect_err("no columns");
        assert!(err.to_string().contains("Columns"), "{err}");
    }

    #[test]
    fn pixels_are_borrowed_from_the_instance() {
        // Four 16-bit samples.
        let samples: Vec<u8> = [10u16, 20, 30, 40]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let data = instance(&geometry_attrs(2, 2, 16), Some(&samples));
        let g = geometry(&data).expect("geometry");
        let pixels = frame(&data, &g).expect("pixels");
        assert_eq!(pixels.len(), 8);
        assert_eq!(pixels.gray(0, 0), Some(10));
        assert_eq!(pixels.gray(0, 1), Some(20));
        assert_eq!(pixels.gray(1, 0), Some(30));
        assert_eq!(pixels.gray(1, 1), Some(40));
        // Out of range reads are refused rather than wrapping.
        assert_eq!(pixels.gray(2, 0), None);
        assert_eq!(pixels.gray(0, 2), None);
    }

    #[test]
    fn eight_bit_samples_read_as_unsigned_bytes() {
        let samples = vec![0u8, 127, 200, 255];
        let data = instance(&geometry_attrs(2, 2, 8), Some(&samples));
        let g = geometry(&data).expect("geometry");
        let pixels = frame(&data, &g).expect("pixels");
        assert_eq!(pixels.width, SampleWidth::U8);
        assert_eq!(pixels.gray(0, 0), Some(0));
        assert_eq!(pixels.gray(1, 1), Some(255));
    }

    #[test]
    fn a_signed_instance_sign_extends() {
        // Bits Stored 12 in a 16-bit word (the fixture's default): the
        // significant range is -2048..2047, and the extension is from bit 11.
        // Extending from bit 15 instead would read a stored -1 as +4095, so
        // every negative sample would arrive positive.
        //
        // The samples are written the way a 12-bit source writes them: -1 is
        // 0x0FFF, not 0xFFFF. The high nibble is unused and left clear.
        let samples: Vec<u8> = [0x0FFFu16, 0x0800, 0x0000, 0x07FF]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let mut attrs = geometry_attrs(2, 2, 16);
        // 12 bits stored in a 16-bit word: the fixture's full-width default
        // is replaced so the sign extension below is from bit 11, not 15.
        attrs.retain(|(_, g, e, _)| !(*g == 0x0028 && *e == 0x0101));
        attrs.push(("US", 0x0028, 0x0101, us(12)));
        attrs.push(("US", 0x0028, 0x0103, us(1)));
        let data = instance(&attrs, Some(&samples));
        let g = geometry(&data).expect("geometry");
        assert!(g.signed);
        assert_eq!(g.bits_stored, 12, "the fixture's word carries 12 bits");
        let pixels = frame(&data, &g).expect("pixels");
        assert_eq!(
            pixels.gray(0, 0),
            Some(-1),
            "0x0FFF is -1 at 12 bits stored, not +4095"
        );
        assert_eq!(pixels.gray(0, 1), Some(-2048));
        assert_eq!(pixels.gray(1, 1), Some(2047));
    }

    #[test]
    fn the_unused_high_bits_of_a_narrow_word_are_not_significant() {
        // PS3.5 8.1.1 says the bits above Bits Stored are "not considered
        // significant", so a writer may leave anything there. A 12-bit
        // unsigned sample of 100 is 0x0064, but a dirty writer may put
        // 0xF064 in the word; reading the whole word reports 61540 instead of
        // 100. The mask is what keeps Bits Allocated from fabricating value.
        let mut attrs = geometry_attrs(2, 2, 16);
        attrs.retain(|(_, g, e, _)| !(*g == 0x0028 && *e == 0x0101));
        attrs.push(("US", 0x0028, 0x0101, us(12)));
        for value in [0xF064u16, 0x0064] {
            attrs.retain(|(_, g, e, _)| (*g, *e) != (0x7FE0, 0x0010));
            let mut samples = Vec::new();
            for _ in 0..4 {
                samples.extend_from_slice(&value.to_le_bytes());
            }
            let data = instance(&attrs, Some(&samples));
            let g = geometry(&data).expect("geometry");
            let pixels = frame(&data, &g).expect("pixels");
            assert_eq!(
                pixels.gray(0, 0),
                Some(100),
                "12 significant bits of {value:#06x} are 100, not the whole word"
            );
        }
    }

    #[test]
    fn sixteen_bit_samples_are_read_little_endian() {
        // The byte order is little-endian because PS3.5 7.1.2 (Explicit VR
        // Little Endian) and 7.1.3 (Explicit VR Big Endian) are separate
        // transfer syntaxes, and the fetch contract asks the origin for
        // explicit VR LITTLE endian. The fixture writes 1024 as 00 04 and
        // 258 as 02 01: a big-endian reader reports 4 and 258-flipped.
        //
        // Nothing in the reader consults the host's own byte order, so this
        // holds on every architecture; the test is what stops a `to_ne_bytes`
        // from creeping in.
        let samples: Vec<u8> = [1024u16, 258, 1]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let attrs = geometry_attrs(1, 3, 16);
        let data = instance(&attrs, Some(&samples));
        let g = geometry(&data).expect("geometry");
        let pixels = frame(&data, &g).expect("pixels");
        assert_eq!(pixels.gray(0, 0), Some(1024), "00 04 is 1024, not 4");
        assert_eq!(pixels.gray(0, 1), Some(258), "02 01 is 258, not 513");
        assert_eq!(pixels.gray(0, 2), Some(1), "01 00 is 1, not 256");
    }

    #[test]
    fn a_multiframe_instance_is_refused_rather_than_truncated() {
        let mut attrs = geometry_attrs(2, 2, 16);
        attrs.push(("IS", 0x0028, 0x0008, b"4".to_vec()));
        let samples = vec![0u8; 32];
        let data = instance(&attrs, Some(&samples));
        let g = geometry(&data).expect("geometry");
        assert_eq!(g.frames, 4);
        let err = frame(&data, &g).expect_err("multiframe");
        assert!(err.to_string().contains("4 frames"), "{err}");
    }

    #[test]
    fn a_colour_instance_is_refused() {
        let mut attrs = geometry_attrs(2, 2, 8);
        attrs[4] = ("US", 0x0028, 0x0002, us(3));
        let samples = vec![0u8; 12];
        let data = instance(&attrs, Some(&samples));
        let g = geometry(&data).expect("geometry");
        let err = frame(&data, &g).expect_err("colour");
        assert!(err.to_string().contains("3 samples"), "{err}");
    }

    #[test]
    fn a_short_pixel_buffer_is_refused_with_both_sizes() {
        // The geometry says four 16-bit samples; only three are present.
        let data = instance(&geometry_attrs(2, 2, 16), Some(&[0u8; 6]));
        let g = geometry(&data).expect("geometry");
        let err = frame(&data, &g).expect_err("short");
        let text = err.to_string();
        assert!(text.contains("6 bytes"), "{text}");
        assert!(text.contains("needs 8"), "{text}");
    }

    #[test]
    fn a_missing_pixel_element_is_named() {
        let data = instance(&geometry_attrs(2, 2, 16), None);
        let g = geometry(&data).expect("geometry");
        let err = frame(&data, &g).expect_err("no pixels");
        assert!(err.to_string().contains("PixelData"), "{err}");
    }

    #[test]
    fn an_unsupported_bit_depth_is_refused_by_name() {
        let data = instance(&geometry_attrs(2, 2, 32), Some(&[0u8; 32]));
        let g = geometry(&data).expect("geometry");
        let err = frame(&data, &g).expect_err("32 bit");
        assert!(err.to_string().contains("BitsAllocated 32"), "{err}");
    }

    #[test]
    fn zero_dimensions_are_refused() {
        let data = instance(&geometry_attrs(0, 5, 16), Some(&[0u8; 4]));
        let err = geometry(&data).expect_err("zero rows");
        assert!(err.to_string().contains("zero"), "{err}");
    }

    /// (0002,0010) is read from bytes already in hand, borrowed not owned.
    #[test]
    fn the_transfer_syntax_is_borrowed_from_the_file_meta() {
        let mut attrs = geometry_attrs(2, 2, 8);
        attrs.insert(
            0,
            ("UI", 0x0002, 0x0010, b"1.2.840.10008.1.2.4.70".to_vec()),
        );
        let data = instance(&attrs, None);
        assert_eq!(
            transfer_syntax_uid(&data),
            Some(&b"1.2.840.10008.1.2.4.70"[..]),
            "the UID is returned as a slice of the instance"
        );
    }

    #[test]
    fn a_padded_transfer_syntax_reads_without_its_padding() {
        // UI pads with NUL to an even length (PS3.5 6.2); a writer that
        // pads with a space instead still reads.
        for (spelling, expected) in [
            (b"1.2.840.10008.1.2.1\0".to_vec(), "1.2.840.10008.1.2.1"),
            (
                b"1.2.840.10008.1.2.4.70 ".to_vec(),
                "1.2.840.10008.1.2.4.70",
            ),
        ] {
            let mut attrs = geometry_attrs(2, 2, 8);
            attrs.insert(0, ("UI", 0x0002, 0x0010, spelling));
            let data = instance(&attrs, None);
            let uid = transfer_syntax_uid(&data).expect("readable");
            assert_eq!(
                String::from_utf8_lossy(uid),
                expected,
                "the padding is trimmed and the UID itself is intact"
            );
        }
    }

    #[test]
    fn a_missing_transfer_syntax_is_reported_as_absent() {
        // The absence is a fact the caller acts on: an instance whose
        // encoding cannot be established must not be read as uncompressed.
        let data = instance(&geometry_attrs(2, 2, 8), None);
        assert_eq!(transfer_syntax_uid(&data), None);
    }

    /// The landmark coordinates, which is what `number` is for.
    const TAG_X: (u16, u16) = (0x0070, 0x0022);

    #[test]
    fn a_padded_is_value_is_read_as_the_number_it_says() {
        // The defect: `"1 "` is two bytes, and reading two bytes as binary
        // gives 0x2031 = 8241. A landmark at x=1 must not become x=8241.
        let data = instance(&[("IS", 0x0070, 0x0022, b"1 ".to_vec())], None);
        assert_eq!(number(&data, TAG_X), Some(1), "a padded IS is text");
    }

    #[test]
    fn is_text_is_parsed_not_decoded() {
        let data = instance(&[("IS", 0x0070, 0x0022, b"12".to_vec())], None);
        assert_eq!(number(&data, TAG_X), Some(12));
        let negative = instance(&[("IS", 0x0070, 0x0022, b"-7".to_vec())], None);
        assert_eq!(number(&negative, TAG_X), Some(-7));
    }

    #[test]
    fn a_us_value_is_read_as_binary() {
        let data = instance(&[("US", 0x0070, 0x0022, us(5))], None);
        assert_eq!(number(&data, TAG_X), Some(5));
        // Two bytes whose text reading would differ from their binary one:
        // 0x0031 is 49, and as text it is "1" then a NUL.
        let tricky = instance(&[("US", 0x0070, 0x0022, us(49))], None);
        assert_eq!(number(&tricky, TAG_X), Some(49));
    }

    #[test]
    fn a_ss_value_is_read_as_signed() {
        let data = instance(
            &[("SS", 0x0070, 0x0022, (-2i16).to_le_bytes().to_vec())],
            None,
        );
        assert_eq!(number(&data, TAG_X), Some(-2));
    }

    #[test]
    fn a_ul_value_is_read_as_four_bytes() {
        let data = instance(
            &[("UL", 0x0070, 0x0022, 70_000u32.to_le_bytes().to_vec())],
            None,
        );
        assert_eq!(number(&data, TAG_X), Some(70_000));
    }

    #[test]
    fn a_binary_vr_with_the_wrong_length_is_refused() {
        // A US carrying four bytes is malformed. Reading it either way
        // would place the landmark at a number nobody wrote.
        let data = instance(&[("US", 0x0070, 0x0022, vec![1, 0, 0, 0])], None);
        assert_eq!(number(&data, TAG_X), None);
    }

    #[test]
    fn the_rescale_pair_is_read_by_role_not_by_tag_number() {
        // (0028,1052) is the INTERCEPT and (0028,1053) the SLOPE, so a
        // reader that trusted the counting order would report slope -1024
        // and intercept 1 for this instance - the transform inverted, and
        // every HU value wrong.
        let data = instance(
            &[
                ("DS", 0x0028, 0x1052, b"-1024 ".to_vec()),
                ("DS", 0x0028, 0x1053, b"1 ".to_vec()),
                ("LO", 0x0028, 0x1054, b"HU".to_vec()),
            ],
            None,
        );
        let rescale = rescale(&data)
            .expect("a declared pair")
            .expect("a declared pair is complete");
        assert_eq!(rescale.slope, 1.0);
        assert_eq!(rescale.intercept, -1024.0);
        assert_eq!(rescale.units.as_deref(), Some("HU"));
    }

    #[test]
    fn an_absent_modality_lut_is_identity_and_not_a_default() {
        // A source with no Rescale Intercept/Slope gets no transformation
        // (C.11 C.11-1). Reporting slope 1 with intercept -1024 here would
        // be this reader inventing a LUT, which is what turns a correctly
        // stored MR into apparent air.
        let data = instance(&[("US", 0x0028, 0x0010, us(4))], None);
        assert_eq!(rescale(&data), Ok(None));
    }

    #[test]
    fn a_defined_length_element_extending_past_eof_is_refused_not_absent() {
        // A truncated element whose declared value runs past the end of the
        // dataset: the old walk advanced past EOF and returned Ok(None), so a
        // rescale read from a cut-off file was reported as "no Modality LUT"
        // and the consumer applied the identity. The walk must refuse the
        // truncated element rather than claim the tag is absent.
        let mut data = vec![0u8; 128];
        data.extend_from_slice(b"DICM");
        // (0008,0060) CS Modality, declared 4 bytes but only 2 present.
        data.extend_from_slice(&0x0008u16.to_le_bytes());
        data.extend_from_slice(&0x0060u16.to_le_bytes());
        data.extend_from_slice(b"CS");
        data.extend_from_slice(&4u16.to_le_bytes());
        data.extend_from_slice(b"CT");

        let error = rescale(&data).expect_err("a truncated element is refused");
        assert!(
            error.to_string().contains("past the end"),
            "the refusal names the truncation: {error}"
        );
    }

    #[test]
    fn the_last_complete_element_ending_at_eof_is_absent_not_truncated() {
        // The walk returning Ok(None) is correct when the dataset ends exactly
        // at a complete element's end. The fix must not read a well-formed
        // file that simply has no rescale as truncated.
        let mut data = vec![0u8; 128];
        data.extend_from_slice(b"DICM");
        data.extend_from_slice(&0x0008u16.to_le_bytes());
        data.extend_from_slice(&0x0060u16.to_le_bytes());
        data.extend_from_slice(b"CS");
        data.extend_from_slice(&2u16.to_le_bytes());
        data.extend_from_slice(b"CT");
        assert_eq!(rescale(&data), Ok(None));
    }

    #[test]
    fn a_slope_without_an_intercept_is_a_truncated_source() {
        // Table C.11-1b makes Slope 1C "required if Rescale Intercept is
        // present"; a lone slope is a truncated source, and the old reader
        // dropped it to `None` so a consumer applied the identity to stored
        // samples. Refused by name instead.
        let data = instance(&[("DS", 0x0028, 0x1053, b"2.5 ".to_vec())], None);
        let error = rescale(&data).expect_err("a lone slope is refused");
        assert!(
            error.to_string().contains("Intercept"),
            "the reason names the missing half: {error}"
        );
    }

    #[test]
    fn a_modality_lut_sequence_is_reported_as_the_other_form() {
        // The sequence form has no slope to substitute, and C.11.1 makes
        // the two forms exclusive. Detected separately so a consumer that
        // can only do m*SV + b refuses instead of passing stored samples
        // off as modality units.
        let data = instance(
            &[("SQ", 0x0028, 0x3000, vec![0xFF, 0xFF, 0xFF, 0xFF])],
            None,
        );
        assert!(has_modality_lut_sequence(&data).expect("readable instance"));
        assert_eq!(rescale(&data), Ok(None));
    }

    #[test]
    fn a_removed_modality_lut_in_the_history_is_not_current() {
        // An updated instance records what it REPLACED inside (0400,0561)
        // Original Attributes Sequence (PS3.3 A.4). Here the history holds a
        // Modality LUT Sequence the instance no longer has, while the CURRENT
        // values are a plain linear pair. A lookup that walks into the
        // undefined-length history item reports the sequence as current and
        // every consumer then refuses an image it could read perfectly.
        let mut history = Vec::new();
        // (0400,0561) SQ, undefined length.
        history.extend_from_slice(&0x0400u16.to_le_bytes());
        history.extend_from_slice(&0x0561u16.to_le_bytes());
        history.extend_from_slice(b"SQ");
        history.extend_from_slice(&[0, 0]);
        history.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // (FFFE,E000) item, undefined length, carrying the OLD LUT.
        history.extend_from_slice(&0xFFFEu16.to_le_bytes());
        history.extend_from_slice(&0xE000u16.to_le_bytes());
        history.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // The OLD Modality LUT Sequence (0028,3000): an undefined-length
        // sequence holding one undefined-length item, each element closed by
        // its OWN delimiter - the item by (FFFE,E00D), the sequence by
        // (FFFE,E0DD). A fixture that shared one delimiter for both made the
        // scanner consume the outer structure's terminator as the inner one
        // and reach EOF with the outer item still open.
        history.extend_from_slice(&0x0028u16.to_le_bytes());
        history.extend_from_slice(&0x3000u16.to_le_bytes());
        history.extend_from_slice(b"SQ");
        history.extend_from_slice(&[0, 0]);
        history.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        history.extend_from_slice(&0xFFFEu16.to_le_bytes());
        history.extend_from_slice(&0xE000u16.to_le_bytes());
        history.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        history.extend_from_slice(&0xFFFEu16.to_le_bytes());
        history.extend_from_slice(&0xE00Du16.to_le_bytes());
        history.extend_from_slice(&0u32.to_le_bytes());
        history.extend_from_slice(&0xFFFEu16.to_le_bytes());
        history.extend_from_slice(&0xE0DDu16.to_le_bytes());
        history.extend_from_slice(&0u32.to_le_bytes());
        // Close the outer item, then the outer history sequence.
        history.extend_from_slice(&0xFFFEu16.to_le_bytes());
        history.extend_from_slice(&0xE00Du16.to_le_bytes());
        history.extend_from_slice(&0u32.to_le_bytes());
        history.extend_from_slice(&0xFFFEu16.to_le_bytes());
        history.extend_from_slice(&0xE0DDu16.to_le_bytes());
        history.extend_from_slice(&0u32.to_le_bytes());

        // The CURRENT linear pair is written AFTER the history, so the
        // scanner must skip the whole history and RESUME to find it - the
        // positive lookup that proves the walk did not stop at the inner
        // delimiter.
        let mut data = instance(&[], None);
        data.extend_from_slice(&history);
        for (vr, group, element, value) in [
            ("DS", 0x0028u16, 0x1052u16, b"-1024 ".to_vec()),
            ("DS", 0x0028, 0x1053, b"1 ".to_vec()),
            ("LO", 0x0028, 0x1054, b"HU".to_vec()),
        ] {
            data.extend_from_slice(&group.to_le_bytes());
            data.extend_from_slice(&element.to_le_bytes());
            data.extend_from_slice(vr.as_bytes());
            data.extend_from_slice(&(value.len() as u16).to_le_bytes());
            data.extend_from_slice(&value);
        }

        assert!(
            !has_modality_lut_sequence(&data).expect("the history is well-formed"),
            "the sequence lives in the replaced-attributes history, not at the \
             top level, so the instance does not currently declare one"
        );
        let rescale = rescale(&data)
            .expect("the current linear pair after the history")
            .expect("the current linear pair is complete");
        assert_eq!(rescale.slope, 1.0);
        assert_eq!(rescale.intercept, -1024.0);
    }

    #[test]
    fn a_nested_sequence_does_not_hide_the_current_pair() {
        // A top-level undefined-length sequence BEFORE the rescale attributes
        // must be skipped wholesale, not walked into: the walk has to land
        // past its (FFFE,E0DD) and keep reading. The item contains a nested
        // item delimiter, so a depth-unaware skip would stop early.
        let mut data = instance(&[], None);
        data.extend_from_slice(&0x0008u16.to_le_bytes());
        data.extend_from_slice(&0x2112u16.to_le_bytes());
        data.extend_from_slice(b"SQ");
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        data.extend_from_slice(&0xFFFEu16.to_le_bytes());
        data.extend_from_slice(&0xE000u16.to_le_bytes());
        data.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // A nested sequence inside the item, holding one item and closed by
        // its OWN delimiters: the item header is what the item delimiter
        // (FFFE,E00D) closes, and the sequence's own (FFFE,E0DD) follows it.
        data.extend_from_slice(&0x0040u16.to_le_bytes());
        data.extend_from_slice(&0xA730u16.to_le_bytes());
        data.extend_from_slice(b"SQ");
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        data.extend_from_slice(&0xFFFEu16.to_le_bytes());
        data.extend_from_slice(&0xE000u16.to_le_bytes());
        data.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        data.extend_from_slice(&0xFFFEu16.to_le_bytes());
        data.extend_from_slice(&0xE00Du16.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&0xFFFEu16.to_le_bytes());
        data.extend_from_slice(&0xE0DDu16.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        // Close the outer item, then the outer sequence.
        for tag in [0xE00Du16, 0xE0DDu16] {
            data.extend_from_slice(&0xFFFEu16.to_le_bytes());
            data.extend_from_slice(&tag.to_le_bytes());
            data.extend_from_slice(&0u32.to_le_bytes());
        }
        for (vr, group, element, value) in [
            ("DS", 0x0028u16, 0x1052u16, b"-1024 ".to_vec()),
            ("DS", 0x0028, 0x1053, b"1 ".to_vec()),
        ] {
            data.extend_from_slice(&group.to_le_bytes());
            data.extend_from_slice(&element.to_le_bytes());
            data.extend_from_slice(vr.as_bytes());
            data.extend_from_slice(&(value.len() as u16).to_le_bytes());
            data.extend_from_slice(&value);
        }

        let rescale = rescale(&data)
            .expect("the pair after the sequence")
            .expect("the pair after the sequence is complete");
        assert_eq!(rescale.slope, 1.0);
        assert_eq!(rescale.intercept, -1024.0);
    }

    /// A run of `levels` undefined-length (0008,2112) sequences, each holding
    /// one undefined-length item that holds the next sequence, closed by the
    /// same number of item-then-sequence delimiters in reverse order.
    fn nested_sequences(levels: usize) -> Vec<u8> {
        let mut out = instance(&[], None);
        for _ in 0..levels {
            out.extend_from_slice(&0x0008u16.to_le_bytes());
            out.extend_from_slice(&0x2112u16.to_le_bytes());
            out.extend_from_slice(b"SQ");
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            out.extend_from_slice(&0xFFFEu16.to_le_bytes());
            out.extend_from_slice(&0xE000u16.to_le_bytes());
            out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        }
        for _ in 0..levels {
            out.extend_from_slice(&0xFFFEu16.to_le_bytes());
            out.extend_from_slice(&0xE00Du16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0xFFFEu16.to_le_bytes());
            out.extend_from_slice(&0xE0DDu16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        out
    }

    #[test]
    fn a_deeply_nested_dataset_is_a_parse_error_not_an_absent_lut() {
        // The skip walk recurses one frame per undefined-length level, so a
        // crafted dataset can nest them far enough to exhaust the stack. The
        // bound turns that into a parse error, and the caller refuses the
        // instance rather than reading the missed attribute as absent - the
        // one outcome that would silently apply the identity to stored
        // samples.
        let deep = nested_sequences(40);
        let error = has_modality_lut_sequence(&deep).expect_err("over-deep nesting is refused");
        assert!(error.to_string().contains("delimiter"), "{error}");

        // A shallow, well-formed nesting stays readable and reports a genuine
        // absence, not an error.
        let shallow = nested_sequences(4);
        assert!(
            !has_modality_lut_sequence(&shallow).expect("shallow nesting is readable"),
            "no Modality LUT Sequence is declared anywhere in the shallow fixture"
        );
    }

    #[test]
    fn a_truncated_pixel_spacing_is_refused_not_absent() {
        // A Pixel Spacing header that declares four value bytes but supplies
        // only two is a truncated element. The match branch must refuse it;
        // otherwise `pixel_spacing` returns None and the SEG writer
        // substitutes its own 1\\1 spacing for a value the instance DID
        // declare.
        let mut data = vec![0u8; 128];
        data.extend_from_slice(b"DICM");
        data.extend_from_slice(&0x0028u16.to_le_bytes());
        data.extend_from_slice(&0x0030u16.to_le_bytes());
        data.extend_from_slice(b"DS");
        data.extend_from_slice(&4u16.to_le_bytes()); // declares four bytes
        data.extend_from_slice(b"0.7"); // supplies two

        let message = match pixel_spacing(&data) {
            Err(Error::Instance(message)) => message,
            other => panic!("a truncated spacing must be refused, got {other:?}"),
        };
        assert!(message.contains("past the end"), "{message}");
    }

    #[test]
    fn a_trailing_partial_element_header_is_refused_not_absent() {
        // Four trailing bytes hold only a tag, not a header: 1..7 bytes that
        // cannot form an element header. The walk must refuse rather than
        // return Ok(None), which `rescale` would read as "no Modality LUT"
        // and the worker would publish no linear transform for a source whose
        // rescale was CUT OFF.
        let mut data = vec![0u8; 128];
        data.extend_from_slice(b"DICM");
        data.extend_from_slice(&0x0028u16.to_le_bytes());
        data.extend_from_slice(&0x1053u16.to_le_bytes());

        let message = match rescale(&data) {
            Err(Error::Instance(message)) => message,
            other => panic!("a trailing partial header must be refused, got {other:?}"),
        };
        assert!(message.contains("truncated element header"), "{message}");
    }

    #[test]
    fn a_present_but_empty_image_position_is_refused_not_absent() {
        // A zero-length Image Position (0020,0032) is the tag PRESENT with an
        // empty value, which `top_level_text` reports as None just like an
        // absent tag. The two are different: an absent position is legal, an
        // empty one is malformed, and the SEG writer must refuse the frame
        // position rather than drop it.
        let mut data = vec![0u8; 128];
        data.extend_from_slice(b"DICM");
        data.extend_from_slice(&0x0020u16.to_le_bytes());
        data.extend_from_slice(&0x0032u16.to_le_bytes());
        data.extend_from_slice(b"DS");
        data.extend_from_slice(&0u16.to_le_bytes());

        let message = match image_position_patient(&data) {
            Err(Error::Instance(message)) => message,
            other => panic!("an empty position must be refused, got {other:?}"),
        };
        assert!(message.contains("ImagePositionPatient"), "{message}");
    }

    #[test]
    fn a_pixel_spacing_with_an_extra_component_is_refused() {
        // C.7.6.2 Pixel Spacing is a pair; a third component is a different
        // value, not a shorter spelling of the pair. `0.7\\0.7\\9` must not
        // read as [0.7, 0.7], or a mis-encoded spacing travels into Pixel
        // Measures and every measurement is wrong.
        let data = instance(&[("DS", 0x0028, 0x0030, b"0.7\\0.7\\9".to_vec())], None);
        let message = match pixel_spacing(&data) {
            Err(Error::Instance(message)) => message,
            other => panic!("an extra component must be refused, got {other:?}"),
        };
        assert!(message.contains("PixelSpacing"), "{message}");
    }
}
