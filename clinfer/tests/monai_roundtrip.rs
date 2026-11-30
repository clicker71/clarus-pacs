// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! The MONAI daemon demo's `result.json` parses through the REAL schema.
//!
//! `abi/monai/monai_worker.py` emits a `seg` block, and `abi/monai/README.md`
//! documents the attach-to-daemon pattern. Neither is any use if the document
//! it writes is refused by the reader that will see it, and the only reader
//! that counts is [`clinfer::abi::schema::parse`]: the schema is strict, so a
//! single misspelled key turns a completed run into a cancelled workitem.
//!
//! `fixtures/result.seg.json` is the daemon's own output for
//! `fixtures/study_ok` (`make_golden.py` regenerates it from the task path).
//! The assertions below are the schema's requirements for a `seg` block,
//! restated where a future edit could quietly break them:
//!
//! - the document is accepted, so no key is misspelled;
//! - `protocol.version` is 1 - version 2 is the MANIFEST's, and a result that
//!   copies it is refused with both versions named;
//! - one segment, labelled `SPLEEN`, with a coded category and type;
//! - one mask per source frame, and the declared frames are the run `1..=N`.
//!
//! A second group runs the demo for real, when this machine has an
//! interpreter that can import `numpy`: the daemon is started as a
//! subprocess and the thin client is pointed at a COPY of the fixture, which
//! reproduces clinfer's own call shape (`<interpreter> <script> <workdir>`).
//! Those tests prove the exit-status contract the ABI defines -
//! `OK` is the only path to 0, and a refused geometry is a non-zero exit -
//! and they skip cleanly, with the reason, when the dependencies are absent.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use clinfer::abi::schema::{self, DEFAULT_MAX_RESULT_BYTES};

/// The daemon's output for the fixture study.
const GOLDEN: &str = include_str!("../abi/monai/fixtures/result.seg.json");

/// The fixture's frame count, from `abi/monai/fixtures/study_ok/manifest.json`.
const FRAMES: usize = 3;

#[test]
fn golden_result_parses_as_a_segmentation() {
    let parsed = schema::parse(GOLDEN.as_bytes(), DEFAULT_MAX_RESULT_BYTES)
        .expect("the daemon's golden result must satisfy the strict schema");

    let seg = parsed
        .seg
        .as_ref()
        .expect("the golden result carries a seg block");
    assert!(parsed.pr.is_none(), "the demo produces masks only");
    assert!(
        parsed.has_segmentation(),
        "a seg block with segments and files is storable"
    );
    assert!(
        parsed.seg_frames_are_complete(),
        "one mask per frame, no gap, no repeat"
    );

    assert_eq!(seg.segments.len(), 1, "one spleen segment");
    let segment = &seg.segments[0];
    assert_eq!(segment.label, "SPLEEN");
    assert_eq!(
        segment.category.code, "T-D0005",
        "CID 7150: Anatomical Structure"
    );
    assert_eq!(segment.category.scheme, "SRT");
    assert!(!segment.category.meaning.is_empty());
    assert_eq!(segment.property_type.code, "T-C3000", "CID 4030: Spleen");
    assert_eq!(segment.property_type.scheme, "SRT");
    assert_eq!(segment.algorithm, "AUTOMATIC");
    assert!(
        segment.color.is_some(),
        "the CIELab triple is what a reader displays the mask in"
    );

    assert_eq!(seg.files.len(), FRAMES, "one mask per source frame");
    let mut frames: Vec<u32> = seg.files.iter().map(|file| file.frame).collect();
    frames.sort_unstable();
    assert_eq!(frames, (1..=FRAMES as u32).collect::<Vec<u32>>());
    assert_eq!(
        seg.overlap.as_deref(),
        Some("NO"),
        "one segment cannot overlap itself"
    );

    assert_eq!(parsed.producer.script, "monai_worker.py");
    assert_eq!(
        parsed.producer.model.as_deref(),
        Some("spleen_ct_segmentation"),
        "the producer names the bundle it declared"
    );
}

/// Falsification of the gate itself: the document is schema-EXACT, so a
/// single key the real deserializer does not know - the sketch's `modality`,
/// which is what a hand-written result tends to carry - makes it fail, and
/// the failure names the key. A gate that accepted that would be proving
/// nothing about the daemon.
#[test]
fn an_unknown_key_makes_the_same_document_fail() {
    let broken = GOLDEN.replace("\"seg\":", "\"modality\": \"SEG\",\n  \"seg\":");
    let error = schema::parse(broken.as_bytes(), DEFAULT_MAX_RESULT_BYTES)
        .expect_err("an unknown top-level key is a named error");
    assert_eq!(error.at, "modality");
}

// ---------------------------------------------------------------------------
// The demo, run for real
// ---------------------------------------------------------------------------

/// The demo directory, from this crate's manifest directory.
fn demo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("abi/monai")
}

/// An interpreter that can import the demo's dependencies, or `None` with a
/// reason printed. Same rule the other producer tests follow: a test that
/// silently passes without running anything is worse than one that says why
/// it did not run.
fn interpreter() -> Option<PathBuf> {
    for candidate in ["python3", "python", "py"] {
        let probe = Command::new(candidate)
            .args(["-c", "import numpy"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if probe.map(|status| status.success()).unwrap_or(false) {
            return Some(PathBuf::from(candidate));
        }
    }
    println!("skipped: no interpreter here can import the demo's dependencies (numpy)");
    None
}

/// A scratch directory that removes itself.
///
/// The suffix comes from a counter, never from a clock: two tests running in
/// parallel inside one process can read the same clock tick, and two runs
/// sharing a directory is a race that has already cost this crate a flaky
/// suite once.
struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "clinfer-monai-{}-{label}-{serial}",
            std::process::id()
        ));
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

/// Copy one fixture study into `into`, which is what clinfer hands a
/// processor: a work directory holding `manifest.json` and `frames/`.
fn stage(fixture: &str, into: &Path) {
    for entry in ["manifest.json", "frames"] {
        let from = demo().join("fixtures").join(fixture).join(entry);
        let to = into.join(entry);
        let meta = std::fs::metadata(&from).expect("fixture entry");
        if meta.is_dir() {
            std::fs::create_dir_all(&to).expect("frames directory");
            for file in std::fs::read_dir(&from).expect("frames") {
                let file = file.expect("frame entry");
                std::fs::copy(file.path(), to.join(file.file_name())).expect("frame copy");
            }
        } else {
            std::fs::copy(&from, &to).expect("manifest copy");
        }
    }
}

/// The daemon, started against a private config so it shares no socket with
/// a daemon an operator may already be running.
struct Daemon {
    child: Child,
    config: Scratch,
}

impl Daemon {
    /// The port this daemon listens on, chosen by the OS: `port: 0` in the
    /// config means "any free port", which the daemon reports on stderr.
    fn start(python: &Path) -> Self {
        let config = Scratch::new("daemon");
        std::fs::write(
            config.path().join("worker.conf"),
            "{\"host\": \"127.0.0.1\", \"port\": 0}\n",
        )
        .expect("worker config");
        // The client resolves its config, its published port and - on Unix -
        // its filesystem socket from BESIDE ITSELF, while the daemon binds
        // each of them beside its own file. Both are copied into one
        // directory, so the layout the test exercises is the layout the
        // daemon actually publishes: a client in a `client/` subdirectory
        // looked for `client/monai_worker.sock`, which nothing ever binds.
        std::fs::copy(
            demo().join("worker_client.py"),
            config.path().join("worker_client.py"),
        )
        .expect("client copy");
        std::fs::copy(
            demo().join("monai_worker.py"),
            config.path().join("monai_worker.py"),
        )
        .expect("daemon copy");
        std::fs::copy(
            demo().join("monai_bundle_stub.py"),
            config.path().join("monai_bundle_stub.py"),
        )
        .expect("stub copy");
        let child = Command::new(python)
            .arg(config.path().join("monai_worker.py"))
            .current_dir(config.path())
            // Pinned to the dependency-free stub: an ambient variable on the
            // test host must not select a torch adapter this gate cannot run.
            .env("SEGMENTER_MODULE", "monai_bundle_stub")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("daemon starts");
        let mut daemon = Self { child, config };
        daemon.wait_until_listening();
        daemon
    }

