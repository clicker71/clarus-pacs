// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! The volume handoff: rescale, geometry order and the RAS affine.
//!
//! These are the three things every 3-D producer used to work out for
//! itself. Each test here pins one rule of the standard at the place where
//! the rule is applied - PS3.3 C.11.1 for the Modality LUT, C.7.6.2 for the
//! Image Plane and its order - so a regression names the clause it broke.
//!
//! The parity tests compare against the values the Python producer computed
//! on the same fixtures, because the migration's whole claim is that moving
//! the semantics to Rust changes nothing about the numbers a bundle sees.

use clinfer::abi::volume::{
    DEFAULT_MAX_VOLUME_MB, PlaneGeometry, Volume, VolumeError, VolumeFrame, assemble_volume,
};
use clinfer::pixels::Rescale;

/// The per-frame samplers the builder borrows, one per fixture frame.
type Samplers = Vec<Box<dyn Fn(usize) -> Result<i32, String>>>;

// -- Fixtures ----------------------------------------------------------

/// An axial plane: rows to +x, columns to +y, slices to +z in LPS.
const AXIAL: [f64; 6] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0];

/// The spacing the fixture study declares, `[row, column]`.
const SPACING: [f64; 2] = [0.8, 0.8];

/// One slice of a stack: samples plus the geometry it declares.
struct Slice {
    position: [f64; 3],
    rows: u32,
    cols: u32,
    samples: Vec<i32>,
    orientation: [f64; 6],
    spacing: [f64; 2],
    rescale: Option<Rescale>,
    modality_lut_sequence: bool,
}

fn slice(z: f64, samples: &[i32]) -> Slice {
    Slice {
        position: [0.0, 0.0, z],
        rows: 2,
        cols: 2,
        samples: samples.to_vec(),
        orientation: AXIAL,
        spacing: SPACING,
        rescale: None,
        modality_lut_sequence: false,
    }
}

/// Assemble a described stack, numbering the frames from 1 in the order
/// given (which is deliberately not the z order in some tests).
fn build(slices: &[Slice], max_volume_mb: u64) -> Result<Volume, VolumeError> {
    let closures: Samplers = slices
        .iter()
        .map(|entry| {
            let samples = entry.samples.clone();
            let index = 0u32;
            let _ = index;
            Box::new(move |n: usize| {
                samples
                    .get(n)
                    .copied()
                    .ok_or_else(|| format!("sample {n} is outside the frame"))
            }) as Box<dyn Fn(usize) -> Result<i32, String>>
        })
        .collect();
    let frames: Vec<VolumeFrame<'_>> = slices
        .iter()
        .zip(&closures)
        .enumerate()
        .map(|(n, (entry, sample))| VolumeFrame {
            index: n as u32 + 1,
            geometry: Some(PlaneGeometry {
                position: entry.position,
                orientation: entry.orientation,
                spacing: entry.spacing,
            }),
            rows: entry.rows,
            cols: entry.cols,
            rescale: entry.rescale.clone(),
            modality_lut_sequence: entry.modality_lut_sequence,
            sample: sample.as_ref(),
        })
        .collect();
    assemble_volume(&frames, max_volume_mb)
}

fn rescale(slope: f64, intercept: f64) -> Option<Rescale> {
    Some(Rescale {
        slope,
        intercept,
        units: None,
    })
}

// -- The Modality LUT (PS3.3 C.11.1) -----------------------------------

#[test]
fn the_rescale_maps_stored_zero_to_the_intercept() {
    // A CT stores air as 0 and calls it -1024 HU. If the mask's volume
    // arrives as stored samples, every threshold a model applies is off by
    // the intercept - on this source, by a whole window.
    let mut a = slice(0.0, &[0, 0, 0, 0]);
    a.rescale = rescale(1.0, -1024.0);
    let mut b = slice(2.5, &[0, 0, 0, 0]);
    b.rescale = rescale(1.0, -1024.0);
    let volume = build(&[a, b], DEFAULT_MAX_VOLUME_MB).expect("assembles");
    assert_eq!(volume.samples[0], -1024.0_f32);
    assert_eq!(volume.samples[7], -1024.0_f32);
}

#[test]
fn a_slope_other_than_one_is_applied() {
    // A slope of one makes the multiply invisible, so the intercept test
    // above cannot tell "m*SV + b" from "SV + b". This one can: a legacy
    // CT stores 12-bit data with slope 4 / intercept -1024, and reading it
    // as stored samples would compress every window by a factor of four.
    let mut a = slice(0.0, &[0, 1023, 1023, 0]);
    a.rescale = rescale(4.0, -1024.0);
    let mut b = slice(2.5, &[0, 1023, 1023, 0]);
    b.rescale = rescale(4.0, -1024.0);
    let volume = build(&[a, b], DEFAULT_MAX_VOLUME_MB).expect("assembles");
    assert_eq!(volume.samples[0], -1024.0_f32, "stored 0");
    assert_eq!(volume.samples[1], 3068.0_f32, "stored 1023 at slope 4");
}

