//! The TotalSegmentator producer: a synthetic mini-run against a stub engine.
//!
//! What this covers, and why it needs its own file rather than a case in
//! `abi_seam.rs`: the producer's job is not the spawn contract but the TWO
//! RESULT BLOCKS it derives from one inference pass, and the geometry it had
//! to read out of the manifest to get there. So the tests here
//!
//!   1. build a workdir whose frames DECLARE geometry (the newly published
//!      manifest fields) and check the producer uses it;
//!   2. run the real script against a stub engine that stands in for
//!      TotalSegmentator's CLI, returning a multilabel volume of a known
//!      shape and a run report of a known class map;
//!   3. read the result back through clinfer's own schema parser, which is
//!      the reader that decides whether the producer speaks the contract.
//!
//! The stub is a Python package named `totalsegmentator` planted beside the
//! producer script, so `-m totalsegmentator.bin.TotalSegmentator` resolves to
//! it. That keeps the producer's argument vector VERBATIM: nothing about the
//! real command line is stubbed out, only the program at the end of it.
//!
//! The planted package also shadows a real installation, which is deliberate:
//! these tests must never spend minutes running a real model on a real CT.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use clinfer::abi::external::{self, Outcome, Processor};
use clinfer::abi::schema::DEFAULT_MAX_RESULT_BYTES;
use clinfer::abi::volume::{DEFAULT_MAX_VOLUME_MB, PlaneGeometry, VolumeFrame, assemble_volume};
use clinfer::abi::workdir::{self, Frame};
use clinfer::receiver::Counters;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// The per-frame samplers the volume builder borrows, one per fixture frame.
type Samplers = Vec<Box<dyn Fn(usize) -> Result<i32, String>>>;

/// The side of the fixture's frames, in pixels.
///
/// 32 rather than a token 8: the contour discipline drops components below
/// `MIN_AREA_PX` (100 px, lifted from `RTSTRUCT-contours.py`), so on a
/// smaller grid every blob is dust and the rtstruct block comes out empty -
/// which would make "the contours are traced" untestable rather than true.
const SIDE: u64 = 32;

/// How many frames the fixture writes.
const FRAMES: usize = 4;

/// A directory that removes itself, so a failed assertion leaves nothing.
struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let unique = format!(
            "clinfer-totalseg-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(unique);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("scratch directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An interpreter that can ACTUALLY run the producer, or `None`.
///
/// Not the same question as "is there a python". The producer needs numpy,
/// nibabel and cv2, and the seam clears the child's environment down to PATH
/// and PYTHONUNBUFFERED - so an interpreter whose packages live in a user
/// site-packages reached through PYTHONPATH or PYTHONUSERBASE will import
/// them under an ordinary shell and FAIL under the seam. Checking with
/// `python --version` would therefore skip the test on a machine where it
/// cannot pass and, worse, RUN it on a machine where it cannot pass either.
///
/// The check imports the three modules with an environment as bare as the
/// seam's, so only an interpreter that genuinely carries them counts. A site
/// venv - the documented deployment - passes.
///
/// `CLINFER_TEST_PYTHON` names the interpreter explicitly, which is what a
/// real deployment should set: the site's venv is the intended value, and
/// guessing between `python` and `python3` is a convenience for a developer
/// box rather than a deployment rule.
fn producer_interpreter() -> Option<String> {
    if let Some(explicit) = std::env::var_os("CLINFER_TEST_PYTHON") {
        let path = PathBuf::from(explicit);
        if carries_producer_deps(&path) {
            return Some(path.display().to_string());
        }
        eprintln!(
            "CLINFER_TEST_PYTHON={} cannot import numpy, nibabel and cv2 with the \
             seam's cleared environment",
            path.display()
        );
        return None;
    }

    // A venv is the deployment shape, so it is tried before the system
    // interpreter: on Windows that is `.venv/Scripts/python.exe`, elsewhere
    // `.venv/bin/python`.
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") {
        let root = Path::new(&manifest);
        for relative in [
            ".venv/Scripts/python.exe",
            ".venv/bin/python",
            "tmp/totalseg_venv/Scripts/python.exe",
            "tmp/totalseg_venv/bin/python",
        ] {
            candidates.push(root.join(relative));
            // The crate sits one level down from the workspace root.
            candidates.push(root.join("..").join(relative));
        }
    }
    for name in ["python", "python3"] {
        candidates.push(PathBuf::from(name));
    }

    for candidate in candidates {
        if carries_producer_deps(&candidate) {
            return Some(candidate.display().to_string());
        }
    }
    None
}

