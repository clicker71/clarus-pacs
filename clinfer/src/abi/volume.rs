// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! Assembling a model-ready volume from a stack of source frames.
//!
//! A 3-D model wants one thing: a rescaled, physically-scaled array with an
//! affine that says where it sits in the patient. Every producer that wanted
//! that used to work it out again in its own language, and each of them got
//! to disagree with the standard and with the others. This module is the one
//! implementation, and the three rules it applies are each defined exactly
//! once by DICOM:
//!
//! * the Modality LUT (`output = m*SV + b`) - PS3.3 C.11.1;
//! * the Image Plane geometry and its affine - PS3.3 C.7.6.2, with the
//!   orthogonality and unit-norm constraints C.7.6.2.1.1 states;
//! * the frame ORDER - which no attribute carries, so it is derived from the
//!   positions along the plane normal the orientation defines.
//!
//! The array is laid out `[z][row][column]` and the affine maps a
//! `(column, row, slice)` index to a patient point in RAS. Those two
//! conventions are the whole contract with the consumer; everything else here
//! is refusal.

use std::fmt;

/// The largest volume this builder will assemble, in megabytes of f32.
///
/// 4 bytes per sample, so a 512x512x500 stack is ~500 MiB and this default
/// admits it with room for a large CT. The bound exists because the array is
/// built from a request (a study and a rule), and an unbounded allocation
/// driven by fetched data is a denial of service with no upper bound: a
/// corrupted or hostile `Rows`/`Columns` would otherwise reserve terabytes
/// before anything noticed.
pub const DEFAULT_MAX_VOLUME_MB: u64 = 1024;