    /// Wait for the daemon's own ready marker.
    ///
    /// The two platforms publish different things: Windows writes the bound
    /// port, Unix creates the filesystem socket. Both land beside the daemon
    /// file, which is also where the client looks - the client runs from that
    /// directory, so there is nothing left to copy. Waiting for the Windows
    /// file on Unix hung until the timeout against a daemon that was
    /// listening.
    fn wait_until_listening(&mut self) {
        let started = Instant::now();
        let port_file = self.config.path().join("monai_worker.port");
        let socket_file = self.config.path().join("monai_worker.sock");
        loop {
            if cfg!(windows) && port_file.is_file() {
                return;
            }
            if !cfg!(windows) && socket_file.exists() {
                return;
            }
            if started.elapsed() > Duration::from_secs(60) {
                panic!("the daemon did not become reachable within 60 s");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn client(&self, python: &Path, workdir: &Path) -> std::process::Output {
        Command::new(python)
            .arg(self.config.path().join("worker_client.py"))
            .arg(workdir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("client runs")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Gate G2: a completed task is exit 0 and a `result.json` the real
/// deserializer accepts.
#[test]
fn client_exits_zero_and_the_result_parses() {
    let Some(python) = interpreter() else { return };
    let daemon = Daemon::start(&python);
    let workdir = Scratch::new("ok");
    stage("study_ok", workdir.path());

    let output = daemon.client(&python, workdir.path());
    assert!(
        output.status.success(),
        "client exit {:?}, stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes =
        std::fs::read(workdir.path().join("result.json")).expect("the daemon wrote a result");
    let parsed = schema::parse(&bytes, DEFAULT_MAX_RESULT_BYTES).expect("the live result parses");
    assert!(parsed.has_segmentation());
    assert_eq!(parsed.seg.expect("seg").files.len(), FRAMES);
    let masks: Vec<Vec<u8>> = (0..FRAMES)
        .map(|index| {
            let mask = workdir.path().join(format!("mask-{index:04}.raw"));
            std::fs::read(&mask).expect("one mask file per frame")
        })
        .collect();
    assert_continuous_4x4_masks(&masks);
}

/// The 4x4 fixture's masks must be the CONTINUOUS packing of a 4x4 frame -
/// two bytes, not the four a per-row pad produces - and they must be the
/// RIGHT two bytes.
///
/// The stub fills the inner quarter of a 4x4 slice, rows 1..3 and columns
/// 1..3, in raster order: a 1, 2 or 3-pixel run starting at pixel 5. LSB-first
/// over the flattened frame puts pixel k in bit `k % 8` of byte `k / 8`
/// (PS3.5 8.1), so the three runs are 0x20, 0x60 and 0xE0 in the first byte.
/// Each fixture slice is a plate at a value the stub recognises, so the three
/// masks are three different byte pairs - which is what makes an index
/// mix-up visible rather than plausible.
fn assert_continuous_4x4_masks(masks: &[Vec<u8>]) {
    const EXPECTED: [[u8; 2]; 3] = [[0x20, 0x00], [0x60, 0x00], [0xe0, 0x00]];
    for (index, mask) in masks.iter().enumerate() {
        assert_eq!(
            mask.len(),
            2,
            "a 4x4 1-bit frame is ceil(4*4/8) = 2 bytes: a row-aligned pack writes 4"
        );
        let got = [mask[0], mask[1]];
        assert!(
            EXPECTED.contains(&got),
            "mask {index} is {mask:02x?}; a 4x4 1-bit mask must be one of {EXPECTED:02x?}"
        );
    }
    let mut sorted: Vec<[u8; 2]> = masks.iter().map(|mask| [mask[0], mask[1]]).collect();
    sorted.sort_unstable();
    assert_eq!(
        sorted, EXPECTED,
        "the three slices must carry three DISTINCT masks; identical masks would let a \
         frame mix-up pass this gate"
    );
}

/// Gate G3: a study whose frames carry no Image Plane attributes is REFUSED,
/// and the refusal reaches clinfer as a non-zero exit. Remove the geometry
/// guard from `plan_volume` and this test fails - the daemon would then
/// produce a result from invented spacing.
#[test]
fn missing_geometry_is_refused_with_a_non_zero_exit() {
    let Some(python) = interpreter() else { return };
    let daemon = Daemon::start(&python);
    let workdir = Scratch::new("no-geometry");
    stage("study_no_geometry", workdir.path());

    let output = daemon.client(&python, workdir.path());
    assert!(
        !output.status.success(),
        "a study with no geometry must not succeed, got exit {:?}",
        output.status.code()
    );
    assert!(
        !workdir.path().join("result.json").exists(),
        "a refused task writes no result"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("ERROR") && stderr.contains("pixel_spacing"),
        "the refusal names the missing attribute, got: {stderr}"
    );
}

/// Gate G2, second half: a daemon that is not running is a non-zero exit
/// rather than a hang. This is the "daemon killed before reply" case in its
/// simplest form - there is no daemon to kill.
#[test]
fn an_unreachable_daemon_is_a_non_zero_exit() {
    let Some(python) = interpreter() else { return };
    let scratch = Scratch::new("no-daemon");
    std::fs::copy(
        demo().join("worker_client.py"),
        scratch.path().join("worker_client.py"),
    )
    .expect("client copy");
    // Port 1 on loopback: reserved and almost certainly unbound, so the
    // connect fails at once instead of timing out.
    std::fs::write(
        scratch.path().join("worker.conf"),
        "{\"host\": \"127.0.0.1\", \"port\": 1}\n",
    )
    .expect("worker config");
    let output = Command::new(&python)
        .arg(scratch.path().join("worker_client.py"))
        .arg(scratch.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("client runs");
    assert!(!output.status.success(), "no daemon means no result");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot reach the daemon"),
        "the client says what failed, got: {stderr}"
    );
}

/// The client keepalives at half the daemon's silence limit. Two numbers in
/// two files is exactly the shape that drifts silently: the daemon would
/// abort live tasks, or never notice a dead client, and nothing would say so.
#[test]
fn the_daemon_silence_limit_stays_above_the_client_keepalive() {
    let client = std::fs::read_to_string(demo().join("worker_client.py")).expect("client source");
    let daemon = std::fs::read_to_string(demo().join("monai_worker.py")).expect("daemon source");
    let heartbeat = value_after(&client, "HEARTBEAT_SECS");
    let silence = value_after(&daemon, "HEARTBEAT_SECS");
    assert!(
        heartbeat * 2.0 <= silence,
        "the client keepalives every {heartbeat}s, the daemon gives up after {silence}s: \
         one lost keepalive would end a live task"
    );
}

/// The `float` literal assigned to `name` in a Python source.
fn value_after(source: &str, name: &str) -> f64 {
    let at = source
        .find(&format!("{name} = "))
        .unwrap_or_else(|| panic!("{name} is assigned"));
    let rest = &source[at + name.len() + 3..];
    let literal: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    literal
        .parse()
        .unwrap_or_else(|_| panic!("{name} is a number, got {literal:?}"))
}

// ---------------------------------------------------------------------------
// Geometry, index and framing gates (run the daemon's own Python)
// ---------------------------------------------------------------------------

/// Run a Python snippet in the demo directory and return `(exit ok, output)`.
///
/// The gates below exercise the daemon's pure helpers (sort, affine, packing,
/// line buffering) through the module the daemon itself imports, so they test
/// the shipped code rather than a re-implementation of it in the harness.
fn python_snippet(python: &Path, body: &str) -> (bool, String) {
    let output = Command::new(python)
        .args(["-c", body])
        .current_dir(demo())
        // Pinned for the same reason `Daemon::start` pins it: these gates
        // import the daemon module, and an ambient variable on the test host
        // must not switch them onto a torch adapter they cannot run.
        .env("SEGMENTER_MODULE", "monai_bundle_stub")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("python runs");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.success(), text)
}

/// The gate snippet's prologue: the daemon module, a manifest reader, and a
/// helper that copies `study_ok` into a scratch directory with `edit()` applied
/// to each frame before it is written.
const PROLOGUE: &str = r#"
import json, pathlib, shutil, sys, tempfile
sys.path.insert(0, '.')
import monai_worker

def staged(edit=None):
    root = pathlib.Path(tempfile.mkdtemp(prefix='monai-gate-'))
    source = pathlib.Path('fixtures/study_ok')
    shutil.copytree(source, root, dirs_exist_ok=True)
    document = json.loads((root / 'manifest.json').read_text(encoding='utf-8'))
    if edit:
        for frame in document['frames']:
            edit(frame)
    (root / 'manifest.json').write_text(json.dumps(document), encoding='utf-8')
    return root, document

def expect_refusal(fn, needle):
    try:
        fn()
    except monai_worker.TaskError as error:
        assert needle in str(error), f'expected {needle!r} in {error!r}'
        return
    raise AssertionError(f'the task was accepted; {needle!r} was not enforced')
"#;

/// A1: every slice must lie ON the line fitted through the stack. A slice
/// shifted sideways keeps its projection onto the normal, so the projection
/// alone cannot see it and the affine would drop the offset.
#[test]
fn a_slice_off_the_volume_normal_is_refused() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
root, document = staged()
root2 = root

def shifted():
    manifest = monai_worker.read_manifest(root2)
    frames = manifest['frames']
    # 5 mm sideways: 50000x the tolerance, far inside the projection check.
    frames[1]['position'] = [frames[1]['position'][0] + 5.0, frames[1]['position'][1], frames[1]['position'][2]]
    monai_worker.plan_volume(frames)

expect_refusal(shifted, 'off the volume normal')
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(ok, "a sideways-shifted slice must be refused, got: {text}");
}

/// A2: the affine's columns follow the ARRAY axes `build_volume` returns,
/// `(z, rows, columns)`. Column 0 is therefore the slice normal at the slice
/// step; putting the normal anywhere else shears the volume one way per slice.
///
/// `volume_affine` returns RAS, so the column is compared with the LPS one
/// after removing the coordinate-row flip: row 2 (z) is untouched by the
/// conversion, and that is the row an axial stack's slice column lives in.
#[test]
fn the_affine_slice_column_is_the_normal() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
root, _ = staged()
manifest = monai_worker.read_manifest(root)
ordered, spacing_z, axis = monai_worker.plan_volume(manifest['frames'])
_index, _file, position, orientation, spacing = ordered[0]
affine = monai_worker.volume_affine(position, orientation, spacing, spacing_z)
moved = [affine[r][0] for r in range(3)]
assert all(abs(moved[r] - axis[r] * spacing_z) <= 1e-9 for r in range(3)), (moved, axis, spacing_z)
# The in-plane columns must not be the normal: a stack that only moves along z
# would otherwise be indistinguishable from one sheared in-plane.
assert abs(affine[2][0]) > 1e-9, 'the slice column carries the normal'
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(ok, "the z column must be normal * spacing_z, got: {text}");
}

/// The RAS seam, part 1: `to_ras_affine` is exactly `diag(-1,-1,1,1) @ a`.
///
/// MONAI's `MetaTensor` defaults to RAS and its DICOM readers apply
/// `orientation_ras_lps` by default (`affine_lps_to_ras=True`), so the seam
/// must negate the x and y COORDINATE rows and touch nothing else. Rows 0 and
/// 1 negated - the corner in column 3 included, because a point's x and y are
/// what change - while row 2, row 3 and every z entry are untouched.
#[test]
fn to_ras_affine_negates_rows_zero_and_one() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import sys
sys.path.insert(0, '.')
import monai_worker

affine = [
    [1.5, 2.25, 3.125, 11.5],
    [4.75, 5.5, 6.25, 22.5],
    [7.125, 8.0, 9.875, 33.25],
    [0.0, 0.0, 0.0, 1.0],
]
expected = [[-affine[0][c] for c in range(4)], [-affine[1][c] for c in range(4)], affine[2], affine[3]]
got = monai_worker.to_ras_affine(affine)
assert got == expected, f'diag(-1,-1,1,1) @ affine, got {got!r}'
assert got[2] == affine[2], 'row 2 (z) is not a flipped coordinate'
assert got[2][3] == affine[2][3], 'and neither is its corner'
assert got[3] == [0.0, 0.0, 0.0, 1.0], 'row 3 stays 0 0 0 1'
# The corner moves with the coordinates: x and y are negated, z is not.
assert got[0][3] == -affine[0][3] and got[1][3] == -affine[1][3], 'the x and y corner is negated'
print('ok')
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(ok, "to_ras_affine must be diag(-1,-1,1,1) @ a, got: {text}");
}

/// The RAS seam, part 2: the conversion is its own inverse, and it changes
/// the AFFINE only - the mask bytes for the fixture are the ones the packing
/// gate pins (three distinct 2-byte masks on the source grid).
#[test]
fn the_ras_seam_round_trips_and_leaves_the_mask_bytes_alone() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
root, document = staged()
manifest = monai_worker.read_manifest(root)
ordered, spacing_z, _axis = monai_worker.plan_volume(manifest['frames'])
_index, _file, position, orientation, spacing = ordered[0]
ras = monai_worker.volume_affine(position, orientation, spacing, spacing_z)
lps = monai_worker.from_ras_affine(ras)
# The conversion negates the x and y coordinate rows, the corner included, so
# converting back leaves the LPS corner exactly where the source put it.
assert abs(lps[0][3] - position[0]) <= 1e-12, f'the LPS x corner is the source x: {{lps}} {{position}}'
assert abs(lps[1][3] - position[1]) <= 1e-12, f'the LPS y corner is the source y: {{lps}} {{position}}'
assert lps[2][3] == position[2], f'the LPS z corner is unchanged: {{lps}} {{position}}'
# And the RAS corner carries the negated x and y, the flipped coordinates.
assert abs(ras[0][3] - (-position[0])) <= 1e-12 and abs(ras[1][3] - (-position[1])) <= 1e-12, ras
assert monai_worker.to_ras_affine(lps) == ras, 'from_ras_affine then to_ras_affine is the identity'
assert monai_worker.from_ras_affine(ras) == lps, 'and so is the other order'

# The array is NOT reordered: every SOURCE frame keeps the mask its own plate
# implies (frame 1 is the 13-plate, 2 the 7-plate, 3 the 19-plate; see
# build_fixtures.py MANIFEST_ORDER). Checked per frame, not as a set, so a
# reordered array cannot pass by presenting the same three masks.
monai_worker.run_task(root, lambda: None)
result = json.loads((root / 'result.json').read_text(encoding='utf-8'))
declared = {{entry['frame']: entry['file'] for entry in result['seg']['files']}}
EXPECTED = {{1: '6000', 2: '2000', 3: 'e000'}}
for index, want in EXPECTED.items():
    got = (root / declared[index]).read_bytes().hex()
    assert got == want, f'frame {{index}} (plate per MANIFEST_ORDER) is {{got}}, expected {{want}}'
print('ok', EXPECTED)
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "the seam must round-trip and leave the mask identical, got: {text}"
    );
}

/// The RAS seam, part 3: the conversion is a COORDINATE-row flip, not a
/// hardcoded axial array flip. A sagittal stack has its slice normal along x,
/// where the flip lands on a different component than it does for an axial
/// one, and the affine still has to come back as `diag(-1,-1,1,1) @` its LPS
/// form with the slice column intact.
#[test]
fn the_ras_seam_is_a_coordinate_flip_for_a_sagittal_stack() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import sys
sys.path.insert(0, '.')
import monai_worker

# Sagittal: rows run along +y, columns along +z, so the normal is +x and the
# slices advance along x. Nothing here is axial.
orientation = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
position = [12.5, -3.25, 7.75]
spacing = [0.7, 0.9]
spacing_z = 2.0
axis = monai_worker.normal(orientation)
assert axis == [1.0, 0.0, 0.0], f'a sagittal stack advances along +x, got {axis}'

ras = monai_worker.volume_affine(position, orientation, spacing, spacing_z)
# Column 0 is the slice normal * step; row 0 is negated by the conversion and
# rows 1 and 2 are not, which is what makes this a coordinate flip.
assert abs(ras[0][0] + 1.0 * spacing_z) <= 1e-12, f'the x component is flipped: {ras}'
assert ras[1][0] == 0.0 and ras[2][0] == 0.0, 'the normal has no y or z component here'
assert abs(ras[0][3] + position[0]) <= 1e-12, 'the x corner is negated'
assert abs(ras[1][3] + position[1]) <= 1e-12, 'the y corner is negated'
assert abs(ras[2][3] - position[2]) <= 1e-12, 'the z corner is not'

lps = monai_worker.from_ras_affine(ras)
assert abs(lps[0][0] - spacing_z) <= 1e-12, 'back in LPS the slice column is +step again'
assert lps[0][3] == position[0], 'and the corner is the source position'

# The off-diagonal columns carry the sagittal direction cosines, unflipped
# where they belong to z and flipped where they belong to y.
assert abs(lps[1][1] - orientation[4] * spacing[0]) <= 1e-12, lps
assert abs(lps[2][2] - orientation[0] * spacing[1]) <= 1e-12, lps
print('ok', axis)
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "a sagittal stack must be flipped by coordinate rows too, got: {text}"
    );
}