/// Whether this interpreter imports the producer's dependencies as the seam
/// would see them.
fn carries_producer_deps(interpreter: &Path) -> bool {
    Command::new(interpreter)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("PYTHONUNBUFFERED", "1")
        .arg("-c")
        .arg("import numpy, nibabel, cv2")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

macro_rules! require_python {
    () => {
        match producer_interpreter() {
            Some(found) => found,
            None => {
                eprintln!(
                    "skipping: no interpreter here imports numpy, nibabel and cv2 with \
                     the seam's cleared environment (a site venv does; a bare CI \
                     interpreter whose packages arrive via PYTHONPATH does not, \
                     because the seam does not pass PYTHONPATH on and should not). \
                     Set CLINFER_TEST_PYTHON to the site's venv python to run this."
                );
                return;
            }
        }
    };
}
/// A CT workdir whose frames declare the geometry and whose volume handoff is
/// written beside them.
///
/// The handoff is what the producer reads now: clinfer assembles the volume
/// and writes `volume.json` + `volume.raw`, and the producer consumes exactly
/// those two files. The frames and the manifest stay for the seam's own side;
/// the producer no longer opens either except the manifest's CT check.
///
/// The frames are 32x32 rather than a token 8x8 because the contour
/// discipline drops components below `MIN_AREA_PX` (100 px, lifted from
/// `RTSTRUCT-contours.py`). On a smaller grid every blob is under the
/// threshold and the rtstruct block would come out empty - which would make
/// "the contours are traced" untestable rather than true.
fn ct_workdir(parent: &Path, modalities: &[&str]) -> workdir::Workdir {
    // 16 bits per sample, so two bytes each.
    let pixel = vec![0u8; (SIDE * SIDE * 2) as usize];
    let owned: Vec<Vec<u8>> = (0..FRAMES).map(|_| pixel.clone()).collect();
    let uids = ["1.2.3.1", "1.2.3.2", "1.2.3.3", "1.2.3.4"];
    let frames: Vec<Frame<'_>> = owned
        .iter()
        .enumerate()
        .map(|(at, bytes)| Frame {
            sop_uid: uids[at],
            bytes: bytes.as_slice(),
            width: SIDE as u32,
            height: SIDE as u32,
            bits: 16,
            bits_stored: 16,
            signed: false,
            photometric: "MONOCHROME2",
            pixel_spacing: Some([0.5, 0.5]),
            slice_spacing: Some(12.0),
            position: Some([-12.4, -102.0, at as f64 * 12.0]),
            orientation: Some([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]),
            rescale: None,
            modality_lut_sequence: false,
        })
        .collect();

    let built = workdir::build(
        parent,
        "ct-study",
        clinfer::abi::StudyContext {
            uid: "1.2.840.113857.2209.1".to_string(),
            description: Some("JAW CT".to_string()),
            modalities: modalities.iter().map(|m| (*m).to_string()).collect(),
            body_part: Some("MANDIBLE".to_string()),
        },
        &frames,
        "0.3.0-alpha",
        1,
    )
    .expect("workdir");
    write_volume_handoff(&built, &frames);
    built
}

/// Write the volume handoff into `built` the way clinfer assembles it.
///
/// The test workdir is built with `workdir::build`, which writes only the
/// frames and the manifest; the handoff pair is written by the worker when a
/// model declares `input: volume`, so the test reproduces that step with the
/// crate's own `assemble_volume` + `write_handoff` rather than a hand-rolled
/// copy of the affine arithmetic. That keeps the producer reading exactly the
/// document Rust writes, and keeps the affine honest.
fn write_volume_handoff(built: &workdir::Workdir, frames: &[Frame<'_>]) {
    let samplers: Samplers = frames
        .iter()
        .map(|frame| {
            let bytes = frame.bytes.to_vec();
            let element = (frame.bits / 8) as usize;
            Box::new(move |n: usize| {
                let start = n * element;
                let raw = bytes
                    .get(start..start + element)
                    .ok_or_else(|| format!("sample {n} is outside the frame"))?;
                let stored = match element {
                    2 => i32::from(u16::from_le_bytes([raw[0], raw[1]])),
                    1 => i32::from(raw[0]),
                    other => return Err(format!("unsupported sample width {other} bytes")),
                };
                Ok(stored)
            }) as Box<dyn Fn(usize) -> Result<i32, String>>
        })
        .collect();
    let volume_frames: Vec<VolumeFrame<'_>> = frames
        .iter()
        .zip(&samplers)
        .enumerate()
        .map(|(n, (frame, sample))| VolumeFrame {
            index: n as u32 + 1,
            geometry: Some(PlaneGeometry {
                position: frame.position.expect("the fixture declares a position"),
                orientation: frame
                    .orientation
                    .expect("the fixture declares an orientation"),
                spacing: frame.pixel_spacing.expect("the fixture declares spacing"),
            }),
            rows: frame.height,
            cols: frame.width,
            rescale: frame.rescale.clone(),
            modality_lut_sequence: frame.modality_lut_sequence,
            sample: sample.as_ref(),
        })
        .collect();
    let volume =
        assemble_volume(&volume_frames, DEFAULT_MAX_VOLUME_MB).expect("the fixture assembles");
    volume
        .write_handoff(&built.path)
        .expect("the handoff is written");
}

/// A stub for TotalSegmentator's CLI module.
///
/// It parses the producer's own argument vector, writes a multilabel nifti on
/// the input grid, and writes the run report whose `classes` map is the ONLY
/// source of organ ids.
///
/// The mask layout is fixed and known: class 9 down the first column of every
/// frame, class 5 as a 3x3 block on frame 0 only, class 12 absent entirely -
/// so "the third organ has no contours" is an assertion about the produced
/// result rather than about the stub's mood.
///
/// The class map mirrors the REAL `craniofacial_structures` task, which
/// carries all three organs the site declares. A map missing one would be a
/// different test (the producer refuses that case, which
/// `a_task_missing_a_declared_organ_is_refused` covers).
///
/// The class IDS are deliberately not the obvious 1/2/3: a producer that
/// hard-coded ids instead of reading this map would fail these tests.
const STUB_ENGINE: &str = r#"
import json, pathlib, sys

import nibabel as nib
import numpy as np

argv = sys.argv[1:]
options = {}
at = 0
takes_value = ("-i", "--input", "-o", "--output", "-ta", "--task",
               "-d", "--device", "--report")
while at < len(argv):
    token = argv[at]
    if token in takes_value:
        options[token] = argv[at + 1]
        at += 2
    elif token.startswith("-"):
        options[token] = True
        at += 1
    else:
        at += 1

source = nib.load(options["-i"])
volume = np.asanyarray(source.dataobj)
shape = volume.shape

# The affine's z column and the volume's value range are what the geometry
# tests read: the first says which slice spacing the producer trusted, the
# second says whether it read the pixels in the source's own signedness.
affine = np.asanyarray(source.affine)
sys.stderr.write("STUB_AFFINE_Z=%r\n" % float(affine[2, 2]))
sys.stderr.write("STUB_VOXEL_MIN=%d\n" % int(volume.min()))
sys.stderr.write("STUB_VOXEL_MAX=%d\n" % int(volume.max()))

classes = {"5": "mandible", "9": "teeth_lower", "12": "skull",
           "7": "teeth_upper"}

predicted = np.zeros(shape, dtype=np.uint8)
# The volume is handed over on the source grid, [z][row][col]: the teeth
# band runs down the first columns of every slice, and the mandible is an
# in-plane 12x12 patch on the first slice.
predicted[:, :, 0:8] = 9
predicted[0, 10:22, 10:22] = 5

# The CLI's own flags, echoed for the assertions about the command line.
sys.stderr.write("STUB_CLASSES=%s\n" % json.dumps(classes, sort_keys=True))
sys.stderr.write("STUB_INPUT_SHAPE=%s\n" % json.dumps(list(shape)))
sys.stderr.write("STUB_TASK=%s\n" % options.get("-ta"))
sys.stderr.write("STUB_ML=%s\n" % ("--ml" in options))
sys.stderr.write("STUB_DEVICE=%s\n" % options.get("-d"))
sys.stderr.write("STUB_FAST=%s\n" % ("--fast" in options))

nib.save(nib.Nifti1Image(predicted, source.affine), options["-o"])
pathlib.Path(options["--report"]).write_text(json.dumps({
    "task": options.get("-ta"),
    "classes": classes,
    "totalsegmentator_version": "2.18.0-stub",
    "device": options.get("-d", "cpu"),
    "output_files": {"segmentation": options["-o"]},
}))
"#;

/// A checking engine: it refuses any input that is not the source-grid RAS
/// handoff, with the slice stack on the FIRST axis. clinfer hands the volume
/// over on the source grid with a RAS affine, and the producer must pass that
/// pair through unchanged - a producer that still reoriented to the old LAS
/// layout would hand over a different grid and be refused here. The stub is
/// the wire pin for that contract.
const STUB_ENGINE_RAS_CHECK: &str = r#"
import json
import pathlib
import sys

import nibabel as nib
import numpy as np

argv = sys.argv[1:]
opts = {}
takes = ("-i", "-o", "-ta", "-d", "--report")
at = 0
while at < len(argv):
    token = argv[at]
    if token in takes:
        opts[token] = argv[at + 1]
        at += 2
    else:
        at += 1

img = nib.load(opts["-i"])
codes = tuple(nib.orientations.aff2axcodes(img.affine))
sys.stderr.write("STUB_AXCODES=%s\n" % (codes,))
shape = np.asanyarray(img.dataobj).shape
sys.stderr.write("STUB_SHAPE=%s\n" % (shape,))
# The axial fixture's RAS affine maps (slice, row, col) to (S, P, L): the
# first axis is the slice (Superior), then the row (Posterior), then the
# column (Left). Anything else is a reorientation the producer must not do.
if codes != ("S", "P", "L"):
    sys.stderr.write("STUB_REFUSED: not the source-grid RAS layout\n")
    sys.exit(3)
if len(shape) != 3 or shape[0] != 4 or shape[1] != shape[2]:
    sys.stderr.write("STUB_REFUSED: the slices are not on the first axis\n")
    sys.exit(3)

# The producer's only input is the workdir handoff (../volume.json +
# ../volume.raw, because the engine's cwd is the workdir's run subdirectory).
# It must hand BOTH the affine and the voxels through unchanged: an origin
# shift leaves the axis codes alone, and a transpose leaves an all-zero
# fixture alone - so both are compared against the handoff.
handoff = json.loads(pathlib.Path("../volume.json").read_text(encoding="utf-8"))
expected_affine = handoff["affine_ras"]
got_affine = np.asanyarray(img.affine).reshape(-1).tolist()
affine_ok = all(abs(g - e) < 1e-3 for g, e in zip(got_affine, expected_affine))
sys.stderr.write("STUB_AFFINE_MATCH=%s\n" % (affine_ok,))
expected_volume = np.frombuffer(
    pathlib.Path("../volume.raw").read_bytes(), dtype="<f4"
).reshape(handoff["shape"])
volume = np.asanyarray(img.dataobj)
# Every voxel is compared, not a six-index sample: a transpose or an axis
# swap moves values the sampled indices happen not to cover, and a full
# compare is what proves the handoff was passed through unchanged.
voxels_ok = volume.shape == expected_volume.shape and np.allclose(
    volume, expected_volume, atol=1e-6
)
sys.stderr.write("STUB_VOXELS_MATCH=%s\n" % (voxels_ok,))
if not (affine_ok and voxels_ok):
    sys.stderr.write("STUB_REFUSED: the handoff was altered\n")
    sys.exit(3)

classes = {"5": "mandible", "9": "teeth_lower", "12": "skull", "7": "teeth_upper"}
predicted = np.zeros(shape, dtype=np.uint8)
predicted[:, :, 0:8] = 9
predicted[0, 10:22, 10:22] = 5
nib.save(nib.Nifti1Image(predicted, img.affine), opts["-o"])
pathlib.Path(opts["--report"]).write_text(json.dumps({
    "task": opts.get("-ta"),
    "classes": classes,
    "totalsegmentator_version": "2.18.0-ras-stub",
    "device": opts.get("-d", "cpu"),
    "output_files": {"segmentation": opts["-o"]},
}))
"#;

/// Plant the stub package beside the producer and return the script's path.
///
/// The seam clears the child's environment down to PATH and
/// PYTHONUNBUFFERED, so `PYTHONPATH` cannot be injected from here. Python
/// puts the SCRIPT's own directory on `sys.path`, so a `totalsegmentator`
/// package sitting next to `RTSTRUCT-CT-totalseg.py` is what resolves the `-m`.
///
/// This also SHADOWS a real installed TotalSegmentator, which is the point:
/// a real 0.5 mm run on a real CT would take minutes and prove nothing about
/// the result blocks.
/// Stage the crate's shared parameter reader into the scratch directory.
///
/// The producer imports it by name, and an interpreter resolves that import
/// against the SCRIPT's own directory, so a producer staged alone could not
/// reach the reader it uses.
fn stage_reader(scratch: &Scratch) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("abi")
        .join("params.py");
    let body = std::fs::read_to_string(&source).expect("the shared parameter reader");
    std::fs::write(scratch.path().join("params.py"), body).expect("staged reader");
}

fn staged_producer(scratch: &Scratch, body: &str) -> PathBuf {
    let package = scratch.path().join("totalsegmentator");
    std::fs::create_dir_all(package.join("bin")).expect("package");
    std::fs::write(package.join("__init__.py"), b"").expect("init");
    std::fs::write(package.join("bin").join("__init__.py"), b"").expect("init");
    std::fs::write(package.join("bin").join("TotalSegmentator.py"), STUB_ENGINE)
        .expect("stub engine");
    stage_reader(scratch);

    let script = scratch.path().join("RTSTRUCT-CT-totalseg.py");
    std::fs::write(&script, body).expect("stage producer");
    script
}

/// The producer's real body, staged beside the stub.
fn real_producer(scratch: &Scratch) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("abi")
        .join("RTSTRUCT-CT-totalseg.py");
    let body = std::fs::read_to_string(&source).expect("the producer script");
    staged_producer(scratch, &body)
}