/// Why a stack could not be assembled.
///
/// `Eq` is not derived: `NonUniform` and `OffAxis` carry measurements, and
/// claiming total equivalence over a float is a promise the type cannot keep
/// once a NaN is in play. `PartialEq` is what the gates need.
#[derive(Debug, Clone, PartialEq)]
pub enum VolumeError {
    /// Fewer than two frames: a segmentation model needs a volume.
    NotAVolume(usize),
    /// A frame is missing an Image Plane attribute the builder needs.
    MissingGeometry { frame: u32, attribute: &'static str },
    /// The row/column direction cosines are not two unit, orthogonal vectors.
    ///
    /// PS3.3 C.7.6.2.1.1: "The row and column direction cosine vectors shall
    /// be orthogonal ... shall be normal, i.e., the dot product of each
    /// direction cosine vector with itself shall be unity."
    Orientation {
        frame: u32,
        reason: OrientationFault,
    },
    /// A Pixel Spacing gap is not a positive distance.
    ///
    /// PS3.3 10.7.1.1 defines it as "the physical distance in the Patient
    /// between the center of each pixel", so it cannot be negative, and zero
    /// collapses that axis.
    PixelSpacing { frame: u32 },
    /// Two frames disagree about the in-plane spacing.
    SpacingMismatch { frame: u32 },
    /// Two frames disagree about the orientation beyond the rounding bound.
    OrientationMismatch { frame: u32 },
    /// The slices do not advance along the normal, or repeat a position.
    NotAdvancing,
    /// The slice steps are not uniform.
    NonUniform { smallest: f64, largest: f64 },
    /// A slice sits off the line fitted through the stack.
    OffAxis { frame: u32, distance_mm: f64 },
    /// A frame's samples could not be read with the geometry it declared.
    Samples { frame: u32, reason: String },
    /// A Modality LUT is present but only half of it was declared.
    IncompleteRescale { frame: u32, missing: &'static str },
    /// The Modality LUT SEQUENCE form is present and cannot be approximated.
    ModalityLutSequence { frame: u32 },
    /// The assembled array would exceed the configured budget.
    TooLarge { bytes: u64, limit: u64 },
}

/// Which of the C.7.6.2.1.1 constraints a cosine pair broke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrientationFault {
    /// The row vector is not unit length.
    RowNotUnit,
    /// The column vector is not unit length.
    ColumnNotUnit,
    /// The two vectors are not perpendicular.
    NotOrthogonal,
}

impl fmt::Display for VolumeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAVolume(count) => write!(
                f,
                "the study has {count} frame(s); a segmentation model needs a volume"
            ),
            Self::MissingGeometry { frame, attribute } => write!(
                f,
                "frame {frame} carries no {attribute}; a volume cannot be built without \
                 the Image Plane attributes the source declared, and substituting a \
                 default would produce a mask nobody can place"
            ),
            Self::Orientation { frame, reason } => {
                let what = match reason {
                    OrientationFault::RowNotUnit => {
                        "the row direction cosines are not a unit vector"
                    }
                    OrientationFault::ColumnNotUnit => {
                        "the column direction cosines are not a unit vector"
                    }
                    OrientationFault::NotOrthogonal => {
                        "the row and column direction cosines are not perpendicular"
                    }
                };
                write!(
                    f,
                    "frame {frame}: {what}. PS3.3 C.7.6.2.1.1 requires two unit, \
                     orthogonal direction cosine vectors, so this is not an image plane"
                )
            }
            Self::PixelSpacing { frame } => write!(
                f,
                "frame {frame} declares a non-positive pixel spacing. PS3.3 10.7.1.1 \
                 defines it as the physical distance between pixel centres, and zero \
                 is only meaningful for a singleton dimension"
            ),
            Self::SpacingMismatch { frame } => write!(
                f,
                "frame {frame} declares a different pixel spacing from frame 1; one \
                 volume has one in-plane spacing"
            ),
            Self::OrientationMismatch { frame } => write!(
                f,
                "frame {frame} has a different orientation from frame 1; frames with \
                 different direction cosines are not one volume (gantry tilt or a \
                 second series), and concatenating them would place voxels at wrong \
                 positions"
            ),
            Self::NotAdvancing => f.write_str(
                "the slices do not advance along the volume normal (every position \
                 projects to the same point, or two share one); one task covers one \
                 series",
            ),
            Self::NonUniform { smallest, largest } => write!(
                f,
                "the slice spacing is not uniform ({smallest:.4}..{largest:.4} mm); a \
                 resampled grid would move every voxel off its own slice"
            ),
            Self::OffAxis { frame, distance_mm } => write!(
                f,
                "frame {frame} sits {distance_mm:.3} mm off the volume normal; slices \
                 displaced sideways are not one stack, and placing them on the line \
                 would move voxels the source did not move"
            ),
            Self::Samples { frame, reason } => {
                write!(f, "frame {frame}: {reason}")
            }
            Self::IncompleteRescale { frame, missing } => write!(
                f,
                "frame {frame} declares only half of its Modality LUT ({missing} is \
                 absent); the linear form needs both Rescale Slope and Rescale \
                 Intercept, and treating it as the identity would pass stored samples \
                 off as modality units"
            ),
            Self::ModalityLutSequence { frame } => write!(
                f,
                "frame {frame} carries a Modality LUT Sequence; the linear rescale \
                 cannot stand in for an arbitrary table, so the run is refused rather \
                 than handed samples under the name of modality units"
            ),
            Self::TooLarge { bytes, limit } => write!(
                f,
                "the assembled volume would be {bytes} bytes, above the {limit} byte \
                 budget; raise max_volume_mb if the study really is this large"
            ),
        }
    }
}

impl std::error::Error for VolumeError {}

/// How far a direction cosine may stray from unit length or perpendicularity.
///
/// PS3.3 C.7.6.2.1.1 makes both properties normative ("shall be orthogonal",
/// "shall be normal"), so the bound only exists to absorb DS rounding: the six
/// values are decimal strings, and a value written to six decimals can be off
/// by 5e-7, which moves a squared length by 1e-6. 1e-4 leaves two orders for
/// that and is still three orders below the 0.5 of a genuinely sheared pair.
const ORTHOGONALITY_TOLERANCE: f64 = 1e-4;