/// P0: the lateral check measures the PERPENDICULAR part of the offset, so a
/// stack whose z was rounded to three decimals is ACCEPTED, while the same
/// stack with a genuine sideways shift is still REFUSED.
///
/// Measured over all three components, z = [8, 10.501, 13] against a fitted
/// step of 2.5005 leaves a 0.0005 mm gap that trips a 1e-4 mm tolerance - a
/// slice sitting exactly on the line reported as displaced sideways.
#[test]
fn a_rounded_slice_position_on_the_normal_is_accepted() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
AXIAL = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0]

def stack(z_of_rank, x_of_rank=None):
    """A 3-slice axial stack whose frame k sits at (x, 0, z_of_rank[k]).

    The rank of each frame is its z order, so an edit is independent of the
    manifest's own (scrambled) order: frame 1 is the middle slice.
    """
    x_of_rank = x_of_rank or [0.0, 0.0, 0.0]
    by_frame = {{}}
    for rank in (0, 1, 2):
        by_frame[MANIFEST_RANK[rank]] = [10.0 + x_of_rank[rank], 20.0, z_of_rank[rank]]
    frames = []
    for index in (1, 2, 3):
        frames.append({{
            'index': index,
            'file': f'{{index - 1:04d}}.raw',
            'width': 4, 'height': 4, 'bits': 16,
            'pixel_spacing': [0.8, 0.8],
            'position': by_frame[index],
            'orientation': AXIAL,
        }})
    return frames