/// Like `staged_producer`, but the engine planted beside the producer is
/// the caller's own body rather than the permissive one. Stages the real
/// producer DIRECTLY: going through `real_producer` would call
/// `staged_producer` back and overwrite the custom engine.
fn staged_producer_with_engine(scratch: &Scratch, engine_body: &str) -> PathBuf {
    let package = scratch.path().join("totalsegmentator");
    std::fs::create_dir_all(package.join("bin")).expect("package");
    std::fs::write(package.join("__init__.py"), b"").expect("init");
    std::fs::write(package.join("bin").join("__init__.py"), b"").expect("init");
    std::fs::write(package.join("bin").join("TotalSegmentator.py"), engine_body)
        .expect("stub engine");
    stage_reader(scratch);
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("abi")
        .join("RTSTRUCT-CT-totalseg.py");
    let body = std::fs::read_to_string(&source).expect("the producer script");
    let script = scratch.path().join("RTSTRUCT-CT-totalseg.py");
    std::fs::write(&script, body).expect("stage producer");
    script
}

fn processor(interpreter: &str, script: &Path) -> Processor {
    Processor {
        id: "totalseg".to_string(),
        interpreter: PathBuf::from(interpreter),
        script: script.to_path_buf(),
        // The producer spawns the engine itself, so the seam's timeout has to
        // cover that child too. 120 s is far more than the stub needs and far
        // less than a real run, which is what this test is NOT about.
        timeout_secs: 120,
        max_result_bytes: DEFAULT_MAX_RESULT_BYTES,
    }
}

