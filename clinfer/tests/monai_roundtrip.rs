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
#[test]
fn the_affine_slice_column_is_the_normal() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
root, _ = staged()
manifest = monai_worker.read_manifest(root)
ordered, spacing_z = monai_worker.plan_volume(manifest['frames'])
_index, _file, position, orientation, spacing = ordered[0]
affine = monai_worker.volume_affine(position, orientation, spacing, spacing_z)
axis = monai_worker.normal(orientation)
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
import numpy
root, document = staged()
monai_worker.run_task(root, lambda: None)
result = json.loads((root / 'result.json').read_text(encoding='utf-8'))
declared = {{entry['frame']: entry['file'] for entry in result['seg']['files']}}
assert sorted(declared) == sorted(frame['index'] for frame in document['frames']), declared

manifest = monai_worker.read_manifest(root)
ordered, spacing_z = monai_worker.plan_volume(manifest['frames'])
ranks = [entry[0] for entry in ordered]
assert ranks != sorted(ranks), f'the fixture must not already be in z order: {{ranks}}'

# The expected mask of each SOURCE frame, computed from that frame's own slice.
volume, _affine = monai_worker.build_volume(root, manifest, numpy)
segmenter = monai_worker.segmenter()
expected = segmenter.segment(volume, None)
for rank, (frame_index, _file, _pos, _ori, _spacing) in enumerate(ordered):
    got = (root / declared[frame_index]).read_bytes()
    want = monai_worker.pack_mask(expected[rank], numpy)
    assert got == want, (
        f'frame {{frame_index}} (z rank {{rank}}) was given a mask of '
        f'{{len(got)}} bytes that is not this slice\'s own mask'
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