# The fixture's manifest order is 1, 0, 2 (frame 1 = middle slice), so z rank
# k lives in manifest frame MANIFEST_RANK[k].
MANIFEST_RANK = (3, 1, 2)

def accepted(frames):
    monai_worker.plan_volume(frames)

def refused(frames, needle):
    expect_refusal(lambda: monai_worker.plan_volume(frames), needle)

# z rounded to three decimals: the middle slice is 1 um off the fitted step,
# and it is still exactly on the line.
accepted(stack([8.0, 10.501, 13.0]))

# A genuine 0.25 mm sideways shift on the middle slice is still refused.
refused(stack([8.0, 10.5, 13.0], [0.0, 0.25, 0.0]), 'off the volume normal')
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "a z-rounded slice on the normal must be accepted and a sideways one refused, got: {text}"
    );
}

/// The measured slice step must not drift with a slowly rotating orientation.
///
/// `same_orientation` admits cosines that differ by up to its tolerance, so a
/// stack whose gantry rotates by 4e-5 rad per slice passes the orientation
/// guard. Projecting each position onto its OWN frame's normal lets that
/// rotation accumulate along the series: the projections shift by about
/// 0.1 mm per slice and the measured step comes out over 1.0 mm for a stack
/// that steps exactly 1.0 mm. The affine's slice column then places every voxel
/// off its own slice.
///
/// The gate is the MEASURED step, not the refusal: this stack is legal and
/// must be accepted with the true step.
#[test]
fn a_rotating_orientation_measures_the_true_slice_step() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import math

def rotating(count, step, per_slice):
    """A stack stepping `step` along its normal, the gantry rotating per slice.

    The row stays along +z and the COLUMN rotates in the xy-plane, so the
    normal - the cross product of the two - swings from +y toward -x as the
    series advances. A stack shifted to a large x keeps a zero perpendicular
    residual (the whole stack moves together) while the rotated normal's x
    component picks up 1000 * sin(k*d): the drift the plan must not absorb.
    """
    frames = []
    for k in range(count):
        angle = k * per_slice
        orientation = [0.0, 0.0, 1.0, math.cos(angle), math.sin(angle), 0.0]
        frames.append({{
            'index': k + 1,
            'file': f'{{k:04d}}.raw',
            'width': 4, 'height': 4, 'bits': 16,
            'pixel_spacing': [0.8, 0.8],
            'position': [1000.0, k * step, 0.0],
            'orientation': orientation,
        }})
    return frames

frames = rotating(64, 1.0, 1.5e-6)
# The rotation is real but inside the tolerance, so the stack is ONE volume.
assert monai_worker.same_orientation(frames[0]['orientation'], frames[-1]['orientation']), (
    'the fixture must be inside the orientation tolerance, or it is testing the '
    'wrong guard'
)
_ordered, spacing_z, _axis = monai_worker.plan_volume(frames)
assert abs(spacing_z - 1.0) <= 1e-6, (
    'a stack that steps exactly 1.0 mm must measure 1.0 mm: per-frame normals '
    f'accumulate the rotation and give {{spacing_z:.6f}} (PS3.3 C.7.6.2: one '
    'volume has one orientation, and the step is measured against it)'
)
print('ok', round(spacing_z, 9))
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "the slice step must be measured against ONE reference normal, got: {text}"
    );
}

/// A4: the mask array is indexed by z RANK while `seg.files[].frame` names the
/// SOURCE frame. With `study_ok`'s manifest order (z ranks are manifest frames
/// 3, 1, 2) a lost index attaches every mask to the wrong image.
///
/// The check is on CONTENT, not on names: the stub's mask depends on that
/// slice's own pixel values, so the bytes a declared file holds must be the
/// bytes of the slice that frame's OWN position sorts to. A swapped rank puts
/// another slice's mask in the file while every name stays plausible.
#[test]
fn masks_are_written_for_their_source_frames_not_their_z_rank() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
root, document = staged()
monai_worker.run_task(root, lambda: None)
result = json.loads((root / 'result.json').read_text(encoding='utf-8'))
declared = {{entry['frame']: entry['file'] for entry in result['seg']['files']}}
assert sorted(declared) == sorted(frame['index'] for frame in document['frames']), declared

manifest = monai_worker.read_manifest(root)
ordered, spacing_z, _axis = monai_worker.plan_volume(manifest['frames'])
ranks = [entry[0] for entry in ordered]
assert ranks != sorted(ranks), f'the fixture must not already be in z order: {{ranks}}'