fn counters() -> Counters {
    Counters::default()
}

/// One producer run's report plus the stderr the seam handed the callback.
///
/// The report is the seam's verdict; the stderr is the CHILD's own voice.
/// The engine stub echoes what it parsed there, so a test that wants to know
/// which affine or dtype the producer actually chose has to read that, not
/// the report - a report says "success" and nothing about the volume it
/// produced.
struct RunAndStderr {
    report: external::RunReport,
    stderr: String,
}

impl RunAndStderr {
    /// The seam's verdict.
    fn outcome(&self) -> &Outcome {
        &self.report.outcome
    }

    /// The parsed result, taken by value: a `ResultFile` is not `Copy` and
    /// a test that needs it is the last reader.
    fn take_result(&mut self) -> clinfer::abi::schema::ResultFile {
        self.report.result.take().expect("a parsed result")
    }

    /// Why the run ended as it did, for the log.
    fn diagnosis(&self) -> Option<String> {
        self.report.diagnosis()
    }

    /// A value the child echoed on its stderr.
    ///
    /// This is the CHILD's voice rather than the seam's verdict: the stub
    /// reports the affine and the voxel range it was handed, which is what
    /// proves the producer chose them rather than merely accepting them.
    fn echoed(&self, prefix: &str) -> String {
        let line = self
            .stderr
            .lines()
            .find(|line| line.contains(prefix))
            .unwrap_or_else(|| panic!("the stub must echo {prefix}: {}", self.stderr));
        line.split_once(prefix)
            .expect("the prefix is present")
            .1
            .trim()
            .to_string()
    }
}

fn run_producer(interpreter: &str, script: &Path, built: &workdir::Workdir) -> RunAndStderr {
    let mut captured = String::new();
    let report = external::run(
        &processor(interpreter, script),
        &built.path,
        &counters(),
        &mut external::ChildMetrics::new(&counters(), "totalseg-test"),
        |line| {
            // The seam hands every stderr line here. Echoing it is what makes
            // a failure diagnosable from the test log alone: the producer's
            // own message names the missing dependency, the bad task, or the
            // malformed manifest, and without this the log would say only
            // "exit 1".
            eprintln!("[producer] {line}");
            captured.push_str(line);
            captured.push('\n');
        },
    )
    .expect("the seam runs the producer");
    RunAndStderr {
        report,
        stderr: captured,
    }
}

#[test]
fn one_run_emits_an_rtstruct_block_and_no_seg_block() {
    let python = require_python!();

    let scratch = Scratch::new("rtstruct-only");
    let built = ct_workdir(&scratch.path().join("state"), &["CT"]);
    let script = real_producer(&scratch);

    let mut run = run_producer(&python, &script, &built);
    assert_eq!(
        *run.outcome(),
        Outcome::Success,
        "the producer must succeed: {:?}",
        run.diagnosis()
    );
    let result = run.take_result();

    // The producer block names the model and its version, which is what
    // makes a stored result reproducible.
    assert_eq!(result.producer.model.as_deref(), Some("TotalSegmentator"));
    assert_eq!(
        result.producer.model_version.as_deref(),
        Some("2.18.0-stub")
    );

    // -- no seg block ----------------------------------------------------
    //
    // The seg half was dropped after the 24.09 Weasis finding: a conformant,
    // geometrically correct SEG rendered as garbage in Weasis v4.7.2, and an
    // independently built reference object rendered identically, so the
    // defect is viewer-side. This producer now emits the rtstruct block
    // alone, which is what makes the whole SEG half a dead weight to drop.
    assert!(
        result.seg.is_none(),
        "the producer emits no seg block: the seg half was dropped"
    );

    // -- the rtstruct block ----------------------------------------------
    let rs = result.rtstruct.expect("an rtstruct block");
    assert_eq!(
        rs.rois.len(),
        2,
        "teeth_upper has no pixels anywhere in the stub's volume, so it is \
         dropped from rois"
    );
    assert_eq!(rs.rois[0].name, "MANDIBLE");
    assert_eq!(rs.rois[0].interpreted_type, "ORGAN");
    assert_eq!(rs.rois[0].generation_algorithm, "AUTOMATIC");
    // The mandible is a 12x12 block on frame 0 only, so exactly one contour.
    assert_eq!(rs.rois[0].contours.len(), 1);
    assert_eq!(rs.rois[0].contours[0].frame, 1);
    // The teeth column runs down every frame, so four contours.
    assert_eq!(rs.rois[1].name, "TEETH_LOWER");
    assert_eq!(rs.rois[1].contours.len(), 4);
    assert!(
        !rs.rois.iter().any(|roi| roi.name == "TEETH_UPPER"),
        "an organ with no contours anywhere is dropped from rois"
    );
}