#[test]
fn the_rescale_control_value_is_exact() {
    // The control for the test above: stored 1024 under the same LUT is
    // 0 HU. Pinning both ends is what shows the slope is applied rather
    // than the intercept alone.
    let mut a = slice(0.0, &[1024, 1024, 1024, 1024]);
    a.rescale = rescale(1.0, -1024.0);
    let mut b = slice(2.5, &[1024, 1024, 1024, 1024]);
    b.rescale = rescale(1.0, -1024.0);
    let volume = build(&[a, b], DEFAULT_MAX_VOLUME_MB).expect("assembles");
    assert_eq!(volume.samples[0], 0.0_f32);
}

#[test]
fn an_absent_pair_is_the_identity() {
    // PS3.3 C.11.1: no Modality LUT means the stored values ARE modality
    // values. Treating an absence as slope 1 / intercept 0 is the same
    // arithmetic, but it must not become a refusal.
    let volume = build(
        &[slice(0.0, &[7, 7, 7, 7]), slice(2.5, &[9, 9, 9, 9])],
        1024,
    )
    .expect("assembles");
    assert_eq!(volume.samples[0], 7.0_f32);
    assert_eq!(volume.samples[4], 9.0_f32);
}

#[test]
fn half_a_modality_lut_is_refused() {
    // PS3.3 Table C.11-1b makes Rescale Slope 1C: present only alongside an
    // intercept. Half a pair is a truncated source, and guessing the missing
    // half would pass stored samples off as modality units.
    let mut a = slice(0.0, &[0, 0, 0, 0]);
    a.rescale = rescale(1.0, 0.0);
    let mut b = slice(2.5, &[0, 0, 0, 0]);
    b.rescale = rescale(1.0, 0.0);
    // The reader that fills `Rescale` already refuses half a pair, so the
    // state is built here by clearing the slope marker's place: a
    // non-finite slope is what an uninitialised member looks like.
    b.rescale = Some(Rescale {
        slope: f64::NAN,
        intercept: 0.0,
        units: None,
    });
    let error = build(&[a, b], 1024).expect_err("a non-finite slope is refused");
    assert!(
        matches!(error, VolumeError::IncompleteRescale { frame: 2, .. }),
        "{error:?}"
    );
}

#[test]
fn a_modality_lut_sequence_is_refused() {
    // A table cannot be approximated by the linear form, and silently
    // applying the identity would hand a model the wrong units.
    let mut a = slice(0.0, &[0, 0, 0, 0]);
    a.modality_lut_sequence = true;
    let error =
        build(&[a, slice(2.5, &[0, 0, 0, 0])], 1024).expect_err("the sequence form is refused");
    assert!(
        matches!(error, VolumeError::ModalityLutSequence { frame: 1 }),
        "{error:?}"
    );
}

// -- The order the frames are stacked in -------------------------------

#[test]
fn slices_are_stacked_by_position_not_by_arrival() {
    // (0020,0032) is the only place the slice order exists; the instance
    // order is a fetch artefact. Handing a model its slices backwards
    // mirrors every segmentation the model produces.
    let volume = build(
        &[
            slice(10.5, &[1, 1, 1, 1]),
            slice(13.0, &[3, 3, 3, 3]),
            slice(8.0, &[2, 2, 2, 2]),
        ],
        1024,
    )
    .expect("assembles");
    assert_eq!(volume.shape, [3, 2, 2]);
    assert_eq!(volume.ordered_indices, vec![3, 1, 2]);
    assert_eq!(volume.samples[0], 2.0_f32, "z rank 0 is the 8.0 slice");
    assert_eq!(volume.samples[4], 1.0_f32, "z rank 1 is the 10.5 slice");
    assert_eq!(volume.samples[8], 3.0_f32, "z rank 2 is the 13.0 slice");
}

#[test]
fn a_non_uniform_step_is_refused() {
    // The Python producer refused this and so must the port: a resampled
    // grid would move every voxel off its own slice, and a model has no way
    // to know its volume was stretched.
    let error = build(
        &[
            slice(0.0, &[0, 0, 0, 0]),
            slice(1.0, &[0, 0, 0, 0]),
            slice(8.0, &[0, 0, 0, 0]),
        ],
        1024,
    )
    .expect_err("a 1 mm step after a 1 mm step does not make 2.5");
    assert!(matches!(error, VolumeError::NonUniform { .. }), "{error:?}");
}