/// The largest distance a slice centre may sit from the fitted line, in mm.
///
/// 1e-3 mm is a micron: three orders below the finest clinical voxel (0.05
/// mm) and above the residual that rounding three position components
/// independently can leave (half a unit of the third decimal, projected onto
/// the normal). A genuine sideways shift is 0.5 mm, 500x this bound.
const LATERAL_TOLERANCE_MM: f64 = 1e-3;

/// The largest deviation of a slice step from the mean, as a fraction.
///
/// The relative bound alone rejects a uniformly sampled stack whose positions
/// were rounded: a 0.3125 mm acquisition written to three decimals has steps
/// of 0.313 and 0.312 against a mean of 0.3125, a relative deviation of
/// 1.6e-3. The absolute allowance below is what keeps that admitted; a stack
/// whose steps genuinely differ (1, 1, 7, 1 mm against a mean of 2.5) misses
/// both bounds by two orders.
const STEP_RELATIVE_TOLERANCE: f64 = 1e-3;

/// The largest absolute deviation of a slice step, in mm, from DS rounding.
///
/// Half a unit in the last written decimal is the most a rounded position can
/// cost, and a single step involves two of them.
const STEP_ROUNDING_MM: f64 = 1e-3;

/// The origin and axes of a frame's image plane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaneGeometry {
    /// (0020,0032): the centre of the first transmitted voxel, in mm.
    pub position: [f64; 3],
    /// (0020,0037): row direction cosines, then column direction cosines.
    pub orientation: [f64; 6],
    /// (0028,0030): `[row spacing, column spacing]` in mm.
    pub spacing: [f64; 2],
}

/// Decode sample `n` of a frame to its STORED value.
///
/// Named so the callers that build one per frame do not each spell the
/// signature: the closure is the whole boundary between "bytes somewhere"
/// and this module, and a caller storing them in a `Vec<Box<dyn ...>>` should
/// not have to repeat the shape.
pub type Sampler<'a> = &'a dyn Fn(usize) -> Result<i32, String>;

/// One frame's contribution: where it sits, and its samples.
///
/// The samples are borrowed rather than decoded here so the caller can hand
/// over whatever it already holds (the fetched instance, a scratch buffer, a
/// file it just read) without this module knowing where they came from.
pub struct VolumeFrame<'a> {
    /// 1-based source index, which is what the returned order refers to.
    pub index: u32,
    /// The Image Plane the instance declared, or `None` when it declared
    /// none.
    ///
    /// Optional because the ABSENCE is the thing worth reporting: a frame
    /// with no plane cannot be placed, and a caller that filled the gap with
    /// a default would move that decision out of the one place that can say
    /// which attribute is missing. The manifest already carries the same
    /// three attributes as `Option`s, so this mirrors it rather than
    /// inventing a second convention.
    pub geometry: Option<PlaneGeometry>,
    /// Rows and columns, which must agree across the stack.
    pub rows: u32,
    pub cols: u32,
    /// The instance's linear Modality LUT, or `None` for the identity.
    pub rescale: Option<crate::pixels::Rescale>,
    /// (0028,3000) present: the SEQUENCE form, which is refused.
    pub modality_lut_sequence: bool,
    /// Decode sample `n` of this frame to its stored value.
    ///
    /// A closure rather than a buffer because the caller may hold the bytes
    /// in any of a dozen shapes, and because a frame that cannot be decoded
    /// reports that as a typed failure instead of a panic deep in a loop.
    pub sample: Sampler<'a>,
}

/// A stacked, rescaled volume and where it sits in the patient.
#[derive(Debug, Clone, PartialEq)]
pub struct Volume {
    /// `[z, rows, columns]`.
    pub shape: [usize; 3],
    /// f32 samples in `[z][row][column]` order, rescaled to modality units.
    pub samples: Vec<f32>,
    /// 4x4 affine mapping a `(column, row, slice)` index to RAS millimetres.
    pub affine_ras: [[f64; 4]; 4],
    /// The source frame index at each z rank, so a mask at rank k belongs to
    /// `ordered_indices[k]`.
    pub ordered_indices: Vec<u32>,
}