#[test]
fn the_dropped_seg_half_leaves_no_files_in_the_workdir() {
    // The seg half was not only a result block: it also WROTE one
    // `seg-NNNN.raw` mask file per frame into the workdir. Dropping the
    // block without dropping the files would leave the worker's workdir
    // holding bytes nothing claims, and a later reader that globbed the
    // directory would find masks for a block that no longer exists.
    let python = require_python!();

    let scratch = Scratch::new("no-seg-files");
    let built = ct_workdir(&scratch.path().join("state"), &["CT"]);
    let script = real_producer(&scratch);

    let mut run = run_producer(&python, &script, &built);
    assert_eq!(*run.outcome(), Outcome::Success, "{:?}", run.diagnosis());
    let result = run.take_result();
    assert!(result.seg.is_none(), "no seg block");
    assert!(
        result.rtstruct.is_some(),
        "the rtstruct block is still there"
    );

    // The producer's own directory listing must carry no seg-*.raw file.
    let leftovers: Vec<String> = std::fs::read_dir(built.path)
        .expect("the workdir listing")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("seg-") && name.ends_with(".raw"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "the dropped seg half must leave no mask files behind: {leftovers:?}"
    );
}

#[test]
fn the_engine_is_invoked_with_the_task_multilabel_and_no_fast() {
    let python = require_python!();

    let scratch = Scratch::new("engine-argv");
    let built = ct_workdir(&scratch.path().join("state"), &["CT"]);
    let script = real_producer(&scratch);

    // The real producer swallows the engine's stderr, so the argv is checked
    // by running the SAME staged script under a wrapper that tees the stub's
    // output. A cheaper alternative - grepping the producer's source - would
    // assert the text rather than the call.
    //
    // The placeholders are positional and the `!r` conversion is Python's,
    // so the two languages' syntaxes do not have to agree.
    let probe = format!(
        r#"
import subprocess, sys

import importlib.util
spec = importlib.util.spec_from_file_location("totalseg_probe", {0})
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

real_run = subprocess.run
def spy(argv, **kwargs):
    sys.stderr.write("ENGINE_ARGV=%s\n" % " ".join(argv))
    return real_run(argv, **kwargs)

subprocess.run = spy
module.main({1})
"#,
        python_literal(&script.display().to_string()),
        python_literal(&built.path.display().to_string()),
    );
    let probe_path = scratch.path().join("probe.py");
    std::fs::write(&probe_path, probe).expect("probe");

    let output = Command::new(&python)
        .arg(&probe_path)
        .current_dir(&built.path)
        .output()
        .expect("the probe runs");
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "the probe failed: {text}\n{}",
        String::from_utf8_lossy(&output.stdout)
    );

    // The stub echoes what it parsed, so these are the flags the engine
    // actually received.
    assert!(text.contains("STUB_TASK=craniofacial_structures"), "{text}");
    assert!(text.contains("STUB_ML=True"), "--ml must be passed: {text}");
    assert!(
        text.contains("STUB_FAST=False"),
        "--fast must NOT be passed: the task refuses it: {text}"
    );
    assert!(
        text.contains("STUB_DEVICE=cpu"),
        "cpu is the default: {text}"
    );
    // And the input really was a nifti built from the four-frame handoff on
    // the source grid: 4 slices on the first axis, 32 rows, 32 columns.
    assert!(text.contains("STUB_INPUT_SHAPE=[4, 32, 32]"), "{text}");
    assert!(
        text.contains("ENGINE_ARGV=") && text.contains("totalsegmentator.bin.TotalSegmentator"),
        "the engine is reached with -m: {text}"
    );
}

#[test]
fn a_non_ct_study_is_refused_with_the_reason() {
    let python = require_python!();

    let scratch = Scratch::new("not-ct");
    // An MR study: the model reads Hounsfield units, so its output would be
    // confidently wrong rather than merely poor.
    let built = ct_workdir(&scratch.path().join("state"), &["MR"]);
    let script = real_producer(&scratch);

    let run = run_producer(&python, &script, &built);
    assert!(
        matches!(*run.outcome(), Outcome::ExitFailure(1)),
        "the producer must exit rather than emit a block: {:?}",
        *run.outcome()
    );
    // And it must not have written a result: a refused run that leaves a
    // result behind is worse than one that fails, because the caller would
    // store it.
    assert!(
        !built.path.join("result.json").exists(),
        "a refused run must leave no result"
    );
}

#[test]
fn a_workdir_without_a_volume_handoff_is_refused_rather_than_guessed() {
    let python = require_python!();

    let scratch = Scratch::new("no-handoff");
    let built = ct_workdir(&scratch.path().join("state"), &["CT"]);
    let script = real_producer(&scratch);

    // The geometry and the Modality LUT moved into clinfer, which writes the
    // handoff. A workdir without one means the model was not configured for
    // volume input, and the producer must STOP rather than fall back to the
    // frames: re-reading them here would be a second copy of rules that must
    // exist once.
    std::fs::remove_file(built.path.join("volume.json")).expect("remove the sidecar");
    std::fs::remove_file(built.path.join("volume.raw")).expect("remove the raw volume");

    let run = run_producer(&python, &script, &built);
    assert!(
        matches!(*run.outcome(), Outcome::ExitFailure(1)),
        "the producer must refuse rather than re-read the frames: {:?}",
        *run.outcome()
    );
    assert!(
        !built.path.join("result.json").exists(),
        "a refused run must leave no result"
    );
}