#[test]
fn a_repeated_position_is_refused() {
    let error = build(
        &[
            slice(0.0, &[0, 0, 0, 0]),
            slice(0.0, &[0, 0, 0, 0]),
            slice(2.5, &[0, 0, 0, 0]),
        ],
        1024,
    )
    .expect_err("two slices at one position do not advance");
    assert!(matches!(error, VolumeError::NotAdvancing), "{error:?}");
}

#[test]
fn a_shifted_slice_is_refused() {
    // Projection onto the normal LOSES a sideways shift, so without the
    // lateral residual the affine would place the slice where it is not.
    let mut shifted = slice(2.5, &[0, 0, 0, 0]);
    shifted.position = [0.5, 0.0, 2.5];
    let error = build(&[slice(0.0, &[0, 0, 0, 0]), shifted], 1024)
        .expect_err("half a millimetre sideways is not one stack");
    assert!(matches!(error, VolumeError::OffAxis { .. }), "{error:?}");
}

#[test]
fn a_gantry_tilt_is_refused() {
    // Directions that differ across the stack mean two planes, not one
    // volume; concatenating them puts voxels at positions the source never
    // claimed.
    let mut tilted = slice(2.5, &[0, 0, 0, 0]);
    let angle = 0.2_f64;
    tilted.orientation = [1.0, 0.0, 0.0, 0.0, angle.cos(), angle.sin()];
    let error = build(&[slice(0.0, &[0, 0, 0, 0]), tilted], 1024)
        .expect_err("a tilted plane is a different plane");
    assert!(
        matches!(error, VolumeError::OrientationMismatch { .. }),
        "{error:?}"
    );
}

#[test]
fn a_zero_pixel_spacing_is_refused() {
    // PS3.3 10.7.1.1 defines spacing as a distance between pixel centres;
    // zero collapses the axis and every voxel in it maps to one point.
    let mut collapsed = slice(0.0, &[0, 0, 0, 0]);
    collapsed.spacing = [0.0, 0.8];
    let error = build(&[collapsed, slice(2.5, &[0, 0, 0, 0])], 1024)
        .expect_err("a zero spacing is not a distance");
    assert!(
        matches!(error, VolumeError::PixelSpacing { frame: 1 }),
        "{error:?}"
    );
}

#[test]
fn non_orthogonal_cosines_are_refused() {
    // PS3.3 C.7.6.2.1.1: "The row and column direction cosine vectors shall
    // be orthogonal". A sheared pair still has a normal, so normalising it
    // would hide the defect the clause forbids.
    // A column cosine of (0.5, 0.8660254, 0) is a UNIT vector at 60 degrees
    // to the row cosine: the only broken constraint is the right angle, so
    // the refusal can be pinned to the clause that requires it.
    let mut sheared = slice(0.0, &[0, 0, 0, 0]);
    sheared.orientation = [1.0, 0.0, 0.0, 0.5, 0.866_025_4, 0.0];
    let error = build(&[sheared, slice(2.5, &[0, 0, 0, 0])], 1024)
        .expect_err("a sheared pair is not an image plane");
    assert!(
        matches!(
            error,
            VolumeError::Orientation {
                reason: clinfer::abi::volume::OrientationFault::NotOrthogonal,
                ..
            }
        ),
        "{error:?}"
    );
}

#[test]
fn a_single_frame_is_not_a_volume() {
    let error = build(&[slice(0.0, &[0, 0, 0, 0])], 1024).expect_err("one slice is not a stack");
    assert!(matches!(error, VolumeError::NotAVolume(1)), "{error:?}");
}

// -- The affine (PS3.3 C.7.6.2) ----------------------------------------

#[test]
fn an_axial_stack_maps_to_ras_by_negating_x_and_y() {
    // The fixture is LPS: rows to +x (left), columns to +y (posterior),
    // slices to +z (head). RAS x points right and y points anterior, so the
    // first two coordinate rows change sign and the third does not.
    let mut a = slice(0.0, &[0, 0, 0, 0]);
    a.position = [1.0, 2.0, 3.0];
    let mut b = slice(2.5, &[0, 0, 0, 0]);
    b.position = [1.0, 2.0, 5.5];
    let volume = build(&[a, b], 1024).expect("assembles");
    let affine = volume.affine_ras;
    // Column 0 is the slice direction, column 1 the column cosine at the
    // row spacing, column 2 the row cosine at the column spacing. Swapping
    // the last two shears the volume one way per slice.
    assert_eq!([affine[0][0], affine[1][0], affine[2][0]], [0.0, 0.0, 2.5]);
    assert_eq!([affine[0][1], affine[1][1], affine[2][1]], [0.0, -0.8, 0.0]);
    assert_eq!([affine[0][2], affine[1][2], affine[2][2]], [-0.8, 0.0, 0.0]);
    assert_eq!(
        [affine[0][3], affine[1][3], affine[2][3]],
        [-1.0, -2.0, 3.0]
    );
    assert_eq!(affine[3], [0.0, 0.0, 0.0, 1.0]);
}