# The expected mask of each SOURCE frame, derived INDEPENDENTLY of the daemon's
# own volume builder: the fixture's slices are flat plates at 7, 13 and 19
# (build_fixtures.py), and the stub paints 1, 2 or 3 pixels of the inner
# region's first row from the mean. Reading the frame bytes directly means a
# defect in build_volume/plan_volume cannot make this gate agree with itself.
by_file = {{frame['file']: frame for frame in manifest['frames']}}
PLATE = {{7.0: 1, 13.0: 2, 19.0: 3}}
for rank, (frame_index, name, _pos, _ori, _spacing) in enumerate(ordered):
    frame = by_file[name]
    raw = (root / 'frames' / name).read_bytes()
    samples = [raw[i] | (raw[i + 1] << 8) for i in range(0, len(raw), 2)]
    mean = sum(samples) / len(samples)
    assert mean in PLATE, f'{{name}} is a plate at {{mean}}, not one of {{sorted(PLATE)}}'
    marked = PLATE[mean]
    # Independent expected bytes: the inner quarter's first row starts at
    # (rows//4, cols//4) of a 4x4 frame, so pixels 5, 6 and 7 of the flattened
    # frame are the ones the stub may set.
    flat = [0] * (frame['height'] * frame['width'])
    first = (frame['height'] // 4) * frame['width'] + frame['width'] // 4
    for step in range(marked):
        flat[first + step] = 1
    expected = bytearray((len(flat) + 7) // 8)
    for bit, value in enumerate(flat):
        if value:
            expected[bit // 8] |= 1 << (bit % 8)
    got = (root / declared[frame_index]).read_bytes()
    assert got == bytes(expected), (
        f'frame {{frame_index}} (z rank {{rank}}, plate {{mean}}) holds {{got.hex()}}, '
        f'the independent expectation is {{bytes(expected).hex()}}'
    )
print('ranks', ranks, 'files', declared)
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "masks must carry their source frame's own slice, got: {text}"
    );
}

/// A3/B3: the packing order, asserted against a literal rather than against
/// the daemon's own output. A big-endian pack writes 0x80 for a pixel at
/// column 0 and reverses every byte of every mask.
#[test]
fn masks_are_packed_lsb_first() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import numpy
row = numpy.array([[1, 0, 0, 0, 0, 0, 0, 0]], dtype=numpy.uint8)
packed = monai_worker.pack_mask(row, numpy)
assert packed == b'\x01', f'PS3.5 8.1 / CP 1132: column 0 is the least significant bit, got {{packed!r}}'
last = numpy.array([[0, 0, 0, 0, 0, 0, 0, 1]], dtype=numpy.uint8)
assert monai_worker.pack_mask(last, numpy) == b'\x80', 'column 7 is the most significant bit'
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(ok, "pack_mask must be LSB-first, got: {text}");
}

/// A5: a client that sends WORKDIR and its first KEEPALIVE in ONE write is a
/// valid request. Rejecting the leftover bytes refused a task the protocol
/// allows, and the client's first keepalive can arrive exactly that way.
#[test]
fn a_keepalive_buffered_behind_the_work_directory_is_accepted() {
    let Some(python) = interpreter() else { return };
    let daemon = Daemon::start(&python);
    let workdir = Scratch::new("buffered-keepalive");
    stage("study_ok", workdir.path());

    // One write, two lines, against the daemon's own socket.
    let body = format!(
        r#"
import os, pathlib, socket, sys
sys.path.insert(0, '.')
import monai_worker
workdir = {workdir:?}
if os.name != 'nt':
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(120.0)
    sock.connect(str(pathlib.Path('monai_worker.sock')))
else:
    port = int(pathlib.Path('monai_worker.port').read_text(encoding='utf-8').strip())
    sock = socket.create_connection(('127.0.0.1', port), timeout=120.0)
sock.sendall(b'WORKDIR ' + os.fsencode(workdir) + b'\nKEEPALIVE\n')
reply = b''
while not reply.endswith(b'\n'):
    chunk = sock.recv(4096)
    if not chunk:
        break
    reply += chunk
sock.close()
line = reply.decode('utf-8', 'replace').strip()
assert line == 'OK', f'expected OK for a coalesced request, got {{line!r}}'
print('ok')
"#,
        workdir = workdir.path().to_string_lossy()
    );
    let (ok, text) = python_snippet_in(&python, daemon.config.path(), &body);
    assert!(
        ok,
        "a coalesced WORKDIR + KEEPALIVE must be served, got: {text}"
    );
}

/// A6: a `worker.conf` that exists but cannot be used is a NON-ZERO exit.
/// Falling back to the default reached a different daemon and reported the
/// study done against an endpoint the operator did not choose.
#[test]
fn a_broken_worker_config_is_a_non_zero_exit() {
    let Some(python) = interpreter() else { return };
    if !cfg!(windows) {
        // `worker.conf` only steers the Windows TCP transport; on Unix the
        // filesystem socket is the address and there is nothing to misread.
        println!("skipped: worker.conf does not select the Unix transport");
        return;
    }
    let scratch = Scratch::new("broken-config");
    std::fs::copy(
        demo().join("worker_client.py"),
        scratch.path().join("worker_client.py"),
    )
    .expect("client copy");
    std::fs::write(scratch.path().join("worker.conf"), "{not json\n").expect("worker config");
    let output = Command::new(&python)
        .arg(scratch.path().join("worker_client.py"))
        .arg(scratch.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("client runs");
    assert!(
        !output.status.success(),
        "a malformed worker.conf must not fall back to the default endpoint"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("worker.conf"),
        "the refusal names the file, got: {stderr}"
    );
    // A non-zero exit alone is not enough: falling back to the default
    // endpoint also ends non-zero here, because nothing listens on it. The
    // refusal has to be reported as a CONFIGURATION error (exit 7) rather than
    // a connection failure (exit 3), which is what tells the operator the file
    // is wrong instead of the daemon being down.
    assert_eq!(
        output.status.code(),
        Some(7),
        "a malformed worker.conf must be a configuration error, not a connect failure"
    );
}

/// A DIRECTORY named `worker.conf` is a configuration error, not a fallback.
///
/// `Path.is_file()` is false for a directory, so the guard treated a present
/// but unusable path as ABSENT and both the client and the daemon quietly used
/// the default endpoint. Two processes then agree only by accident, and the
/// operator's configuration is silently ignored. Absence is the only state
/// that earns the default.
#[test]
fn a_worker_conf_directory_is_a_configuration_error() {
    let Some(python) = interpreter() else { return };
    if !cfg!(windows) {
        println!("skipped: worker.conf does not select the Unix transport");
        return;
    }
    let scratch = Scratch::new("config-dir");
    std::fs::copy(
        demo().join("worker_client.py"),
        scratch.path().join("worker_client.py"),
    )
    .expect("client copy");
    std::fs::create_dir(scratch.path().join("worker.conf")).expect("config directory");

    let output = Command::new(&python)
        .arg(scratch.path().join("worker_client.py"))
        .arg(scratch.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("client runs");
    assert_eq!(
        output.status.code(),
        Some(7),
        "a directory named worker.conf must be a configuration error, not a \
         silent fall back to the default endpoint: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("worker.conf"),
        "the refusal names the path, got: {stderr}"
    );
}

/// A narrow volume is segmented, not crashed on.
///
/// The stub paints markers at fixed column offsets from the inner region. In a
/// (3, 4, 2) volume that region is two columns wide, so the second and third
/// markers point past the last column and the write raised IndexError out of
/// the model - a daemon that dies on a valid narrow image. The markers are a
/// fixture property, so the ones the volume cannot hold are skipped.
///
/// The bound must be the FRAME's width, not the inner region's: the marker at
/// offset 2 falls outside a 4-wide inner region of 2 but still inside the 4x4
/// frame, and bounding by the region would silently drop a marker the golden
/// depends on.
#[test]
fn a_narrow_volume_is_segmented_instead_of_raising() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import numpy
stub = monai_worker.segmenter()

narrow = numpy.full((3, 4, 2), 19.0, dtype=numpy.float32)
mask = stub.segment(narrow, numpy.eye(4))
assert mask.shape == narrow.shape, f'the mask keeps the volume shape, got {{mask.shape}}'
assert int(mask.sum()) >= 1, 'a narrow volume still gets its first marker'

# The 4x4 fixture keeps the markers it always had: one, two and three pixels
# of the inner row, because its markers reach past the inner REGION but stay
# inside the frame.
for value, expected in ((7.0, 1), (13.0, 2), (19.0, 3)):
    wide = numpy.full((3, 4, 4), value, dtype=numpy.float32)
    painted = stub.segment(wide, numpy.eye(4)).reshape(3, -1).sum(axis=1)
    assert list(painted) == [expected] * 3, (
        f'the fixture volume must still paint {{expected}} marker(s) per slice '
        f'for {{value}}, got {{list(painted)}}'
    )
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "a narrow volume must segment rather than raise IndexError, got: {text}"
    );
}