#[test]
fn a_frame_map_that_is_not_a_permutation_is_refused() {
    let python = require_python!();

    let scratch = Scratch::new("frames-not-a-run");
    let built = ct_workdir(&scratch.path().join("state"), &["CT"]);
    // A map that repeats frame 1 four times: every source image is one
    // contour's home, so a repeat loses three images. The old reader only
    // checked length and positivity, and [1,1,1,1] passed both.
    std::fs::write(
        built.path.join("volume.json"),
        "{\"shape\":[4,32,32],\"affine_ras\":[1,0,0,0,0,1,0,0,0,0,1,0,0,0,0,1],\
         \"frames\":[1,1,1,1],\"grid\":\"source\"}",
    )
    .expect("the crafted sidecar");
    let script = real_producer(&scratch);

    let run = run_producer(&python, &script, &built);
    assert!(
        matches!(*run.outcome(), Outcome::ExitFailure(1)),
        "the producer must refuse the repeated frame map: {:?}",
        *run.outcome()
    );
    assert!(
        run.stderr.contains("permutation"),
        "the reason names the map: {}",
        run.stderr
    );
    assert!(
        !built.path.join("result.json").exists(),
        "a refused run must leave no result"
    );
}

#[test]
fn a_non_finite_affine_component_is_refused() {
    let python = require_python!();

    let scratch = Scratch::new("affine-not-finite");
    let built = ct_workdir(&scratch.path().join("state"), &["CT"]);
    // The Rust writer spells a non-finite component as JSON `null`; reading
    // it with float() raised TypeError deep in the reshape instead of naming
    // the volume. The producer must refuse the document before converting.
    std::fs::write(
        built.path.join("volume.json"),
        "{\"shape\":[4,32,32],\"affine_ras\":[1,0,0,0,0,1,0,0,0,0,null,0,0,0,0,1],\
         \"frames\":[1,2,3,4],\"grid\":\"source\"}",
    )
    .expect("the crafted sidecar");
    let script = real_producer(&scratch);

    let run = run_producer(&python, &script, &built);
    assert!(
        matches!(*run.outcome(), Outcome::ExitFailure(1)),
        "the producer must refuse the non-finite affine: {:?}",
        *run.outcome()
    );
    assert!(
        run.stderr
            .contains("non-finite or non-numeric affine component"),
        "the reason is the producer's named affine refusal, not any line that merely mentions an affine: {}",
        run.stderr
    );
    assert!(
        !run.stderr.contains("Traceback"),
        "a refusal is not a crash: {}",
        run.stderr
    );
    assert!(
        !built.path.join("result.json").exists(),
        "a refused run must leave no result"
    );
}