#[test]
fn a_position_rounded_to_six_decimals_stays_finite() {
    // Direction cosines and positions are DS values: six significant
    // decimals is the usual write. The affine must carry that rounding and
    // not turn it into a NaN through a zero-length normal.
    let mut a = slice(0.0, &[0, 0, 0, 0]);
    a.position = [0.123456, -0.654321, 1.234567];
    a.orientation = [0.999999, 0.000001, 0.000000, 0.000001, 0.999999, 0.000000];
    let mut b = slice(2.5, &[0, 0, 0, 0]);
    b.position = [0.123456, -0.654321, 3.734567];
    b.orientation = a.orientation;
    let volume = build(&[a, b], 1024).expect("a rounded plane is still a plane");
    for row in &volume.affine_ras {
        for value in row {
            assert!(value.is_finite(), "the affine carries a non-finite value");
        }
    }
}

// -- The budget -------------------------------------------------------

#[test]
fn a_volume_above_the_budget_is_refused_before_it_is_allocated() {
    // The extent comes from the FETCHED headers, so an unbounded allocation
    // driven by them is a denial of service with no upper bound. A build that
    // read every sample and THEN checked the budget would still pass the
    // typed refusal, so the samplers count their calls and the test asserts
    // none fired: the refusal is before any byte is read.
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let samplers: Samplers = (0..2)
        .map(|_| {
            let calls = std::sync::Arc::clone(&calls);
            Box::new(move |_: usize| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(0)
            }) as Box<dyn Fn(usize) -> Result<i32, String>>
        })
        .collect();
    let mut frames: Vec<VolumeFrame<'_>> = Vec::new();
    for (position, z) in [0.0f64, 2.5].iter().enumerate() {
        let sample = samplers[position].as_ref();
        frames.push(VolumeFrame {
            index: position as u32 + 1,
            geometry: Some(PlaneGeometry {
                position: [0.0, 0.0, *z],
                orientation: AXIAL,
                spacing: SPACING,
            }),
            rows: 2,
            cols: 2,
            rescale: None,
            modality_lut_sequence: false,
            sample,
        });
    }
    let error = assemble_volume(&frames, 0).expect_err("no budget admits nothing");
    assert!(matches!(error, VolumeError::TooLarge { .. }), "{error:?}");
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the budget is checked before any sample is read"
    );
}

#[test]
fn a_volume_within_the_budget_passes() {
    // The control for the refusal above: 2 frames x 2 x 2 x 4 bytes is 32
    // bytes, and one megabyte admits it.
    let volume =
        build(&[slice(0.0, &[0, 0, 0, 0]), slice(2.5, &[0, 0, 0, 0])], 1).expect("assembles");
    assert_eq!(volume.len(), 8);
}

// -- The handoff pair -------------------------------------------------

#[test]
fn the_handoff_names_the_source_grid_and_the_frame_order() {
    // The producer reads `frames` to know which source image each mask
    // plane belongs to, and `grid` to declare what it returned. Rust
    // verifies the declaration rather than assuming it.
    let volume = build(
        &[slice(10.5, &[1, 1, 1, 1]), slice(8.0, &[2, 2, 2, 2])],
        1024,
    )
    .expect("assembles");
    let json = volume.handoff_json();
    assert!(json.contains("\"shape\":[2,2,2]"), "{json}");
    assert!(json.contains("\"frames\":[2,1]"), "{json}");
    assert!(json.contains("\"grid\":\"source\""), "{json}");
    assert!(json.contains("\"affine_ras\":["), "{json}");
}

// -- The configuration keys -------------------------------------------