impl Volume {
    /// The number of samples the volume holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Write the handoff pair into `dir` and return the bytes written.
    ///
    /// Two files, no container format: `volume.raw` is the f32 samples and
    /// `volume.json` is everything a reader needs to place them. A NIfTI
    /// file would be one file instead of two, but it would also mean either
    /// a dependency or a hand-written header with its own endianness and
    /// scaling rules - a second format to get wrong, for no gain when the
    /// producer is a Python script reading with `numpy.fromfile`.
    ///
    /// The write is ordered raw-then-json so a reader that finds the JSON
    /// always finds the bytes it describes; a crash between the two leaves
    /// a raw file nothing points at, which the next run replaces wholesale.
    ///
    /// # Errors
    ///
    /// The directory cannot be created, or a file cannot be written. The
    /// samples are already f32, so the raw file is a direct copy of the
    /// in-memory array on a little-endian host and a byte swap elsewhere;
    /// see [`f32_le_bytes`].
    pub fn write_handoff(&self, dir: &std::path::Path) -> std::io::Result<u64> {
        std::fs::create_dir_all(dir)?;
        let mut raw = Vec::with_capacity(self.samples.len() * 4);
        for sample in &self.samples {
            raw.extend_from_slice(&f32_le_bytes(*sample));
        }
        std::fs::write(dir.join(VOLUME_RAW), &raw)?;
        std::fs::write(dir.join(VOLUME_JSON), self.handoff_json().as_bytes())?;
        Ok(raw.len() as u64)
    }

    /// The `volume.json` document.
    ///
    /// `frames` is the SOURCE index at each z rank, and `grid` is the
    /// declaration the returning mask is checked against. `affine_ras` is
    /// flattened row-major: sixteen numbers is what a consumer reads into a
    /// 4x4, and nesting arrays would make the producer's reshape depend on
    /// how this writer nests them.
    #[must_use]
    pub fn handoff_json(&self) -> String {
        let mut out = String::with_capacity(512);
        out.push_str("{\"shape\":[");
        for (n, extent) in self.shape.iter().enumerate() {
            if n > 0 {
                out.push(',');
            }
            out.push_str(&extent.to_string());
        }
        out.push(']');
        out.push_str(",\"affine_ras\":[");
        let mut first = true;
        for row in &self.affine_ras {
            for value in row {
                if !first {
                    out.push(',');
                }
                first = false;
                push_f64(&mut out, *value);
            }
        }
        out.push_str("],\"frames\":[");
        let mut first = true;
        for index in &self.ordered_indices {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str(&index.to_string());
        }
        out.push_str("],\"grid\":\"");
        out.push_str(GRID_SOURCE);
        out.push_str("\"}\n");
        out
    }
}

/// The raw sample file of the handoff pair.
pub const VOLUME_RAW: &str = "volume.raw";

/// The sidecar describing [`VOLUME_RAW`].
pub const VOLUME_JSON: &str = "volume.json";

/// The grid the volume is handed over on.
///
/// The source grid: the array is the study's own slices in the order the
/// positions put them, with no resampling. Every spatial preprocessing
/// transform a MONAI bundle applies is invertible and the bundle's own
/// inverse pass returns the mask here, so a resampled handoff would move
/// that work into Rust and make the inverse depend on which bundle ran.
pub const GRID_SOURCE: &str = "source";

/// An f32 as four little-endian bytes, without transmuting.
///
/// The handoff format states little-endian because that is what every
/// consumer on this side of the ABI reads by default; a host that is not
/// little-endian is detected from `to_le_bytes` rather than assumed, which
/// keeps the file identical on both and keeps the crate `forbid(unsafe)`.
fn f32_le_bytes(value: f32) -> [u8; 4] {
    value.to_le_bytes()
}