/// A path as a Python string literal.
///
/// Windows paths contain backslashes, which are escape characters inside a
/// Python literal: `D:\temp\run` would become a tab and a newline. The
/// generated probe has to name real paths, so they are quoted here where the
/// escaping rule is explicit rather than assembled by hand.
fn python_literal(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

/// A stub whose class map is missing an organ the site declares.
///
/// The only difference from [`STUB_ENGINE`] is the missing `teeth_upper`: the
/// point is that the producer notices, not that the engine failed.
const STUB_ENGINE_MISSING_ORGAN: &str = r#"
import json, pathlib, sys

import nibabel as nib
import numpy as np

argv = sys.argv[1:]
options = {}
at = 0
takes_value = ("-i", "-o", "-ta", "-d", "--report")
while at < len(argv):
    token = argv[at]
    if token in takes_value:
        options[token] = argv[at + 1]
        at += 2
    else:
        at += 1

source = nib.load(options["-i"])
volume = np.asanyarray(source.dataobj)
predicted = np.zeros(volume.shape, dtype=np.uint8)
predicted[:, :, 0:1] = 9
predicted[0, 1:4, 1:4] = 5

# teeth_upper is absent, which is what the test is about.
classes = {"5": "mandible", "9": "teeth_lower", "12": "skull"}
nib.save(nib.Nifti1Image(predicted, source.affine), options["-o"])
pathlib.Path(options["--report"]).write_text(json.dumps({
    "task": options.get("-ta"),
    "classes": classes,
    "totalsegmentator_version": "2.18.0-stub",
}))
"#;

#[test]
fn a_task_missing_a_declared_organ_is_refused_rather_than_trimmed() {
    let python = require_python!();

    let scratch = Scratch::new("missing-organ");
    let built = ct_workdir(&scratch.path().join("state"), &["CT"]);
    // Stage a different stub body: same harness, one organ short.
    let package = scratch.path().join("totalsegmentator");
    std::fs::create_dir_all(package.join("bin")).expect("package");
    std::fs::write(package.join("__init__.py"), b"").expect("init");
    std::fs::write(package.join("bin").join("__init__.py"), b"").expect("init");
    std::fs::write(
        package.join("bin").join("TotalSegmentator.py"),
        STUB_ENGINE_MISSING_ORGAN,
    )
    .expect("stub");
    stage_reader(&scratch);
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("abi")
        .join("RTSTRUCT-CT-totalseg.py");
    let body = std::fs::read_to_string(&source).expect("the producer script");
    let script = scratch.path().join("RTSTRUCT-CT-totalseg.py");
    std::fs::write(&script, body).expect("stage producer");

    let run = run_producer(&python, &script, &built);
    assert!(
        matches!(*run.outcome(), Outcome::ExitFailure(1)),
        "a declared organ the task does not carry must stop the run, not be \
         trimmed from the result: {:?}",
        *run.outcome()
    );
    assert!(
        !built.path.join("result.json").exists(),
        "a refused run must leave no result: a segmentation with one segment \
         fewer than the site declared looks complete and is not"
    );
}

#[test]
fn a_successful_run_reports_no_diagnosis_and_the_engine_version() {
    let python = require_python!();

    let scratch = Scratch::new("no-stderr-noise");
    let built = ct_workdir(&scratch.path().join("state"), &["CT"]);
    let script = real_producer(&scratch);

    let mut run = run_producer(&python, &script, &built);
    assert_eq!(*run.outcome(), Outcome::Success, "{:?}", run.diagnosis());
    // A successful run has nothing to diagnose, so `diagnosis` is `None`.
    // This is the same call the worker logs, so a regression that started
    // reporting a fault on success would surface here first.
    assert!(
        run.diagnosis().is_none(),
        "a successful run has no diagnosis: {:?}",
        run.diagnosis()
    );
    assert!(
        run.report.cancel_reason().is_none(),
        "and nothing to cancel"
    );
    // The version is the visible proof that the run report was READ rather
    // than defaulted: a producer that never opened it could not know this.
    let result = run.take_result();
    assert_eq!(
        result.producer.model_version.as_deref(),
        Some("2.18.0-stub")
    );
}

#[test]
fn the_volume_handed_to_the_engine_is_the_ras_handoff_unchanged() {
    let python = require_python!();

    let scratch = Scratch::new("ras-orientation");
    let built = ct_workdir(&scratch.path().join("state"), &["CT"]);
    // The fixture frames are all-zero, which cannot see a transpose. Overwrite
    // the raw handoff with a pattern whose value depends on every axis, so a
    // producer that swapped or transposed voxels moves a distinct value and
    // the stub's voxel check catches it. The sidecar's shape and affine are
    // left as `assemble_volume` wrote them.
    let mut raw = Vec::with_capacity(FRAMES * SIDE as usize * SIDE as usize * 4);
    for z in 0..FRAMES {
        for row in 0..SIDE as usize {
            for col in 0..SIDE as usize {
                let value = (z * 10_000 + row * 100 + col) as f32;
                raw.extend_from_slice(&value.to_le_bytes());
            }
        }
    }
    std::fs::write(built.path.join("volume.raw"), raw).expect("a non-symmetric handoff");
    let script = staged_producer_with_engine(&scratch, STUB_ENGINE_RAS_CHECK);

    let run = run_producer(&python, &script, &built);
    assert_eq!(
        *run.outcome(),
        Outcome::Success,
        "the RAS-checking engine must accept the producer's volume: {:?}",
        run.diagnosis()
    );
    assert_eq!(run.echoed("STUB_AXCODES="), "('S', 'P', 'L')");
    assert_eq!(run.echoed("STUB_SHAPE="), "(4, 32, 32)");
    assert_eq!(
        run.echoed("STUB_AFFINE_MATCH="),
        "True",
        "the full affine, not just its axis codes, is passed through unchanged"
    );
    assert_eq!(
        run.echoed("STUB_VOXELS_MATCH="),
        "True",
        "the voxels at transpose-sensitive indices are passed through unchanged"
    );
}

/// An engine whose mask has ONE rectangular blob that is TALLER THAN WIDE in
/// rows, which is what makes the OpenCV (column, row) order observable.
///
/// Every other stub here paints a SQUARE patch (the 12x12 block, the 32-wide
/// column band), and a square is transpose-invariant: swapping column and row
/// maps the patch onto itself, so no coordinate assertion against a square can
/// fail. The 24.09 live finding was exactly that blind spot - both contour
/// producers emitted the OpenCV pair transposed and every test stayed green.
///
/// The blob is rows 4..15 by columns 20..30 (12 rows x 11 columns), which is
/// both asymmetric and well above MIN_AREA_PX.
const STUB_ENGINE_ASYMMETRIC: &str = r#"
import json
import pathlib
import sys

import nibabel as nib
import numpy as np

argv = sys.argv[1:]
opts = {}
takes = ("-i", "-o", "-ta", "-d", "--report")
at = 0
while at < len(argv):
    token = argv[at]
    if token in takes:
        opts[token] = argv[at + 1]
        at += 2
    else:
        at += 1

img = nib.load(opts["-i"])
shape = np.asanyarray(img.dataobj).shape
classes = {"5": "mandible", "9": "teeth_lower", "12": "skull", "7": "teeth_upper"}
predicted = np.zeros(shape, dtype=np.uint8)
# The nifti is the source grid [z][row][col] and the producer reads it back
# as-is, so this block of 12 rows by 11 columns lands as rows 4..15 by
# columns 20..30 in the array contours_of reads. It is ASYMMETRIC either way,
# which is the point: a square patch is transpose-invariant and would pass
# whatever the producer did with the pair.
predicted[:, 4:16, 20:31] = 5
nib.save(nib.Nifti1Image(predicted, img.affine), opts["-o"])
pathlib.Path(opts["--report"]).write_text(json.dumps({
    "task": opts.get("-ta"),
    "classes": classes,
    "totalsegmentator_version": "2.18.0-asym-stub",
    "device": opts.get("-d", "cpu"),
    "output_files": {"segmentation": opts["-o"]},
}))
"#;

#[test]
fn the_emitted_points_are_column_then_row_not_transposed() {
    // The red fact for the 24.09 live finding: BOTH contour producers emitted
    // the OpenCV pair as [row, column] while the ABI contract is
    // [column, row], so every contour landed transposed on the anatomy.
    //
    // OpenCV hands over (x=column, y=row) natively, so the fix is to emit the
    // pair AS-IS. The stub paints an asymmetric block, which lands as rows
    // 4..15 by columns 20..30 in the array the producer contours. Every
    // emitted point must therefore have its FIRST coordinate (the ABI's
    // column) in 20..=30 and its SECOND (the row) in 4..=15; a transposed
    // emit puts a row in the first slot and fails on the first point.
    let python = require_python!();

    let scratch = Scratch::new("column-row-order");
    let built = ct_workdir(&scratch.path().join("state"), &["CT"]);
    let script = staged_producer_with_engine(&scratch, STUB_ENGINE_ASYMMETRIC);

    let mut run = run_producer(&python, &script, &built);
    assert_eq!(
        *run.outcome(),
        Outcome::Success,
        "the producer must succeed: {:?}",
        run.diagnosis()
    );
    let result = run.take_result();
    let rs = result.rtstruct.expect("an rtstruct block");
    let mandible = rs
        .rois
        .iter()
        .find(|roi| roi.name == "MANDIBLE")
        .expect("the mandible blob is the only non-empty organ");

    // The blob is rows 4..15 by columns 20..30 in the producer's own grid.
    let mut checked = 0;
    for contour in &mandible.contours {
        for point in &contour.points {
            assert!(
                (20.0..=30.0).contains(&point[0]),
                "point {point:?} has its first coordinate {} outside the \
                 column range 20..=30: the pair is (column, row), so a value \
                 in 4..=15 here means the OpenCV pair was emitted transposed",
                point[0]
            );
            assert!(
                (4.0..=15.0).contains(&point[1]),
                "point {point:?} has its second coordinate {} outside the row \
                 range 4..=15: the pair is (column, row)",
                point[1]
            );
            checked += 1;
        }
    }
    assert!(
        checked > 0,
        "the mandible blob must produce at least one contour"
    );
}

/// An engine whose ONE painted rank is what pins the frame map.
///
/// The mask blob is asymmetric (rows 4..15 by columns 20..30) and sits on
/// rank 0 only, so a contour's `frame` must be the source frame the handoff's
/// map names for rank 0 - not the rank, and not the manifest position. The
/// coordinate ranges are kept from [`STUB_ENGINE_ASYMMETRIC`] so a transposed
/// pair still fails on the first point.
const STUB_ENGINE_ONE_RANK: &str = r#"
import json
import pathlib
import sys

import nibabel as nib
import numpy as np

argv = sys.argv[1:]
opts = {}
takes = ("-i", "-o", "-ta", "-d", "--report")
at = 0
while at < len(argv):
    token = argv[at]
    if token in takes:
        opts[token] = argv[at + 1]
        at += 2
    else:
        at += 1

img = nib.load(opts["-i"])
shape = np.asanyarray(img.dataobj).shape
classes = {"5": "mandible", "9": "teeth_lower", "12": "skull", "7": "teeth_upper"}
predicted = np.zeros(shape, dtype=np.uint8)
# ONE rank only: rows 4..15 by columns 20..30 on rank 0.
predicted[0, 4:16, 20:31] = 5
nib.save(nib.Nifti1Image(predicted, img.affine), opts["-o"])
pathlib.Path(opts["--report"]).write_text(json.dumps({
    "task": opts.get("-ta"),
    "classes": classes,
    "totalsegmentator_version": "2.18.0-one-rank",
    "device": opts.get("-d", "cpu"),
    "output_files": {"segmentation": opts["-o"]},
}))
"#;

#[test]
fn a_nonidentity_frame_map_names_the_source_frame_the_contour_belongs_to() {
    let python = require_python!();

    let scratch = Scratch::new("frame-map");
    let built = ct_workdir(&scratch.path().join("state"), &["CT"]);
    // The handoff writer emits the ordered map [1,2,3,4]; rewrite it with a
    // permutation that is not the identity, so a contour's `frame` is
    // observably the map's value rather than the z rank.
    std::fs::write(
        built.path.join("volume.json"),
        "{\"shape\":[4,32,32],\"affine_ras\":[1,0,0,0,0,1,0,0,0,0,1,0,0,0,0,1],\
         \"frames\":[4,1,3,2],\"grid\":\"source\"}",
    )
    .expect("the crafted sidecar");
    let script = staged_producer_with_engine(&scratch, STUB_ENGINE_ONE_RANK);

    let mut run = run_producer(&python, &script, &built);
    assert_eq!(
        *run.outcome(),
        Outcome::Success,
        "the producer must accept a permutation map: {:?}",
        run.diagnosis()
    );
    let result = run.take_result();
    let rs = result.rtstruct.expect("an rtstruct block");
    let mandible = rs
        .rois
        .iter()
        .find(|roi| roi.name == "MANDIBLE")
        .expect("the mandible blob is the only non-empty organ");

    // Rank 0 is the only painted slice, and the map names source frame 4 for
    // rank 0, so the contour must carry frame 4 - not 1, and not the rank.
    assert_eq!(mandible.contours.len(), 1, "one painted rank, one contour");
    assert_eq!(
        mandible.contours[0].frame, 4,
        "the contour names the source frame the map assigns to rank 0"
    );

    // Coordinate assertions kept: the blob is rows 4..15 by columns 20..30,
    // asymmetric, so a transposed pair fails on the first point.
    let mut checked = 0;
    for contour in &mandible.contours {
        for point in &contour.points {
            assert!(
                (20.0..=30.0).contains(&point[0]),
                "point {point:?} has its first coordinate {} outside the \
                 column range 20..=30: the pair is (column, row)",
                point[0]
            );
            assert!(
                (4.0..=15.0).contains(&point[1]),
                "point {point:?} has its second coordinate {} outside the row \
                 range 4..=15: the pair is (column, row)",
                point[1]
            );
            checked += 1;
        }
    }
    assert!(
        checked > 0,
        "the blob must produce at least one contour point"
    );
}

/// The volume geometry rules the producer used to own are GONE from it.
///
/// Not a behaviour test but a structural one: the point of the migration is
/// that these rules exist once, in clinfer. A helper that reappeared here
/// would be a second implementation no behavioural gate could catch, because
/// both copies would agree until one was edited.
#[test]
fn the_producer_no_longer_carries_the_volume_geometry() {
    let python = require_python!();

    let scratch = Scratch::new("structural-geometry");
    let script = real_producer(&scratch);
    let probe = format!(
        r#"
import importlib.util
import sys
spec = importlib.util.spec_from_file_location("totalseg_probe", {0})
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

retired = ['read_frame', 'slice_spacing_of', 'volume_and_affine']
still_there = [name for name in retired if hasattr(module, name)]
# Explicit exit codes, not `assert`: the probe is a subprocess and a host
# PYTHONOPTIMIZE would strip asserts, letting the gate pass on broken code.
if still_there:
    sys.stderr.write(
        'the volume geometry moved to clinfer; these are still defined in '
        'the producer: %s\n' % (still_there,))
    sys.exit(1)
if not hasattr(module, 'read_handoff'):
    sys.stderr.write('the producer does not define read_handoff\n')
    sys.exit(1)
print('retired', len(retired))
"#,
        python_literal(&script.display().to_string()),
    );
    let probe_path = scratch.path().join("probe_structural.py");
    std::fs::write(&probe_path, probe).expect("probe");

    let output = Command::new(&python)
        .arg(&probe_path)
        .current_dir(scratch.path())
        .output()
        .expect("the probe runs");
    assert!(
        output.status.success(),
        "the producer must not keep a second copy of the volume geometry: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