/// Load a config whose one model carries `runtime`, and return the runtime.
fn runtime_of(runtime: &str) -> Result<clinfer::models::schema::Runtime, clinfer::conf::ConfError> {
    let dir = std::env::temp_dir().join(format!(
        "clinfer-volume-conf-{}-{}",
        std::process::id(),
        unique()
    ));
    let models = dir.join("models");
    std::fs::create_dir_all(&models).expect("models directory");
    std::fs::write(models.join("script.py"), b"#!/usr/bin/env python3\n").expect("script");
    let model = format!(
        "enabled: true\n\
         output_capabilities:\n  sop_classes:\n    - 1.2.840.10008.5.1.4.1.1.66.4\n\
         runtime:\n  script: ./script.py\n{runtime}\
         outputs:\n  - kind: seg\n    profile_version: 1\n"
    );
    std::fs::write(models.join("m.yaml"), model).expect("model");
    let conf = dir.join("clinfer.conf");
    std::fs::write(
        &conf,
        "server:\n  base_url: \"http://127.0.0.1:8024/dicomweb\"\n  identity_user: \"clinfer\"\n\
         engine:\n  cache_dir: \"./cache\"\n",
    )
    .expect("config");
    let result = clinfer::conf::load(&conf).map(|parsed| {
        parsed.models[0]
            .runtime
            .clone()
            .expect("the model declares a runtime")
    });
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn unique() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[test]
fn an_absent_input_key_is_the_frame_contract() {
    // The frame contract is what every 2-D producer reads, so a model file
    // that says nothing keeps the shape it had.
    let runtime = runtime_of("").expect("parses");
    assert_eq!(runtime.input, clinfer::models::schema::Input::Frames);
}

#[test]
fn the_input_key_selects_the_volume_handoff() {
    let runtime = runtime_of("  input: volume\n").expect("parses");
    assert_eq!(runtime.input, clinfer::models::schema::Input::Volume);
    let runtime = runtime_of("  input: frames\n").expect("parses");
    assert_eq!(runtime.input, clinfer::models::schema::Input::Frames);
}

#[test]
fn the_max_volume_mb_spellings_agree() {
    // A bare integer, a quoted unsuffixed count and a suffixed count must
    // land on the same budget. The key's contract is MiB, so an unsuffixed
    // string is MiB exactly like an integer; only a `k`/`m` suffix switches
    // to bytes. Otherwise `"512"` silently re-means 512 BYTES, which rounds
    // to one MiB.
    let bare = runtime_of("  max_volume_mb: 512\n").expect("a bare count parses");
    let quoted = runtime_of("  max_volume_mb: \"512\"\n").expect("a quoted count parses");
    let suffixed = runtime_of("  max_volume_mb: \"512m\"\n").expect("a suffixed count parses");
    assert_eq!(bare.max_volume_mb, 512);
    assert_eq!(quoted.max_volume_mb, 512);
    assert_eq!(suffixed.max_volume_mb, 512);
}

#[test]
fn an_unknown_input_kind_is_refused_by_name() {
    // A third spelling would select one of the two handoffs by accident,
    // and the two differ in what the script is handed rather than in
    // degree.
    let error = runtime_of("  input: tensors\n").expect_err("a third kind is refused");
    assert!(
        error.to_string().contains("tensors") && error.to_string().contains("volume"),
        "{error}"
    );
}

#[test]
fn the_volume_budget_defaults_and_is_bounded() {
    let runtime = runtime_of("").expect("parses");
    assert_eq!(
        runtime.max_volume_mb,
        clinfer::abi::volume::DEFAULT_MAX_VOLUME_MB
    );
    let runtime = runtime_of("  max_volume_mb: 256\n").expect("parses");
    assert_eq!(runtime.max_volume_mb, 256);
    let error = runtime_of("  max_volume_mb: 0\n").expect_err("zero is not a budget");
    assert!(error.to_string().contains("max_volume_mb"), "{error}");
    let error =
        runtime_of("  max_volume_mb: 999999\n").expect_err("a value over the ceiling is a typo");
    assert!(error.to_string().contains("999999"), "{error}");
}

#[test]
fn volume_regression_rescales_each_slice_after_sorting_by_position() {
    // Per-slice rescale is applied AFTER sorting by position: a mixed stack
    // must rescale the slice it belongs to, not the rank it happens to fill.
    let mut high = slice(5.0, &[1, 2, 3, 4]);
    high.rescale = rescale(2.0, -10.0);
    let mut low = slice(2.5, &[-2, -1, 0, 1]);
    low.rescale = rescale(0.5, 100.0);

    let volume = build(&[high, low], DEFAULT_MAX_VOLUME_MB).expect("assembles");
    assert_eq!(volume.ordered_indices, [2, 1]);
    assert_eq!(
        volume.samples,
        [99.0, 99.5, 100.0, 100.5, -8.0, -6.0, -4.0, -2.0]
    );
}

#[test]
fn volume_regression_maps_anisotropic_sagittal_voxels_to_ras() {
    // This stack advances along patient x, while patient z stays constant.
    // Distinct pitches expose a row/column swap in the affine.
    let sagittal = |x| {
        let mut frame = slice(0.0, &[0; 4]);
        frame.position = [x, 20.0, 30.0];
        frame.orientation = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        frame.spacing = [0.5, 1.25];
        frame
    };
    let volume = build(&[sagittal(13.0), sagittal(10.0)], DEFAULT_MAX_VOLUME_MB)
        .expect("assembles a stack ordered along patient x");
    assert_eq!(volume.ordered_indices, [2, 1]);
    assert_eq!(
        volume.affine_ras,
        [
            [-3.0, 0.0, 0.0, -10.0],
            [0.0, 0.0, -1.25, -20.0],
            [0.0, 0.5, 0.0, 30.0],
            [0.0, 0.0, 0.0, 1.0],
        ],
    );
}

#[test]
fn volume_regression_reports_the_source_frame_when_a_sorted_slice_is_truncated() {
    // A truncated slice must name the SOURCE frame index, not the z rank the
    // sort assigned it.
    let high = slice(5.0, &[0; 4]);
    let low = slice(2.5, &[0; 3]);
    let error = build(&[high, low], DEFAULT_MAX_VOLUME_MB).expect_err("short second source frame");
    match error {
        VolumeError::Samples { frame: 2, reason } => {
            assert!(reason.contains("sample 3"), "{reason}");
        }
        other => panic!("expected a sample error for source frame 2, got {other:?}"),
    }
}

#[test]
fn an_extent_that_overflows_the_size_chain_is_refused_as_too_large() {
    // u32::MAX rows and columns: the single-line product wrapped in release
    // and panicked in debug before the budget check. The refusal must be a
    // typed TooLarge, never a panic.
    let mut a = slice(0.0, &[]);
    a.rows = u32::MAX;
    a.cols = u32::MAX;
    let mut b = slice(2.5, &[]);
    b.rows = u32::MAX;
    b.cols = u32::MAX;
    let error = build(&[a, b], 1024).expect_err("the extent overflows");
    assert!(matches!(error, VolumeError::TooLarge { .. }), "{error:?}");
}

#[test]
fn volume_regression_allows_exactly_one_mebibyte_and_refuses_the_next_larger_grid() {
    // The exact 1_048_576 / 1_050_624 bytes pin the TooLarge budget check:
    // the refusal must report BOTH the byte count and the limit, which is the
    // reporting the overflow fix above established.
    let stack = |columns| {
        let mut a = slice(0.0, &vec![0; (256 * columns) as usize]);
        a.rows = 256;
        a.cols = columns;
        let mut b = slice(2.5, &a.samples);
        b.rows = a.rows;
        b.cols = a.cols;
        [a, b]
    };
    let volume = build(&stack(512), 1).expect("exactly meets the configured limit");
    assert_eq!(volume.len() * size_of::<f32>(), 1_048_576);
    let error = build(&stack(513), 1).expect_err("the larger grid exceeds the limit");
    assert!(
        matches!(
            error,
            VolumeError::TooLarge {
                bytes: 1_050_624,
                limit: 1_048_576
            }
        ),
        "{error:?}"
    );
}

#[test]
fn a_spacing_that_overflows_to_infinity_is_refused() {
    // Two FINITE positions whose gap (2e308) overflows to infinity: the mean
    // spacing becomes non-finite, and every tolerance comparison below is
    // false for it - the affine would then carry NaN. Refused before those
    // checks.
    let a = slice(-1e308, &[0, 0, 0, 0]);
    let b = slice(1e308, &[0, 0, 0, 0]);
    let error = build(&[a, b], 1024).expect_err("the gap overflows to infinity");
    assert!(matches!(error, VolumeError::NonFiniteSpacing), "{error:?}");
}

#[test]
fn a_cumulative_axial_drift_is_refused() {
    // 250 gaps of 1.0008 then 250 of 0.9992: each gap is within the per-step
    // tolerance of the mean 1.0, so the step check admits it, but the drift
    // accumulates to 0.2 mm at rank 250 while the affine places that rank at
    // 250.0. The axial component is what the lateral check excludes.
    let mut slices = Vec::new();
    let mut z = 0.0;
    for _ in 0..250 {
        slices.push(slice(z, &[0, 0, 0, 0]));
        z += 1.0008;
    }
    for _ in 0..250 {
        slices.push(slice(z, &[0, 0, 0, 0]));
        z += 0.9992;
    }
    let error = build(&slices, 1024).expect_err("the drift accumulates");
    assert!(matches!(error, VolumeError::AxialDrift { .. }), "{error:?}");
}

#[test]
fn a_rounded_uniform_stack_is_not_axial_drift() {
    // Positions written to three decimals round independently, so the drift
    // from the fitted line stays under one unit and does not grow with rank;
    // the per-step and drift checks must both admit it.
    let positions: Vec<f64> = (0..8)
        .map(|n| (n as f64 * 0.3125 * 1000.0).round() / 1000.0)
        .collect();
    let slices: Vec<Slice> = positions.iter().map(|z| slice(*z, &[0, 0, 0, 0])).collect();
    let volume = build(&slices, 1024).expect("a uniformly rounded stack assembles");
    assert_eq!(volume.shape, [8, 2, 2]);
}

#[test]
fn a_rounded_uniform_oblique_stack_is_not_axial_drift() {
    // A normal off the axes projects a per-coordinate rounding error onto the
    // normal: with this 45-degree normal, 0.001 mm of per-coordinate error
    // reads as ~0.00127 mm along the axis, which a fixed 0.001 mm axial bound
    // refuses. The bound must scale with the normal's L1 norm, or a uniformly
    // sampled oblique stack that is merely rounded is rejected as drift.
    let oblique: [f64; 6] = [
        0.0,
        0.0,
        1.0,
        std::f64::consts::FRAC_1_SQRT_2,
        -std::f64::consts::FRAC_1_SQRT_2,
        0.0,
    ];
    let mut slices = Vec::new();
    for k in 0..=10 {
        let mut entry = slice(0.0, &[0; 4]);
        entry.orientation = oblique;
        entry.position = if k == 0 {
            [0.0, 0.0, 0.0]
        } else {
            [k as f64 + 0.001, k as f64 + 0.001, 0.0]
        };
        slices.push(entry);
    }
    let volume = build(&slices, 1024).expect("a rounded oblique stack assembles");
    assert_eq!(volume.shape, [11, 2, 2]);
}

#[test]
fn a_rounded_uniform_oblique_stack_passes_the_step_check() {
    // A normal of (1,1,1)/sqrt(3) projects each coordinate's rounding onto
    // the axis threefold. The rounded steps alternate around 0.1 mm and the
    // worst deviates ~0.0013 mm from the mean - over a flat 0.001 mm absolute
    // step allowance, which is what the old step check used. The allowance
    // must scale with the normal's L1 norm (sqrt(3) here), or a uniformly
    // sampled oblique stack that is merely rounded is refused as non-uniform.
    let oblique: [f64; 6] = [
        std::f64::consts::FRAC_1_SQRT_2,
        -std::f64::consts::FRAC_1_SQRT_2,
        0.0,
        1.0 / 6.0_f64.sqrt(),
        1.0 / 6.0_f64.sqrt(),
        -(2.0 / 3.0_f64).sqrt(),
    ];
    let mut slices = Vec::new();
    for k in 0..=20 {
        let coordinate = (k as f64 * 0.1 / 3.0_f64.sqrt() * 1000.0).round() / 1000.0;
        let mut entry = slice(0.0, &[0; 4]);
        entry.orientation = oblique;
        entry.position = [coordinate, coordinate, coordinate];
        slices.push(entry);
    }
    let volume = build(&slices, 1024).expect("a rounded oblique stack assembles");
    assert_eq!(volume.shape, [21, 2, 2]);
}

#[test]
fn a_rescaled_sample_that_does_not_fit_f32_is_refused() {
    // slope 1e39 on a stored 1 is 1e39, which saturates to infinity in the
    // f32 handoff; one infinity poisons every statistic downstream.
    let mut a = slice(0.0, &[1, 1, 1, 1]);
    a.rescale = rescale(1e39, 0.0);
    let mut b = slice(2.5, &[1, 1, 1, 1]);
    b.rescale = rescale(1e39, 0.0);
    let error = build(&[a, b], 1024).expect_err("the rescaled value overflows f32");
    match error {
        VolumeError::Unrepresentable {
            frame: 1, sample, ..
        } => {
            assert_eq!(sample, 0, "the failure names the first stored sample");
        }
        other => panic!("expected an unrepresentable sample, got {other:?}"),
    }
}

#[test]
fn the_raw_handoff_is_a_byte_exact_copy_of_the_samples() {
    // The handoff streams the f32 samples through a bounded writer rather
    // than a second full buffer; the bytes on disk must be exactly the
    // little-endian samples in array order, or a consumer reads a volume
    // that is not the one the affine places.
    let volume = build(
        &[slice(0.0, &[1, -2, 3, -4]), slice(2.5, &[5, -6, 7, -8])],
        1024,
    )
    .expect("assembles");
    let dir = std::env::temp_dir().join(format!(
        "clinfer-volume-handoff-{}-{}",
        std::process::id(),
        unique()
    ));
    let bytes_written = volume.write_handoff(&dir).expect("writes");
    let raw = std::fs::read(dir.join("volume.raw")).expect("reads back");
    let mut expected = Vec::new();
    for sample in &volume.samples {
        expected.extend_from_slice(&sample.to_le_bytes());
    }
    assert_eq!(bytes_written, expected.len() as u64);
    assert_eq!(raw, expected);
    assert!(dir.join("volume.json").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_handoff_refuses_a_directory_that_already_holds_a_descriptor() {
    // The pair is one generation: a reader keying on `volume.json` would
    // pair new raw bytes with an old descriptor, and a same-sized volume
    // passes a length check while every voxel maps to the wrong frame.
    let first = build(
        &[slice(0.0, &[1, 1, 1, 1]), slice(2.5, &[1, 1, 1, 1])],
        1024,
    )
    .expect("assembles");
    // A second volume on the SAME grid but different samples: the refused
    // write must not have replaced `volume.raw` before noticing the
    // descriptor, which is the half a same-sized volume would mask.
    let second = build(
        &[slice(0.0, &[7, 8, 9, 10]), slice(2.5, &[11, 12, 13, 14])],
        1024,
    )
    .expect("assembles");
    let dir = std::env::temp_dir().join(format!(
        "clinfer-handoff-once-{}-{}",
        std::process::id(),
        unique()
    ));
    first.write_handoff(&dir).expect("the first write succeeds");
    let raw_before = std::fs::read(dir.join("volume.raw")).expect("the first raw pair");
    let json_before = std::fs::read_to_string(dir.join("volume.json")).expect("the descriptor");
    let error = second
        .write_handoff(&dir)
        .expect_err("a second write is refused");
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::AlreadyExists,
        "the descriptor is published once, not overwritten: {error}"
    );
    assert_eq!(
        std::fs::read(dir.join("volume.raw")).expect("the raw pair"),
        raw_before,
        "the refused write left the first handoff's raw bytes untouched"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("volume.json")).expect("the descriptor"),
        json_before,
        "the refused write left the first handoff's descriptor untouched"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_handoff_leaves_no_temp_files_behind() {
    // The raw and descriptor are written to temp names and renamed, so a
    // successful publication leaves only the pair, and a reader that finds
    // `volume.json` always finds the raw bytes it describes.
    let volume = build(
        &[slice(0.0, &[1, -2, 3, -4]), slice(2.5, &[5, -6, 7, -8])],
        1024,
    )
    .expect("assembles");
    let dir = std::env::temp_dir().join(format!(
        "clinfer-handoff-clean-{}-{}",
        std::process::id(),
        unique()
    ));
    volume.write_handoff(&dir).expect("writes");
    let leftovers: Vec<String> = std::fs::read_dir(&dir)
        .expect("reads the directory")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp files left behind: {leftovers:?}"
    );
    assert!(dir.join("volume.raw").exists());
    assert!(dir.join("volume.json").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_zero_extent_is_refused_at_the_public_entry() {
    // PS3.5 8.1: an image's extent is positive. Two planes of zero rows
    // both pass the extent-equality check and would assemble an empty
    // [2, 0, 2] buffer with no sample ever read.
    let mut a = slice(0.0, &[]);
    a.rows = 0;
    let mut b = slice(2.5, &[]);
    b.rows = 0;
    let error = build(&[a, b], 1024).expect_err("zero rows is not a volume");
    assert!(
        matches!(error, VolumeError::ZeroExtent { frame: 1 }),
        "{error:?}"
    );
}

#[test]
fn a_duplicate_source_index_is_refused() {
    // Two planes at different z positions both claim source index 1; the
    // handoff maps each mask plane back by that index, so a duplicate
    // would attach two masks to one image. Out-of-order UNIQUE indices
    // stay valid (the sort re-derives the order).
    let samplers: Samplers = (0..2)
        .map(|_| Box::new(|_: usize| Ok(0)) as Box<dyn Fn(usize) -> Result<i32, String>>)
        .collect();
    let mut frames: Vec<VolumeFrame<'_>> = Vec::new();
    for (position, z) in [0.0f64, 2.5].iter().enumerate() {
        let sample = samplers[position].as_ref();
        frames.push(VolumeFrame {
            index: 1,
            geometry: Some(PlaneGeometry {
                position: [0.0, 0.0, *z],
                orientation: AXIAL,
                spacing: SPACING,
            }),
            rows: 2,
            cols: 2,
            rescale: None,
            modality_lut_sequence: false,
            sample,
        });
    }
    let error = assemble_volume(&frames, 1024).expect_err("a duplicate index is refused");
    assert!(
        matches!(error, VolumeError::DuplicateIndex { frame: 1 }),
        "{error:?}"
    );
}

#[test]
fn a_non_finite_plane_component_is_refused() {
    // NaN passes every comparison guard (NaN <= 0.0 is false, and the
    // unit/orthogonality checks are |x - 1| > tolerance, also false), so a
    // NaN spacing would otherwise reach the cross product and become a null
    // affine entry. Refused by name before the reference normal is built.
    let mut bad = slice(0.0, &[0, 0, 0, 0]);
    bad.spacing = [f64::NAN, 0.8];
    let error =
        build(&[bad, slice(2.5, &[0, 0, 0, 0])], 1024).expect_err("a NaN spacing is not a plane");
    assert!(
        matches!(error, VolumeError::NonFiniteGeometry { frame: 1 }),
        "{error:?}"
    );

    let mut bad_position = slice(0.0, &[0, 0, 0, 0]);
    bad_position.position = [f64::INFINITY, 0.0, 0.0];
    let error = build(&[bad_position, slice(2.5, &[0, 0, 0, 0])], 1024)
        .expect_err("an infinite position is not a plane");
    assert!(
        matches!(error, VolumeError::NonFiniteGeometry { frame: 1 }),
        "{error:?}"
    );
}