/// A finite f64 in the shortest form that round-trips, and `null` otherwise.
///
/// JSON has no spelling for NaN or infinity, and the consumers parse this
/// with a strict reader; writing a bare `NaN` would make the whole sidecar
/// unreadable. A non-finite value here means the affine is already broken,
/// so naming it as `null` lets the producer fail with the coordinate that
/// is missing rather than at the first parse token.
fn push_f64(out: &mut String, value: f64) {
    use std::fmt::Write as _;
    if value.is_finite() {
        let _ = write!(out, "{value:?}");
    } else {
        out.push_str("null");
    }
}

/// Assemble the stack into a model-ready volume.
///
/// # Errors
///
/// Every refusal in [`VolumeError`]. The geometry rules are PS3.3 C.7.6.2's
/// and the rescale rules are C.11.1's; a stack that does not satisfy them is
/// not made to fit by a default here.
pub fn assemble_volume(
    frames: &[VolumeFrame<'_>],
    max_volume_mb: u64,
) -> Result<Volume, VolumeError> {
    if frames.len() < 2 {
        return Err(VolumeError::NotAVolume(frames.len()));
    }
    let first = &frames[0];
    let first_plane = first.geometry.ok_or(VolumeError::MissingGeometry {
        frame: first.index,
        attribute: "Image Plane geometry",
    })?;
    // The reference for every comparison below. ONE axis for the whole stack:
    // `same_orientation` admits cosines that differ by up to its tolerance,
    // and projecting each position onto its OWN frame's normal lets those
    // differences accumulate along the series - a slowly rotating gantry then
    // measures a step that drifts from the true one, and both the spacing and
    // the affine would be built from the drift.
    let reference_axis = unit_normal(first_plane.orientation, first.index)?;

    let mut planned = Vec::with_capacity(frames.len());
    for frame in frames {
        let plane = frame.geometry.ok_or(VolumeError::MissingGeometry {
            frame: frame.index,
            attribute: "Image Plane geometry",
        })?;
        check_plane(frame.index, plane)?;
        if frame.rows != first.rows || frame.cols != first.cols {
            return Err(VolumeError::Samples {
                frame: frame.index,
                reason: format!(
                    "is {}x{}, frame {} is {}x{}; one volume has one in-plane extent",
                    frame.cols, frame.rows, first.index, first.cols, first.rows
                ),
            });
        }
        if frame.index != first.index {
            if plane
                .orientation
                .iter()
                .zip(&first_plane.orientation)
                .any(|(a, b)| (a - b).abs() > ORTHOGONALITY_TOLERANCE)
            {
                return Err(VolumeError::OrientationMismatch { frame: frame.index });
            }
            if (plane.spacing[0] - first_plane.spacing[0]).abs() > 1e-6
                || (plane.spacing[1] - first_plane.spacing[1]).abs() > 1e-6
            {
                return Err(VolumeError::SpacingMismatch { frame: frame.index });
            }
        }
        let along: f64 = (0..3).map(|c| reference_axis[c] * plane.position[c]).sum();
        planned.push((along, frame, plane));
    }

    planned.sort_by(|a, b| a.0.total_cmp(&b.0));

    let steps: Vec<f64> = planned
        .windows(2)
        .map(|pair| pair[1].0 - pair[0].0)
        .collect();
    let spacing_z = steps.iter().sum::<f64>() / steps.len() as f64;
    if spacing_z <= 1e-9 {
        return Err(VolumeError::NotAdvancing);
    }
    // Two series interleaved along z leave steps that alternate between two
    // very different values, and a repeated position is the degenerate case:
    // both are refused here because geometry alone cannot separate them.
    if planned.len() > 2 && steps.iter().any(|step| *step <= 1e-9) {
        return Err(VolumeError::NotAdvancing);
    }
    let smallest = steps.iter().copied().fold(f64::INFINITY, f64::min);
    let largest = steps.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let allow = (STEP_RELATIVE_TOLERANCE * spacing_z).max(STEP_ROUNDING_MM);
    if steps.iter().any(|step| (step - spacing_z).abs() > allow) {
        return Err(VolumeError::NonUniform { smallest, largest });
    }

    // Projection onto the normal loses any SIDEWAYS displacement: a stack
    // shifted in x or y keeps every projection and the affine then drops the
    // shift. Each position must therefore lie on the line the plan fits.
    let origin = planned[0].2.position;
    for (rank, (_, frame, plane)) in planned.iter().enumerate() {
        let mut offset = [0.0f64; 3];
        for (c, item) in offset.iter_mut().enumerate() {
            *item = plane.position[c] - (origin[c] + rank as f64 * spacing_z * reference_axis[c]);
        }
        // Only the PERPENDICULAR part counts. The along-axis part is the
        // slice's own rank times the step, and DS rounding moves it by half a
        // micron while the slice still sits exactly on the line; the step
        // check above is the axial gate.
        let along: f64 = (0..3).map(|c| offset[c] * reference_axis[c]).sum();
        let residual = (0..3)
            .map(|c| (offset[c] - along * reference_axis[c]).abs())
            .fold(0.0f64, f64::max);
        if residual > LATERAL_TOLERANCE_MM {
            return Err(VolumeError::OffAxis {
                frame: frame.index,
                distance_mm: residual,
            });
        }
    }

    // The budget is checked BEFORE anything is allocated: a declared extent
    // that cannot be honoured must fail without reserving it first.
    let expected = planned.len() as u64 * u64::from(first.rows) * u64::from(first.cols);
    let bytes = expected.checked_mul(4).ok_or(VolumeError::TooLarge {
        bytes: u64::MAX,
        limit: max_volume_mb.saturating_mul(1024 * 1024),
    })?;
    let limit = max_volume_mb.saturating_mul(1024 * 1024);
    if bytes > limit {
        return Err(VolumeError::TooLarge { bytes, limit });
    }

    let per_frame = usize::try_from(u64::from(first.rows) * u64::from(first.cols))
        .map_err(|_| VolumeError::TooLarge { bytes, limit })?;
    let mut samples = Vec::with_capacity(expected as usize);
    let mut ordered_indices = Vec::with_capacity(planned.len());
    for (_, frame, _) in &planned {
        let (slope, intercept) = rescale_of(frame)?;
        for n in 0..per_frame {
            let stored = (frame.sample)(n).map_err(|reason| VolumeError::Samples {
                frame: frame.index,
                reason,
            })?;
            samples.push((slope * f64::from(stored) + intercept) as f32);
        }
        ordered_indices.push(frame.index);
    }

    let affine_ras = ras_affine(
        origin,
        first_plane.orientation,
        first_plane.spacing,
        spacing_z,
        reference_axis,
    );
    Ok(Volume {
        shape: [planned.len(), first.rows as usize, first.cols as usize],
        samples,
        affine_ras,
        ordered_indices,
    })
}

/// The linear Modality LUT to apply, or the identity.
///
/// PS3.3 C.11.1 makes an absent pair the IDENTITY transformation, and Table
/// C.11-1b makes Slope 1C when the intercept is present - so "both absent" is
/// the only state that passes samples through unchanged. Half a pair is a
/// truncated source, and the sequence form is a table the linear form cannot
/// stand in for.
fn rescale_of(frame: &VolumeFrame<'_>) -> Result<(f64, f64), VolumeError> {
    if frame.modality_lut_sequence {
        return Err(VolumeError::ModalityLutSequence { frame: frame.index });
    }
    match &frame.rescale {
        None => Ok((1.0, 0.0)),
        Some(rescale) => {
            if !rescale.slope.is_finite() {
                return Err(VolumeError::IncompleteRescale {
                    frame: frame.index,
                    missing: "a finite rescale_slope",
                });
            }
            if !rescale.intercept.is_finite() {
                return Err(VolumeError::IncompleteRescale {
                    frame: frame.index,
                    missing: "a finite rescale_intercept",
                });
            }
            Ok((rescale.slope, rescale.intercept))
        }
    }
}

/// Validate one frame's plane: unit, orthogonal cosines and positive spacing.
fn check_plane(index: u32, plane: PlaneGeometry) -> Result<(), VolumeError> {
    let orientation = plane.orientation;
    let row = [orientation[0], orientation[1], orientation[2]];
    let column = [orientation[3], orientation[4], orientation[5]];
    // The check is on the COSINES, before the cross product: a sheared pair
    // still has a well-defined normal, and normalising it hides the defect.
    let row_length = dot(row, row).sqrt();
    let column_length = dot(column, column).sqrt();
    if (row_length - 1.0).abs() > ORTHOGONALITY_TOLERANCE {
        return Err(VolumeError::Orientation {
            frame: index,
            reason: OrientationFault::RowNotUnit,
        });
    }
    if (column_length - 1.0).abs() > ORTHOGONALITY_TOLERANCE {
        return Err(VolumeError::Orientation {
            frame: index,
            reason: OrientationFault::ColumnNotUnit,
        });
    }
    if dot(row, column).abs() > ORTHOGONALITY_TOLERANCE {
        return Err(VolumeError::Orientation {
            frame: index,
            reason: OrientationFault::NotOrthogonal,
        });
    }
    // PS3.3 10.7.1.1: a physical DISTANCE between pixel centres. Negative is
    // not a direction (the orientation carries that), and zero collapses the
    // axis so every voxel in it maps to one point.
    if plane.spacing[0] <= 0.0 || plane.spacing[1] <= 0.0 {
        return Err(VolumeError::PixelSpacing { frame: index });
    }
    Ok(())
}

/// The unit slice normal: the cross product of the row and column cosines.
///
/// Equation C.7.6.2.1-1 and the right-handedness statement of C.7.6.2.1.1
/// make the slice direction the cross product of the two in-plane axes. It is
/// unit exactly when they are orthonormal, which `check_plane` has already
/// established; the division is what keeps the projection exact when they are
/// only near-exact.
fn unit_normal(orientation: [f64; 6], frame: u32) -> Result<[f64; 3], VolumeError> {
    let row = [orientation[0], orientation[1], orientation[2]];
    let column = [orientation[3], orientation[4], orientation[5]];
    let normal = [
        row[1] * column[2] - row[2] * column[1],
        row[2] * column[0] - row[0] * column[2],
        row[0] * column[1] - row[1] * column[0],
    ];
    let length = dot(normal, normal).sqrt();
    if length == 0.0 {
        return Err(VolumeError::Orientation {
            frame,
            reason: OrientationFault::NotOrthogonal,
        });
    }
    Ok([normal[0] / length, normal[1] / length, normal[2] / length])
}

/// The 4x4 affine mapping an array index to a patient point, in RAS.
///
/// The columns follow the ARRAY's axes: column 0 is the slice normal at the
/// measured step, column 1 the COLUMN direction cosine at the column spacing
/// (the row index advancing), column 2 the ROW cosine at the row spacing.
/// Putting the normal anywhere but column 0 shears the volume one way per
/// slice.
///
/// The build is in LPS - the patient coordinate system C.7.6.2.1.1 defines -
/// and the conversion to RAS negates the two COORDINATE rows that carry x and
/// y. The data is never reordered: a row of the affine is a point's coordinate,
/// not a slice's place in the array.
fn ras_affine(
    position: [f64; 3],
    orientation: [f64; 6],
    spacing: [f64; 2],
    spacing_z: f64,
    axis: [f64; 3],
) -> [[f64; 4]; 4] {
    let row = [orientation[0], orientation[1], orientation[2]];
    let column = [orientation[3], orientation[4], orientation[5]];
    let mut lps = [[0.0f64; 4]; 4];
    for c in 0..3 {
        lps[c][0] = axis[c] * spacing_z;
        lps[c][1] = column[c] * spacing[0];
        lps[c][2] = row[c] * spacing[1];
        lps[c][3] = position[c];
    }
    lps[3] = [0.0, 0.0, 0.0, 1.0];
    // diag(-1, -1, 1, 1) @ lps.
    for entry in lps[0].iter_mut() {
        *entry = -*entry;
    }
    for entry in lps[1].iter_mut() {
        *entry = -*entry;
    }
    lps
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