/// A `worker.conf` whose JSON is well-formed but whose SHAPE is wrong - not
/// an object, or a port that is not an integer - is a configuration error
/// (exit 7), not a traceback.
///
/// `null` and `"8757"` are the two shapes a hand-edited file carries: both
/// look like a port to a reader and neither is one. Reading them leniently
/// (a string coerced, a null defaulted) would reach an endpoint the operator
/// did not name, which is the failure exit 7 exists to prevent.
#[test]
fn a_worker_config_with_the_wrong_shape_is_a_configuration_error() {
    let Some(python) = interpreter() else { return };
    if !cfg!(windows) {
        // `worker.conf` only steers the Windows TCP transport; on Unix the
        // filesystem socket is the address and there is nothing to misread.
        println!("skipped: worker.conf does not select the Unix transport");
        return;
    }
    for settings in [
        "null\n",
        "[]\n",
        "{\"port\": null}\n",
        "{\"port\": \"8757\"}\n",
    ] {
        let scratch = Scratch::new("shape-config");
        std::fs::copy(
            demo().join("worker_client.py"),
            scratch.path().join("worker_client.py"),
        )
        .expect("client copy");
        std::fs::write(scratch.path().join("worker.conf"), settings).expect("worker config");
        let output = Command::new(&python)
            .arg(scratch.path().join("worker_client.py"))
            .arg(scratch.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("client runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(7),
            "a worker.conf of {settings:?} must be a configuration error, got exit {:?}: {stderr}",
            output.status.code()
        );
        assert!(
            stderr.contains("worker.conf") && !stderr.contains("Traceback"),
            "the refusal names the file and is not a traceback, got: {stderr}"
        );
    }
}

/// T1: a mask is packed CONTINUOUSLY, with the padding only at the end of
/// the Value Field (PS3.5 8.1: the frames of a multi-frame image "are not
/// padded"). The 4x4 fixture is the case that shows it - its columns are not
/// a multiple of 8, so a row-aligned pack writes four bytes where the
/// standard's own reading is two - and the pattern below pins the BYTES, so a
/// producer that got the size right by packing the wrong rows still fails.
#[test]
fn masks_are_packed_continuously_not_row_by_row() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import numpy
frame = numpy.zeros((4, 4), dtype=numpy.uint8)
frame[0, 0] = 1
frame[0, 1] = 1
frame[1, 3] = 1
packed = monai_worker.pack_mask(frame, numpy)
assert packed == b'\x83\x00', (
    'a 4x4 frame with pixels 0,1 of row 0 and pixel 3 of row 1 is bits 0,1,7 of '
    f'one byte = b"\\x83\\x00" (PS3.5 8.1), got {{packed!r}}'
)
wide = numpy.zeros((100, 100), dtype=numpy.uint8)
size = len(monai_worker.pack_mask(wide, numpy))
assert size == 1250, f'a 100x100 1-bit frame is 1250 bytes (PS3.5 8.1), got {{size}}'
print('ok', len(packed), size)
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "masks must be packed continuously (PS3.5 8.1), got: {text}"
    );
}

/// T3: a peer that connects and says nothing is closed at the deadline
/// instead of holding the serve loop. The listener's backlog is 1, so one
/// silent connection used to be one client that never got served.
#[test]
fn a_silent_connection_is_closed_at_the_deadline() {
    let Some(python) = interpreter() else { return };
    let daemon = Daemon::start(&python);
    let workdir = Scratch::new("silent-peer");
    stage("study_ok", workdir.path());

    let body = format!(
        r#"
import os, pathlib, socket, sys, time
sys.path.insert(0, '.')
import monai_worker
if os.name != 'nt':
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(120.0)
    sock.connect(str(pathlib.Path('monai_worker.sock')))
else:
    port = int(pathlib.Path('monai_worker.port').read_text(encoding='utf-8').strip())
    sock = socket.create_connection(('127.0.0.1', port), timeout=120.0)
# Connect and say nothing: the daemon must hang up on its own.
sock.settimeout(monai_worker.LINE_DEADLINE_SECS + 60.0)
started = time.monotonic()
try:
    reply = b''
    while not reply.endswith(b'\n'):
        chunk = sock.recv(4096)
        if not chunk:
            break
        reply += chunk
finally:
    sock.close()
elapsed = time.monotonic() - started
assert reply.startswith(b'ERROR'), f'the silent connection got {{reply!r}}, not a refusal'
assert elapsed >= monai_worker.LINE_DEADLINE_SECS, f'closed after {{elapsed:.1f}}s, before the deadline'

# And the loop is still serving: the next client completes a task.
workdir = {workdir:?}
if os.name != 'nt':
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(120.0)
    sock.connect(str(pathlib.Path('monai_worker.sock')))
else:
    port = int(pathlib.Path('monai_worker.port').read_text(encoding='utf-8').strip())
    sock = socket.create_connection(('127.0.0.1', port), timeout=120.0)
sock.sendall(b'WORKDIR ' + os.fsencode(workdir) + b'\n')
reply = b''
while not reply.endswith(b'\n'):
    chunk = sock.recv(4096)
    if not chunk:
        break
    reply += chunk
sock.close()
assert reply.decode('utf-8', 'replace').strip() == 'OK', f'expected OK after the silent peer, got {{reply!r}}'
print('closed after', round(elapsed, 1))
"#,
        workdir = workdir.path().to_string_lossy()
    );
    let (ok, text) = python_snippet_in(&python, daemon.config.path(), &body);
    assert!(
        ok,
        "a silent connection must be closed at the deadline, got: {text}"
    );
}

/// T3: the mask is checked against ALL THREE axes of the source volume, not
/// only the slice count. A bundle resamples to a spacing of its own, so its
/// output can have the right number of slices and the wrong grid; writing it
/// would lay a resampled image over the source.
#[test]
fn a_mask_on_the_bundles_own_grid_is_refused() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import numpy
root, _document = staged()
reject = monai_worker.reject_mask_shape

# The correct shape passes.
reject(numpy.zeros((3, 4, 4), dtype=numpy.uint8), (3, 4, 4), 3)

def refusal(mask, shape, frames):
    try:
        reject(mask, shape, frames)
    except monai_worker.TaskError as error:
        return str(error)
    raise AssertionError('a mask of ' + str(mask.shape) + ' was accepted')

message = refusal(numpy.zeros((3, 8, 8), dtype=numpy.uint8), (3, 4, 4), 3)
assert '3x8x8' in message and '3x4x4' in message, message
message = refusal(numpy.zeros((2, 4, 4), dtype=numpy.uint8), (3, 4, 4), 3)
assert '2x4x4' in message, message
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "a mask on the bundle's own grid must be refused, got: {text}"
    );
}

/// P1: the daemon validates `worker.conf` exactly as the client does, and an
/// unusable one is a clean REFUSAL, not a traceback.
///
/// `{"port": null}` is the shape that used to reach `int(None)` and raise
/// `TypeError` out of startup. The daemon must exit non-zero with the file
/// and the reason named, and must never bind a port the operator did not
/// choose.
#[test]
fn the_daemon_refuses_an_unusable_worker_config_cleanly() {
    let Some(python) = interpreter() else { return };
    if !cfg!(windows) {
        // `worker.conf` only steers the Windows TCP transport; on Unix the
        // filesystem socket is the address and there is nothing to misread.
        println!("skipped: worker.conf does not select the Unix transport");
        return;
    }
    for settings in [
        "null\n",
        "[]\n",
        "{\"port\": null}\n",
        "{\"port\": \"8757\"}\n",
        "{\"port\": true}\n",
        "{\"port\": 70000}\n",
        "{\"host\": 5}\n",
    ] {
        let scratch = Scratch::new("daemon-config");
        for name in ["monai_worker.py", "monai_bundle_stub.py"] {
            std::fs::copy(demo().join(name), scratch.path().join(name)).expect("demo copy");
        }
        std::fs::write(scratch.path().join("worker.conf"), settings).expect("worker config");
        let output = Command::new(&python)
            .arg(scratch.path().join("monai_worker.py"))
            .current_dir(scratch.path())
            .env("SEGMENTER_MODULE", "monai_bundle_stub")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("daemon runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "a worker.conf of {settings:?} must stop the daemon"
        );
        assert!(
            stderr.contains("worker.conf") && !stderr.contains("Traceback"),
            "the refusal names the file and is not a traceback, got: {stderr}"
        );
        assert!(
            !scratch.path().join("monai_worker.port").exists(),
            "a daemon that refuses its config must not publish a port"
        );
    }
}

/// P1: a keepalive flood cannot hold the only listener. The per-line deadline
/// restarts with every KEEPALIVE, so the phase needs a deadline OF ITS OWN -
/// otherwise a peer that sends one keepalive just before each deadline never
/// sends WORKDIR and never gets cut off.
#[test]
fn a_keepalive_flood_is_cut_off_by_the_phase_deadline() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import socket, sys, time
sys.path.insert(0, '.')
import monai_worker

LISTENER = socket.socket()
LISTENER.bind(('127.0.0.1', 0))
LISTENER.listen(1)
client_sock = socket.create_connection(LISTENER.getsockname(), timeout=10.0)
server_sock, _ = LISTENER.accept()

client = monai_worker.Client(server_sock)
# Already past the phase deadline: the FIRST read must refuse, even though the
# peer is alive and talking. This is the flood in miniature - the phase
# deadline bounds the wait regardless of what arrives line by line.
client.pending = b'KEEPALIVE\n'
past = time.monotonic() - 1.0
try:
    client.read_line(past)
except monai_worker.TaskError as error:
    assert 'no complete request' in str(error), error
else:
    raise AssertionError('a keepalive flood past the phase deadline was served')

# And the healthy case still works: a request line inside the phase is read.
client.pending = b'WORKDIR /tmp/study\n'
line = client.read_line(past + 60.0)
assert line == 'WORKDIR /tmp/study', line

client_sock.close()
server_sock.close()
LISTENER.close()
print('ok')
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "the phase deadline must bound a keepalive flood, got: {text}"
    );
}

/// Verify-only: does `close()` with an unread keepalive in the receive buffer
/// send RST on Windows loopback and discard the final OK/ERROR?
/// The daemon writes the verdict and then closes. If unread bytes turn that
/// close into a reset, the client can lose the reply and report a dropped
/// connection for a task that succeeded. This pins the observed behaviour so a
/// change in either direction is visible.
#[test]
fn a_verdict_sent_before_close_reaches_a_peer_with_unread_keepalives() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import socket, sys
sys.path.insert(0, '.')
import monai_worker

LISTENER = socket.socket()
LISTENER.bind(('127.0.0.1', 0))
LISTENER.listen(1)
client_sock = socket.create_connection(LISTENER.getsockname(), timeout=10.0)
server_sock, _ = LISTENER.accept()

client_sock.sendall(b'KEEPALIVE\nKEEPALIVE\nKEEPALIVE\n')
client = monai_worker.Client(server_sock)
# Leave the keepalives UNREAD in the buffer, then answer and close through the
# daemon's own close path.
client.send('OK')
monai_worker.close_gracefully(client.sock)

reply = b''
client_sock.settimeout(5.0)
try:
    while not reply.endswith(b'\n'):
        chunk = client_sock.recv(4096)
        if not chunk:
            break
        reply += chunk
except OSError as error:
    print('recv-error', type(error).__name__)
print('reply', reply)
assert reply.strip() == b'OK', f'the verdict was lost to the close: {reply!r}'

client_sock.close()
LISTENER.close()
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "an unread keepalive must not swallow the verdict, got: {text}"
    );
    // Surface the observation for the report rather than hiding it.
    println!("{text}");
}

/// The drain has ONE deadline, so a peer dripping bytes cannot hold the loop.
///
/// A per-`recv` timeout is reset by every byte that arrives in time. A peer
/// sending one byte every half timeout therefore keeps `close_gracefully`
/// (and the single-threaded serve loop behind it) alive past the budget, and
/// the next client waits. The gate measures the WALL TIME the drain takes,
/// which is the only observable the defect changes: with a per-call timeout
/// the loop keeps re-arming, with an absolute deadline it ends.
#[test]
fn a_peer_dripping_bytes_past_the_deadline_is_closed() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import socket, sys, threading, time
sys.path.insert(0, '.')
import monai_worker

LISTENER = socket.socket()
LISTENER.bind(('127.0.0.1', 0))
LISTENER.listen(4)
client_sock = socket.create_connection(LISTENER.getsockname(), timeout=10.0)
server_sock, _ = LISTENER.accept()

stop = threading.Event()
sent = [0]

def drip():
    # Just inside the drain budget: a per-call timeout re-arms every time.
    interval = monai_worker.CLOSE_DRAIN_SECS * 0.75
    while not stop.is_set():
        try:
            client_sock.sendall(b'K')
            sent[0] += 1
            time.sleep(interval)
        except OSError:
            return

thread = threading.Thread(target=drip, daemon=True)
thread.start()
time.sleep(0.05)  # let the first byte land

started = time.monotonic()
monai_worker.close_gracefully(server_sock)
elapsed = time.monotonic() - started
stop.set()
try:
    client_sock.close()
except OSError:
    pass
LISTENER.close()

# One budget, plus a small allowance for scheduler slack. Two budgets would
# mean the per-recv timeout is still deciding when the drain ends.
budget = monai_worker.CLOSE_DRAIN_SECS * 1.5
assert elapsed <= budget, (
    f'the drain ran {elapsed:.2f}s against a {monai_worker.CLOSE_DRAIN_SECS}s '
    f'budget after {sent[0]} dripped byte(s): a per-recv timeout is being '
    'reset by the peer instead of an absolute deadline ending the drain'
)
print('ok', round(elapsed, 3), sent[0])
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "the drain must be bounded by one absolute deadline, got: {text}"
    );
}

/// Run a Python snippet with `dir` as the working directory.
fn python_snippet_in(python: &Path, dir: &Path, body: &str) -> (bool, String) {
    let output = Command::new(python)
        .args(["-c", body])
        .current_dir(dir)
        // Same pin as `python_snippet`: the snippet imports the daemon module.
        .env("SEGMENTER_MODULE", "monai_bundle_stub")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("python runs");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.success(), text)
}

// ---------------------------------------------------------------------------
// STL-mesh geometry tolerances (DS rounding)
// ---------------------------------------------------------------------------

/// Prologue for the `STL-mesh.py` gates: load the script as a module.
///
/// The script's name has a hyphen, so it cannot be imported by name. Loading
/// it through `importlib` runs the real file rather than a copy, which is the
/// same rule the other producer gates follow.
const STL_PROLOGUE: &str = r#"
import importlib.util, pathlib, sys
_spec = importlib.util.spec_from_file_location('stl_mesh', 'STL-mesh.py')
stl_mesh = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(stl_mesh)

AXIAL = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0]

def stack(positions, orientation=AXIAL):
    return {'frames': [
        {
            'index': k + 1,
            'position': p,
            'orientation': orientation,
            'pixel_spacing': [0.8, 0.8],
        }
        for k, p in enumerate(positions)
    ]}

def accept(manifest):
    stl_mesh.geometry(manifest, 1)

def refuse(manifest, needle):
    try:
        stl_mesh.geometry(manifest, 1)
    except SystemExit as error:
        assert needle in str(error), f'expected {needle!r} in {error!r}'
        return
    raise AssertionError(f'the stack was accepted; {needle!r} was not enforced')
"#;

/// A 0.3125 mm acquisition rounded to three decimals is still uniform.
///
/// DS values carry a limited precision, so z = 0, 0.313, 0.625, 0.938, 1.25 is
/// what a 0.3125 mm acquisition looks like on the wire. Its four steps are
/// 0.313 and 0.312 against a mean of 0.3125 - a relative deviation of 1.6e-3 -
/// and resolved perpendicular to the oblique normal it leaves 0.00032 mm. Both
/// are rounding, not non-uniformity, and refusing the stack would reject a
/// perfectly sampled acquisition.
#[test]
fn a_ds_rounded_uniform_stack_is_accepted() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{STL_PROLOGUE}
# Axial z rounded to three decimals: a 0.3125 mm step.
accept(stack([[0.0, 0.0, 0.0], [0.0, 0.0, 0.313], [0.0, 0.0, 0.625],
              [0.0, 0.0, 0.938], [0.0, 0.0, 1.25]]))

# An oblique (0.8, -0.6, 0) normal with every component rounded: the residual
# grows to 0.00032 mm, which is rounding and not a sideways shift.
OBLIQUE = [0.6, 0.8, 0.0, 0.0, 0.0, 1.0]
positions = []
for k in range(16):
    positions.append([round(-341.7 + k * 0.3125 * 0.8, 3),
                      round(-122.4 + k * 0.3125 * -0.6, 3),
                      round(-88.9, 3)])
accept(stack(positions, OBLIQUE))
print('ok')
"#
    );
    let (ok, text) = python_snippet_in(&python, demo().parent().unwrap(), &body);
    assert!(
        ok,
        "a DS-rounded but uniform stack must be accepted, got: {text}"
    );
}

/// A genuinely non-uniform stack is still refused, and a sideways shift with it.
///
/// The widened tolerances exist to absorb rounding, not to admit the defect
/// they were raised past: 0, 1, 2, 9, 10 deviates by 0.6 relative to its mean
/// (two orders above `STEP_TOLERANCE`) and a 0.5 mm lateral offset is 500x
/// `LINE_TOLERANCE_MM`.
#[test]
fn a_genuinely_nonuniform_or_shifted_stack_is_refused() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{STL_PROLOGUE}
# 0, 1, 2, 9, 10 mm: the steps are 1, 1, 7, 1 against a mean of 2.5.
refuse(stack([[0.0, 0.0, z] for z in (0.0, 1.0, 2.0, 9.0, 10.0)]), 'not uniform')

# A uniform stack with ONE slice displaced 0.5 mm sideways keeps every
# projection onto the normal, so only the perpendicular residual can see it.
shifted = [[0.0, 0.0, 2.0 * k] for k in range(5)]
shifted[2] = [0.5, 0.0, 4.0]
refuse(stack(shifted), 'off the volume normal')
print('ok')
"#
    );
    let (ok, text) = python_snippet_in(&python, demo().parent().unwrap(), &body);
    assert!(
        ok,
        "a non-uniform or laterally shifted stack must be refused, got: {text}"
    );
}

// ---------------------------------------------------------------------------
// Modality LUT gates (PS3.3 C.11.1)
// ---------------------------------------------------------------------------

/// A declared slope/intercept pair reaches the bundle as modality units.
///
/// The fixture stores 1024 in every pixel with slope 1 and intercept -1024,
/// so the volume the bundle is handed must read 0.0: stored 1024 is air, not
/// tissue. A daemon that ignored the pair would hand over 1024 and every
/// threshold in the model would be measured against the wrong scale.
#[test]
fn a_declared_modality_lut_reaches_the_bundle_as_hungarian_units() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import numpy

def ct(values):
    # The stored samples are OURS, not the fixture's: a rescale gate needs a
    # value the transform provably moves, and 1024 is the air value for a
    # slope of 1 with an intercept of -1024.
    root, document = staged(lambda frame: frame.update(
        {{'rescale_slope': 1.0, 'rescale_intercept': -1024.0, 'rescale_type': 'HU'}}
    ))
    for frame in document['frames']:
        (root / 'frames' / frame['file']).write_bytes(
            numpy.full(frame['width'] * frame['height'], values, dtype=numpy.uint16).tobytes()
        )
    return root

root = ct(1024)
manifest = monai_worker.read_manifest(root)
volume, _affine = monai_worker.build_volume(root, manifest, numpy)
assert volume.dtype == numpy.float32, f'the LUT output is REAL, got {{volume.dtype}}'
assert set(volume.ravel().tolist()) == {{0.0}}, (
    'slope 1 / intercept -1024 maps stored 1024 to 0.0 HU (PS3.3 C.11.1), got '
    f'{{sorted(set(volume.ravel().tolist()))[:4]}}'
)
# The output is signed even though the stored samples are unsigned: a CT
# whose stored range starts at 0 has modality values below zero, and a
# volume that could not hold them would clip the air the model looks for.
assert volume.min() <= 0.0, 'the LUT output must be able to hold negative units'
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(ok, "a declared Modality LUT must be applied: {text}");
}

/// No declared pair is the IDENTITY, not a default of slope 1 / intercept -1024.
///
/// The fixture declares neither, so its stored values must arrive unchanged.
/// Substituting the CT default here would be this producer inventing a
/// transform that PS3.3 C.11-1 says an absent LUT does not perform.
#[test]
fn an_absent_modality_lut_leaves_the_samples_untouched() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import numpy
root, document = staged()
assert 'rescale_slope' not in document['frames'][0], 'the fixture declares no LUT'

manifest = monai_worker.read_manifest(root)
volume, _affine = monai_worker.build_volume(root, manifest, numpy)
assert set(volume.ravel().tolist()) == {{7.0, 13.0, 19.0}}, (
    'an absent Modality LUT is the identity transformation (PS3.3 C.11-1), so '
    f'the stored values arrive unchanged, got {{sorted(set(volume.ravel().tolist()))}}'
)
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(ok, "an absent Modality LUT must not be substituted: {text}");
}

/// The sequence form is refused rather than approximated.
///
/// C.11.1 makes the pair and the sequence exclusive, and the sequence is an
/// arbitrary table with no slope to stand in for it. Treating it as the
/// identity would hand the bundle stored samples under the name of modality
/// units, which the bundle cannot detect.
#[test]
fn a_modality_lut_sequence_is_refused_rather_than_approximated() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import numpy
root, _document = staged(lambda frame: frame.update({{'modality_lut_sequence': True}}))
manifest = monai_worker.read_manifest(root)
expect_refusal(
    lambda: monai_worker.build_volume(root, manifest, numpy),
    'Modality LUT Sequence',
)
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "a Modality LUT Sequence must be refused, not substituted: {text}"
    );
}

/// Half a pair is a truncated source, so no transform is applied.
///
/// Applying the intercept alone would add an offset the slope was meant to
/// scale, which is a wrong volume rather than a refused one.
#[test]
fn half_a_rescale_pair_applies_no_transform() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import numpy
root, _document = staged(lambda frame: frame.update({{'rescale_intercept': -1024.0}}))
manifest = monai_worker.read_manifest(root)
volume, _affine = monai_worker.build_volume(root, manifest, numpy)
assert set(volume.ravel().tolist()) == {{7.0, 13.0, 19.0}}, (
    'an intercept without its slope is a truncated source, not a partial '
    f'transform, got {{sorted(set(volume.ravel().tolist()))}}'
)
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(ok, "half a rescale pair must not be applied: {text}");
}
