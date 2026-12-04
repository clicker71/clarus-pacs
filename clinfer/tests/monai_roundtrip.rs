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
//! - `protocol.version` is 2 - version 1 carried a bit-packed mask plane and
//!   version 2 carries one UNPACKED byte per pixel, and a v1 result is
//!   refused rather than read at a quarter of its real size;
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
        segment.category.code, "91723000",
        "CID 7150: Anatomical Structure (SNOMED CT)"
    );
    assert_eq!(segment.category.scheme, "SCT");
    assert!(!segment.category.meaning.is_empty());
    assert_eq!(
        segment.property_type.code, "78961009",
        "CID 4030: Spleen (SNOMED CT)"
    );
    assert_eq!(segment.property_type.scheme, "SCT");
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
        Some("monai_bundle_stub"),
        "the golden was produced by the SYNTHETIC stub, and the document says \
         so rather than naming a bundle that never ran"
    );
    assert_eq!(
        parsed.producer.model_version.as_deref(),
        Some("0.0.0-synthetic"),
        "the version marks the output as synthetic, so a reader downstream \
         cannot mistake it for inference"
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

/// The committed golden must be byte-identical across regenerations, so its
/// mask filenames carry a deterministic literal, not the daemon's per-run
/// uuid4 suffix. A random suffix would change the document every run and a
/// diff could never tell a schema drift from a name change.
#[test]
fn the_golden_mask_names_are_deterministic() {
    let parsed =
        schema::parse(GOLDEN.as_bytes(), DEFAULT_MAX_RESULT_BYTES).expect("the golden parses");
    let seg = parsed.seg.as_ref().expect("the golden carries a seg block");
    for file in &seg.files {
        assert_eq!(
            file.file,
            format!("mask-{:04}.golden.raw", file.frame - 1),
            "the golden mask name must be the deterministic literal"
        );
    }
}

/// `make_golden.py` is what produces the deterministic names above: it pins
/// the daemon's `_run_suffix` to a literal for the golden run only. The
/// runtime masks keep their unique uuid4 suffix (pinned by the test above);
/// only the committed document needs a fixed name.
#[test]
fn the_golden_script_pins_a_deterministic_suffix() {
    let source = std::fs::read_to_string(demo().join("make_golden.py")).expect("the golden script");
    assert!(
        source.contains("_run_suffix") && source.contains("\"golden\""),
        "make_golden must pin _run_suffix to the golden literal so the \
         committed document is byte-identical across runs"
    );
}

// ---------------------------------------------------------------------------
// The demo, run for real
// ---------------------------------------------------------------------------

/// The demo directory, from this crate's manifest directory.
fn demo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("abi/monai")
}

/// A path as a Python string literal.
///
/// Windows paths contain backslashes, which are escape characters inside a
/// Python literal: `D:\temp\run` would become a tab and a newline. The
/// generated snippets have to name real paths, so they are quoted here where
/// the escaping rule is explicit. The old `{workdir:?}` emitted Rust's
/// `\u{7f}` escape for a DEL byte, which Python does not parse.
fn python_literal(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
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

/// An interpreter that can run a plain-Python snippet (no numpy, no MONAI).
///
/// The resolver and SNOMED-consistency gates only `import monai_worker` and
/// read JSON/dicts; `monai_worker` imports numpy lazily, so they need a bare
/// `python`, not one that can import numpy. Gating them on `interpreter()`
/// would silently skip their contracts on a host that has python but no
/// numpy, which is exactly the refusal guarantee a release must keep.
fn plain_python() -> Option<PathBuf> {
    for candidate in ["python3", "python", "py"] {
        let probe = Command::new(candidate)
            .args(["-c", "import sys"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if probe.map(|status| status.success()).unwrap_or(false) {
            return Some(PathBuf::from(candidate));
        }
    }
    println!("skipped: no plain python interpreter here");
    None
}

/// An interpreter that can import the STL gate's own dependency as well as
/// numpy. `interpreter()` probes only numpy, so a machine with numpy but no
/// scikit-image would hand the STL gates an interpreter whose
/// `from skimage import measure` fails with an ImportError instead of a skip.
/// The gate's probe must check the gate's actual dependency.
fn stl_interpreter() -> Option<PathBuf> {
    for candidate in ["python3", "python", "py"] {
        let probe = Command::new(candidate)
            .args(["-c", "import numpy, skimage.measure"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if probe.map(|status| status.success()).unwrap_or(false) {
            return Some(PathBuf::from(candidate));
        }
    }
    println!(
        "skipped: no interpreter here can import the STL gate's dependencies \
         (numpy, skimage.measure)"
    );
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
    // The handoff pair is now the producer's only input, so a staged study
    // without it is one the daemon must (correctly) refuse. `manifest.json`
    // and `frames/` come along because clinfer's own side needs the manifest
    // and the mask gates read the source frames to derive an expectation
    // independently of the code under test.
    for entry in ["manifest.json", "frames", "volume.raw", "volume.json"] {
        let from = demo().join("fixtures").join(fixture).join(entry);
        if !from.exists() {
            // `study_no_geometry` has no handoff on purpose: a volume cannot
            // be assembled without geometry, so its absence IS the fixture.
            continue;
        }
        let to = into.join(entry);
        let meta = std::fs::metadata(&from).expect("fixture entry");
        if meta.is_dir() {
            std::fs::create_dir_all(&to).expect("frames directory");
            for file in std::fs::read_dir(&from).expect("frames") {
                let file = file.expect("frame entry");
                std::fs::copy(file.path(), to.join(file.file_name())).expect("frame copy");
            }
        } else {
            std::fs::copy(&from, &to).expect("fixture file copy");
        }
    }
}

/// The daemon, started against a private config so it shares no socket with
/// a daemon an operator may already be running.
struct Daemon {
    child: Child,
    config: Scratch,
}

/// Whether a connect to the daemon's Unix socket succeeds.
///
/// A filesystem socket exists at `bind()` time, before `listen()`, so its
/// presence is not readiness. `connect()` is: it fails against a
/// bound-but-not-listening socket and succeeds only once the daemon accepts,
/// which is the gate the Windows arm gets from `TcpStream::connect`.
#[cfg(unix)]
fn unix_socket_accepts(path: &Path) -> bool {
    use std::os::unix::net::UnixStream;
    UnixStream::connect(path).is_ok()
}

#[cfg(not(unix))]
fn unix_socket_accepts(_path: &Path) -> bool {
    false
}

/// A loopback port the OS just handed out, so two daemons started by parallel
/// tests never race on one fixed health port. The daemon binds the health
/// endpoint synchronously (a taken port is now a fatal startup error), so a
/// shared default would make the second concurrent daemon refuse to start.
fn free_loopback_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("a free loopback port")
        .local_addr()
        .expect("the port")
        .port()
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
            // The stub is SYNTHETIC and the daemon now requires an explicit
            // opt-in, which is exactly what a test wants to state.
            .env("SEGMENTER_MODULE", "monai_bundle_stub")
            .env("MONAI_DEMO_SYNTHETIC", "1")
            .env("MONAI_HEALTH_PORT", free_loopback_port().to_string())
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
            // The REAL readiness test is a connect, not a file's existence: a
            // socket file appears at bind() time, before `listen()` and before
            // the model loads, so a test that raced on the file could connect
            // to a listener that refuses. A failed connect is the "not yet".
            if cfg!(windows) && port_file.is_file() {
                let port: u16 = std::fs::read_to_string(&port_file)
                    .ok()
                    .and_then(|text| text.trim().parse().ok())
                    .unwrap_or(0);
                if port != 0 && std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                    return;
                }
            }
            if !cfg!(windows) && unix_socket_accepts(&socket_file) {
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
    // Each mask is checked against the frame its own declaration names, so a
    // permutation of the same three payloads cannot pass.
    assert_continuous_4x4_masks(workdir.path());
}

/// The 4x4 fixture's masks are UNPACKED 0/1 planes - sixteen bytes, one per
/// pixel - and each mask must be the one its DECLARED frame reference names.
///
/// The producer no longer packs: it writes a byte per pixel and clinfer packs
/// the bits (PS3.5 8.1) when it writes the SEG. So the FILE is sixteen bytes
/// and the SET PIXELS are the ones that used to become 0x20, 0x60 and 0xE0.
///
/// The stub fills the inner quarter's first row of a 4x4 slice, starting at
/// pixel 5 in raster order: a 1, 2 or 3-pixel run. The fixture's slices are
/// plates at 7, 13 and 19, so the stub paints 1, 2 and 3 markers.
/// `result.seg.json` declares which mask belongs to which frame - `files[].
/// file` beside `files[].frame` - so the check is per DECLARATION, not over
/// the set of payloads: comparing sets accepts any permutation of the same
/// three patterns, which is exactly the mask/frame mix-up this gate catches.
fn assert_continuous_4x4_masks(workdir: &Path) {
    // The set pixels each SOURCE frame's mask must carry, as flat indices of
    // the 4x4 frame. The manifest's `index` is the 1-based source frame, and
    // the fixture's frames hold 13, 7 and 19 in that order (0000.raw = 13),
    // so frame 1 gets two markers, frame 2 one and frame 3 three.
    const BY_FRAME: [(u32, &[usize]); 3] = [(1, &[5, 6]), (2, &[5]), (3, &[5, 6, 7])];
    let document = std::fs::read(workdir.join("result.json")).expect("the daemon wrote a result");
    let parsed = schema::parse(&document, DEFAULT_MAX_RESULT_BYTES).expect("the result parses");
    let seg = parsed.seg.expect("seg");
    assert_eq!(seg.files.len(), FRAMES, "one mask per source frame");
    for file in &seg.files {
        let expected = BY_FRAME
            .iter()
            .find(|(frame, _)| *frame == file.frame)
            .unwrap_or_else(|| panic!("frame {} is not one the fixture declares", file.frame))
            .1;
        let mask = std::fs::read(workdir.join(&file.file))
            .unwrap_or_else(|error| panic!("{} is declared but unreadable: {error}", file.file));
        assert_eq!(
            mask.len(),
            16,
            "a 4x4 UNPACKED plane is one byte per pixel = 16 bytes; the 2-byte \
             bit-packed form is clinfer's to produce, not the producer's"
        );
        assert!(
            mask.iter().all(|value| *value < 2),
            "{}: an unpacked plane is 0 or 1, found {:?}",
            file.file,
            mask
        );
        let set: Vec<usize> = mask
            .iter()
            .enumerate()
            .filter(|(_, value)| **value != 0)
            .map(|(index, _)| index)
            .collect();
        assert_eq!(
            set, expected,
            "{} is declared for frame {}, so its set pixels must be {expected:?}, not {set:?}",
            file.file, file.frame
        );
    }
}

/// Gate G3: a study whose frames carry no Image Plane attributes never reaches
/// the producer at all, because clinfer cannot assemble a volume from it.
///
/// The geometry guard MOVED in this migration: it was `plan_volume`'s in
/// Python and is now `assemble_volume`'s in Rust, where it refuses with
/// `MissingGeometry` naming the attribute. The producer sees the consequence
/// rather than the cause - no `volume.json` - so this test now pins the seam
/// that remains on the producer's side: a directory with no handoff is refused
/// with a non-zero exit and writes no result. The geometry refusal itself is
/// pinned by `abi_volume`'s `MissingGeometry` cases, which is where the rule
/// lives now.
#[test]
fn a_study_with_no_volume_handoff_is_refused_with_a_non_zero_exit() {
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
        stderr.contains("ERROR") && stderr.contains("volume.json"),
        "the refusal names the missing handoff, got: {stderr}"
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
    // The whole numeric token, exponent included: `3e1` is 30, but a scan
    // that stops at the first non-digit/non-dot reads 3, so a value spelled
    // with an exponent would drift past this check unnoticed.
    let literal: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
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
/// Wait for a snippet child, bounded by a timeout, and return
/// `(success, combined stdout+stderr)`.
///
/// The child's stdout and stderr are FILES, not pipes, so a diagnostic that
/// fills the pipe cannot block the child before it exits (the old loop then
/// killed it at the deadline and reported a timeout instead of the
/// diagnostic). A snippet that hangs - a deadline regression in the code
/// under test - would otherwise hold `.output()` forever and burn a CI slot.
/// Kill, reap, and report the hang WITH the captured output so the gate
/// fails with the diagnostic instead of a bare timeout.
fn bounded_output(mut child: Child, out: &Path, err: &Path) -> (bool, String) {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            let _ = child.wait().expect("reap");
            let mut text = std::fs::read_to_string(out).unwrap_or_default();
            text.push_str(&std::fs::read_to_string(err).unwrap_or_default());
            return (status.success(), text);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            let mut text = std::fs::read_to_string(out).unwrap_or_default();
            text.push_str(&std::fs::read_to_string(err).unwrap_or_default());
            return (
                false,
                format!("the snippet did not finish within 180 s; the process was killed\n{text}"),
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Spawn a snippet whose stdout/stderr go to files in `scratch`.
fn spawn_snippet(python: &Path, dir: &Path, body: &str, scratch: &Scratch) -> Child {
    let out = std::fs::File::create(scratch.path().join("stdout.txt")).expect("stdout capture");
    let err = std::fs::File::create(scratch.path().join("stderr.txt")).expect("stderr capture");
    Command::new(python)
        // `-B` stops the snippet's imports from writing `__pycache__` into the
        // checkout; dropping PYTHONOPTIMIZE keeps the snippets' asserts live
        // even on a host that set it.
        .args(["-B", "-c", body])
        .current_dir(dir)
        // Pinned for the same reason `Daemon::start` pins it: these gates
        // import the daemon module, and an ambient variable on the test host
        // must not switch them onto a torch adapter they cannot run.
        .env("SEGMENTER_MODULE", "monai_bundle_stub")
        .env("MONAI_DEMO_SYNTHETIC", "1")
        // The snippet's `staged()` helper creates its per-gate directories
        // under THIS directory, so the Rust-owned `Scratch` removes them on
        // both a normal exit and a timeout kill (`os._exit` skips atexit).
        .env("CLINFER_GATE_SCRATCH", scratch.path())
        .env_remove("PYTHONOPTIMIZE")
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .spawn()
        .expect("python runs")
}

fn python_snippet(python: &Path, body: &str) -> (bool, String) {
    let scratch = Scratch::new("snippet");
    let child = spawn_snippet(python, &demo(), body, &scratch);
    bounded_output(
        child,
        &scratch.path().join("stdout.txt"),
        &scratch.path().join("stderr.txt"),
    )
}

/// The gate snippet's prologue: the daemon module, a manifest reader, and a
/// helper that copies `study_ok` into a scratch directory with `edit()` applied
/// to each frame before it is written.
const PROLOGUE: &str = r#"
import atexit, json, os, pathlib, shutil, sys, tempfile
sys.path.insert(0, '.')
import monai_worker

_STAGED = []

def staged(edit=None):
    """Copy the fixture into a scratch directory and return `(root, document)`.

    The directory is created UNDER the Rust-owned scratch directory the harness
    passes in `CLINFER_GATE_SCRATCH`, so a timeout kill that skips `atexit`
    (the harness kills with `os._exit` on some paths) still leaves the tree
    somewhere the harness removes. `atexit` remains as the in-process backstop.
    """
    root = pathlib.Path(
        tempfile.mkdtemp(prefix='monai-gate-', dir=os.environ.get('CLINFER_GATE_SCRATCH'))
    )
    _STAGED.append(root)
    source = pathlib.Path('fixtures/study_ok')
    shutil.copytree(source, root, dirs_exist_ok=True)
    document = json.loads((root / 'manifest.json').read_text(encoding='utf-8'))
    if edit:
        for frame in document['frames']:
            edit(frame)
    (root / 'manifest.json').write_text(json.dumps(document), encoding='utf-8')
    return root, document

@atexit.register
def _cleanup_staged():
    for root in _STAGED:
        shutil.rmtree(root, ignore_errors=True)

def expect_refusal(fn, needle):
    try:
        fn()
    except monai_worker.TaskError as error:
        assert needle in str(error), f'expected {needle!r} in {error!r}'
        return
    raise AssertionError(f'the task was accepted; {needle!r} was not enforced')
"#;

/// B2: the producer writes UNPACKED 0/1 planes - one byte per pixel - and
/// clinfer owns the PS3.5 8.1 packing.
///
/// This is the migration's central claim about the mask, so the gate is on the
/// FILE the producer writes rather than on the SEG object: a 4x4 frame is
/// sixteen bytes of 0 or 1, not the two bytes a bit-packed plane would be. If
/// the producer went back to packing, the file would be short and the byte
/// values would not be 0/1.
#[test]
fn the_producer_writes_unpacked_zero_or_one_planes() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
root, document = staged()
monai_worker.run_task(root, lambda: None)
result = json.loads((root / 'result.json').read_text(encoding='utf-8'))
declared = {{entry['frame']: entry['file'] for entry in result['seg']['files']}}
assert len(declared) == len(result['seg']['files']), (
    f'result.json declares a frame more than once: {{result["seg"]["files"]}}'
)
assert sorted(declared) == sorted(frame['index'] for frame in document['frames']), declared
for frame_index, name in sorted(declared.items()):
    raw = (root / name).read_bytes()
    # A 4x4 frame is FOUR BYTES a bit-packed plane and SIXTEEN unpacked. The
    # size is the assertion that the packing moved; the values say the plane
    # is 0/1 rather than some other byte encoding.
    assert len(raw) == 16, (
        f'frame {{frame_index}} mask is {{len(raw)}} bytes; an unpacked 4x4 plane '
        f'is 16 bytes (a bit-packed one would be 2, which is what this producer '
        f'no longer writes)'
    )
    assert set(raw) <= {{0, 1}}, (
        f'frame {{frame_index}} mask holds {{sorted(set(raw))}}; an unpacked plane '
        f'is one byte per pixel valued 0 or 1'
    )
print('unpacked', sorted(declared))
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "the producer must write unpacked 0/1 planes, got: {text}"
    );
}

/// B2: `seg.files[].frame` names the SOURCE frame, taken from
/// `volume.json["frames"]`, and the mask CONTENT is that frame's own slice.
///
/// The fixture's manifest order is deliberately not z order (z ranks are
/// manifest frames 3, 1, 2), so a producer that numbered the files by z rank
/// would attach every mask to the wrong image. The check is on content
/// against an expectation derived INDEPENDENTLY of the daemon: the plates are
/// 7, 13 and 19, and the stub paints one, two or three pixels accordingly, so
/// each source frame's mask is known without asking the code under test.
#[test]
fn masks_are_written_for_their_source_frames_not_their_z_rank() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
root, document = staged()
monai_worker.run_task(root, lambda: None)
result = json.loads((root / 'result.json').read_text(encoding='utf-8'))
declared = {{entry['frame']: entry['file'] for entry in result['seg']['files']}}
assert len(declared) == len(result['seg']['files']), (
    f'result.json declares a frame more than once: {{result["seg"]["files"]}}'
)
assert sorted(declared) == sorted(frame['index'] for frame in document['frames']), declared

# The handoff's own order, which is what the producer must honour.
handoff = json.loads((root / 'volume.json').read_text(encoding='utf-8'))
ranks = handoff['frames']
assert ranks != sorted(ranks), f'the fixture must not already be in z order: {{ranks}}'

by_file = {{frame['file']: frame for frame in document['frames']}}
PLATE = {{7.0: 1, 13.0: 2, 19.0: 3}}
for rank, frame_index in enumerate(ranks):
    name = next(
        entry['file'] for entry in document['frames'] if entry['index'] == frame_index
    )
    frame = by_file[name]
    raw = (root / 'frames' / name).read_bytes()
    samples = [raw[i] | (raw[i + 1] << 8) for i in range(0, len(raw), 2)]
    mean = sum(samples) / len(samples)
    assert mean in PLATE, f'{{name}} is a plate at {{mean}}, not one of {{sorted(PLATE)}}'
    marked = PLATE[mean]
    # The stub paints the inner quarter's first row, so pixels
    # (rows//4)*width + width//4 .. +marked-1 of the FLATTENED frame.
    flat = [0] * (frame['height'] * frame['width'])
    first = (frame['height'] // 4) * frame['width'] + frame['width'] // 4
    for step in range(marked):
        flat[first + step] = 1
    got = list((root / declared[frame_index]).read_bytes())
    assert got == flat, (
        f'frame {{frame_index}} (z rank {{rank}}, plate {{mean}}) holds {{got}}, '
        f'the independent expectation is {{flat}}'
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

/// B2: the two source-frame families agree. The producer names files by the
/// handoff's `frames`, and `result.json` must declare exactly those - a
/// producer that wrote the right bytes under the wrong names, or declared a
/// frame it did not write, is refused by clinfer's own completeness gate.
#[test]
fn the_declared_frames_are_the_handoffs_frames() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
root, document = staged()
monai_worker.run_task(root, lambda: None)
result = json.loads((root / 'result.json').read_text(encoding='utf-8'))
handoff = json.loads((root / 'volume.json').read_text(encoding='utf-8'))
declared = [entry['frame'] for entry in result['seg']['files']]
assert declared == sorted(handoff['frames']), (
    f'result.json declares {{declared}}, the handoff names {{sorted(handoff["frames"])}}'
)
for entry in result['seg']['files']:
    assert (root / entry['file']).is_file(), f'{{entry["file"]}} is declared but absent'
print('declared', declared)
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "result.json must declare exactly the handoff's frames, got: {text}"
    );
}

/// B1: the producer refuses a handoff that is not on the source grid.
///
/// The bundle returns its mask on the source grid because its own inverse pass
/// brings it back, so a producer handed a resampled volume would have to undo
/// that resampling itself. `grid` is the producer's declaration of what it was
/// given, and anything but "source" is refused rather than assumed.
#[test]
fn a_handoff_on_another_grid_is_refused() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
root, _document = staged()
path = root / 'volume.json'
document = json.loads(path.read_text(encoding='utf-8'))
document['grid'] = 'bundled'
path.write_text(json.dumps(document), encoding='utf-8')
expect_refusal(lambda: monai_worker.run_task(root, lambda: None), 'grid')
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "a handoff declaring another grid must be refused, got: {text}"
    );
}

/// B1: a handoff whose raw file does not match its declared shape is refused.
///
/// The pair is written together, so a size mismatch means a stale or
/// hand-edited directory. Reshaping a short buffer raises ValueError with no
/// explanation, so the check is explicit and names both sizes.
#[test]
fn a_handoff_whose_raw_file_disagrees_with_its_shape_is_refused() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
root, _document = staged()
path = root / 'volume.raw'
raw = path.read_bytes()
path.write_bytes(raw[:-4])
expect_refusal(lambda: monai_worker.run_task(root, lambda: None), 'bytes')
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "a truncated volume.raw must be refused by name, got: {text}"
    );
}

/// B1: the geometry rules the producer used to own are GONE from it.
///
/// Not a behaviour test but a structural one, and deliberately so: the point
/// of the migration is that these rules exist once. A helper that reappeared
/// here would be a second implementation that no gate would catch by
/// behaviour alone, because both copies would agree until one was edited.
#[test]
fn the_producer_no_longer_carries_the_geometry_rules() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import sys
sys.path.insert(0, '.')
import monai_worker

retired = [
    'plan_volume', 'volume_affine', 'to_ras_affine', 'from_ras_affine',
    'check_orientation', 'check_pixel_spacing', 'same_orientation',
    'modality_lut', 'frame_geometry', 'build_volume', 'pack_mask',
    'normal', 'unit', 'numbers',
]
still_there = [name for name in retired if hasattr(monai_worker, name)]
assert not still_there, (
    f'the geometry and packing rules moved to clinfer; these are still defined in '
    f'the producer: {still_there}'
)
print('retired', len(retired))
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "the producer must not keep a second copy of the geometry rules, got: {text}"
    );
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
workdir = {workdir}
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
        workdir = python_literal(&workdir.path().to_string_lossy())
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

# One consistent start: the clock is read BEFORE the connect, so the measured
# interval covers the whole exchange and not just the part after the socket
# came up. The slack below absorbs scheduling and the loopback round trip;
# without it a 29.9 s close against a 30 s deadline reported as a failure.
started = time.monotonic()
if os.name != 'nt':
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(120.0)
    sock.connect(str(pathlib.Path('monai_worker.sock')))
else:
    port = int(pathlib.Path('monai_worker.port').read_text(encoding='utf-8').strip())
    sock = socket.create_connection(('127.0.0.1', port), timeout=120.0)
# Connect and say nothing: the daemon must hang up on its own.
sock.settimeout(monai_worker.LINE_DEADLINE_SECS + 60.0)
try:
    reply = b''
    while not reply.endswith(b'\n'):
        chunk = sock.recv(4096)
        if not chunk:
            break
        reply += chunk
    # The refusal must be followed by the daemon CLOSING the connection, not
    # just sending the line and waiting for the client's EOF: a daemon that
    # hangs on would still pass the line check. Keep reading until the
    # server closes (recv returns b''), within the deadline already set.
    while True:
        chunk = sock.recv(4096)
        if not chunk:
            break
finally:
    sock.close()
elapsed = time.monotonic() - started
assert reply.startswith(b'ERROR'), f'the silent connection got {{reply!r}}, not a refusal'
# The close must not come EARLIER than the deadline either: a daemon that hung
# up instantly would leave the peer's request unread for no reason.
slack = 2.0
assert elapsed >= monai_worker.LINE_DEADLINE_SECS - slack, (
    f'closed after {{elapsed:.2f}}s, before the {{monai_worker.LINE_DEADLINE_SECS}}s '
    'deadline'
)
assert elapsed <= monai_worker.LINE_DEADLINE_SECS + 10.0, (
    f'closed after {{elapsed:.2f}}s, well past the deadline: the wait is not bounded'
)

# And the loop is still serving: the next client completes a task.
workdir = {workdir}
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
        workdir = python_literal(&workdir.path().to_string_lossy())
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
reject = monai_worker.reject_mask

# The correct shape, dtype and values pass.
reject(numpy.zeros((3, 4, 4), dtype=numpy.uint8), (3, 4, 4), 3)
reject(numpy.zeros((3, 4, 4), dtype=bool), (3, 4, 4), 3)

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

# A float mask has the right shape but the wrong dtype: `tobytes()` would
# write four bytes per pixel where the reader expects one.
message = refusal(numpy.zeros((3, 4, 4), dtype=numpy.float32), (3, 4, 4), 3)
assert 'dtype' in message and 'monai_bundle_stub' in message, message

# A uint8 mask with a value other than 0/1 names the offending pixel and the
# bundle, so the operator can tell whose output it was.
bad = numpy.zeros((3, 4, 4), dtype=numpy.uint8)
bad[1, 2, 3] = 2
message = refusal(bad, (3, 4, 4), 3)
assert 'value 2' in message and 'pixel (1, 2, 3)' in message, message
assert 'monai_bundle_stub' in message, message
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "a mask on the bundle's own grid must be refused, got: {text}"
    );
}

/// The refusal path must find ONE invalid voxel without materialising every
/// invalid index. `flatnonzero` builds the whole index array first (~104
/// million indices, ~800 MiB on a 512x512x400 mask of 2s) before `[0]` keeps
/// one; `argmax` on the bool mask returns the first True without that array.
#[test]
fn the_invalid_mask_finder_does_not_materialise_all_indices() {
    let source = std::fs::read_to_string(demo().join("monai_worker.py")).expect("daemon source");
    assert!(
        source.contains("numpy.argmax(invalid)"),
        "reject_mask must use argmax, which returns the first invalid flat \
         index without building the whole index array"
    );
    assert!(
        !source.contains("numpy.flatnonzero"),
        "flatnonzero materialises every invalid index just to keep one"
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
        // Bounded, because a regression that ACCEPTS this config makes the
        // daemon LISTEN - and `.output()` would then wait forever for a process
        // that never exits. The gate has to fail with a message, not hang.
        let mut child = Command::new(&python)
            .arg(scratch.path().join("monai_worker.py"))
            .current_dir(scratch.path())
            .env("SEGMENTER_MODULE", "monai_bundle_stub")
            .env("MONAI_DEMO_SYNTHETIC", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("daemon starts");
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                break status;
            }
            if Instant::now() > deadline {
                // Kill, reap, and report: a daemon still running after 30 s
                // has accepted a config it was supposed to refuse.
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "a worker.conf of {settings:?} left the daemon RUNNING after 30 s: \
                     it accepted a configuration it must refuse"
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut stderr = String::new();
        if let Some(mut handle) = child.stderr.take() {
            use std::io::Read as _;
            let _ = handle.read_to_string(&mut stderr);
        }
        assert!(
            !status.success(),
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

/// P1: a keepalive flood cannot hold the only listener.
///
/// This exercises the REAL path: `serve_connection` over a socket pair, with a
/// peer that sends one KEEPALIVE just before every per-line deadline and never
/// sends WORKDIR. The per-line timer restarts on each of those, so only the
/// phase deadline can cut it off - and the test would otherwise pass by
/// handing `read_line` an already-expired deadline, which proves the branch
/// exists but not that `serve_connection` ever reaches it.
///
/// The phase is shortened for the run so the gate does not wait a minute.
#[test]
fn a_keepalive_flood_is_cut_off_by_the_phase_deadline() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import os, socket, sys, threading, time
sys.path.insert(0, '.')
import monai_worker

# Two seconds of phase; the peer drips a keepalive every 0.4 s, so the
# per-line deadline never expires but the phase does.
monai_worker.REQUEST_PHASE_SECS = 2.0

LISTENER = socket.socket()
LISTENER.bind(('127.0.0.1', 0))
LISTENER.listen(1)
client_sock = socket.create_connection(LISTENER.getsockname(), timeout=20.0)
server_sock, _ = LISTENER.accept()

stop = threading.Event()
sent = [0]

# An INDEPENDENT deadline, owned by this process rather than the code under
# test. If the phase deadline regresses, `serve_connection` never returns and
# a gate that hangs is worse than one that fails: it holds a CI slot until
# the runner gives up. The watchdog aborts with a message naming the
# regression.
def watchdog():
    limit = monai_worker.REQUEST_PHASE_SECS * 4.0
    if not stop.wait(limit):
        print(
            f'serve_connection did not return within {limit:.1f}s: the phase '
            'deadline is not cutting the keepalive flood off',
            file=sys.stderr,
        )
        sys.stderr.flush()
        os._exit(86)


threading.Thread(target=watchdog, daemon=True).start()

def flood():
    # Well inside LINE_DEADLINE_SECS (30 s), so the per-line timer always
    # restarts; far enough apart to let the server block on `recv` each time.
    while not stop.is_set():
        try:
            client_sock.sendall(b'KEEPALIVE\n')
            sent[0] += 1
            time.sleep(0.4)
        except OSError:
            return

thread = threading.Thread(target=flood, daemon=True)
thread.start()

started = time.monotonic()
monai_worker.serve_connection(monai_worker.Client(server_sock))
elapsed = time.monotonic() - started
stop.set()

# The verdict the peer actually receives must be the refusal, and it must
# arrive at the PHASE deadline rather than the line deadline.
client_sock.settimeout(5.0)
reply = b''
try:
    while not reply.endswith(b'\n'):
        chunk = client_sock.recv(4096)
        if not chunk:
            break
        reply += chunk
except OSError:
    pass
client_sock.close()
LISTENER.close()

assert reply.startswith(b'ERROR'), f'the flood got {reply!r}, not a refusal'
assert b'no complete request' in reply, reply
assert elapsed <= monai_worker.REQUEST_PHASE_SECS + 3.0, (
    f'the phase ran {elapsed:.1f}s against a {monai_worker.REQUEST_PHASE_SECS}s '
    f'budget after {sent[0]} keepalives: the per-line timer is restarting '
    'without a phase bound'
)
# The verdict must NOT have arrived at the first keepalive: a refusal after
# one keepalive proves the per-line path, not that the phase deadline ever
# ended the wait. Several keepalives and a run close to the phase budget are
# the evidence the phase bound is what cut the flood off.
assert sent[0] >= 2, (
    f'the flood sent only {sent[0]} keepalive(s); the phase deadline must be '
    'what ends it, not the first line'
)
assert elapsed >= monai_worker.REQUEST_PHASE_SECS * 0.5, (
    f'the phase ended after {elapsed:.2f}s against a {monai_worker.REQUEST_PHASE_SECS}s '
    'budget; ending at the first keepalive would prove nothing about the phase'
)
print('ok', round(elapsed, 2), sent[0], reply.split(b'\n')[0][:60])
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
import os, socket, sys, threading
sys.path.insert(0, '.')
import monai_worker

LISTENER = socket.socket()
LISTENER.bind(('127.0.0.1', 0))
LISTENER.listen(1)
client_sock = socket.create_connection(LISTENER.getsockname(), timeout=10.0)
server_sock, _ = LISTENER.accept()

# An INDEPENDENT deadline for the close below: if the drain deadline regresses
# to a per-recv timeout, `close_gracefully` never returns and this gate hangs
# until the harness kill. The watchdog aborts with the regression named.
stop = threading.Event()

def watchdog():
    limit = monai_worker.CLOSE_DRAIN_SECS * 4.0
    if not stop.wait(limit):
        print(
            f'close_gracefully did not return within {limit:.1f}s: the drain '
            'deadline is not bounding the close',
            file=sys.stderr,
        )
        sys.stderr.flush()
        os._exit(86)


threading.Thread(target=watchdog, daemon=True).start()

client_sock.sendall(b'KEEPALIVE\nKEEPALIVE\nKEEPALIVE\n')
client = monai_worker.Client(server_sock)
# Leave the keepalives UNREAD in the buffer, then answer and close through the
# daemon's own close path.
client.send('OK')
monai_worker.close_gracefully(client.sock)
stop.set()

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
import os, socket, sys, threading, time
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

# An INDEPENDENT deadline, owned by this process rather than the code under
# test. If the drain regresses to a per-recv timeout it never returns, and a
# gate that hangs is worse than one that fails: it holds a CI slot until the
# runner gives up and reports nothing. The watchdog aborts the process with a
# message that says which regression happened.
def watchdog():
    limit = monai_worker.CLOSE_DRAIN_SECS * 4.0
    if not stop.wait(limit):
        print(
            f'the drain did not return within {limit:.1f}s: the deadline is '
            'being reset by the peer (a per-recv timeout regression)',
            file=sys.stderr,
        )
        sys.stderr.flush()
        os._exit(86)


threading.Thread(target=watchdog, daemon=True).start()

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
    assert!(
        !text.contains("did not return within"),
        "the drain hung: {text}"
    );
}

/// Run a Python snippet with `dir` as the working directory.
fn python_snippet_in(python: &Path, dir: &Path, body: &str) -> (bool, String) {
    let scratch = Scratch::new("snippet");
    let child = spawn_snippet(python, dir, body, &scratch);
    bounded_output(
        child,
        &scratch.path().join("stdout.txt"),
        &scratch.path().join("stderr.txt"),
    )
}

// ---------------------------------------------------------------------------
// Segment resolver: the 11-branch pipeline over the loaded bundle's contract
// ---------------------------------------------------------------------------

/// The repo-root `tmp/` directory, where the 12 real `metadata.json` files
/// were fetched during the output-format audit. `tmp/` is gitignored (a
/// scratch area), so a clean checkout may not have them - the gate skips
/// with the reason instead of failing a machine that never fetched them.
fn gate_a_metadata_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the repo root above clinfer/")
        .join("tmp")
}

/// Whether any `md_*.json` fixture is present for the 12-bundle gate.
fn has_gate_a_metadata(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries
        .filter_map(Result::ok)
        .any(|entry| entry.file_name().to_string_lossy().starts_with("md_"))
}

/// Gate A (resolver branches 1-6) against the 12 real `metadata.json` files:
/// exactly 5 ACCEPT and 7 REFUSE, each refusal carrying the exact reason.
///
/// The five Gate-A-accepted bundles would all refuse at branch 7 ("not
/// configured") until their cards are filled, so this gate fills a card for
/// each from its OWN `channel_def` - the structured block is the only input,
/// never `label_classes`/`pred_classes` prose.
#[test]
fn the_12_bundle_resolver_accepts_5_and_refuses_7() {
    let Some(python) = plain_python() else { return };
    let tmp_dir = gate_a_metadata_dir();
    if !has_gate_a_metadata(&tmp_dir) {
        println!(
            "skipped: the 12 metadata.json fixtures are not in {tmp_dir:?} \
             (tmp/ is gitignored; fetched by the architect)"
        );
        return;
    }
    let body = format!(
        r#"
import json, pathlib, sys
sys.path.insert(0, '.')
import monai_worker

tmp_dir = pathlib.Path({tmp_dir})
paths = sorted(tmp_dir.glob('md_*.json'))
if not paths:
    print('skipped: no md_*.json under', tmp_dir)
    raise SystemExit(0)

def card_for(document):
    ndf = document.get('network_data_format')
    if not isinstance(ndf, dict):
        return None
    out = ((ndf.get('outputs') or {{}}).get('pred')) or {{}}
    cd = out.get('channel_def')
    if not isinstance(cd, dict):
        return None
    labels = {{}}
    for value in cd.values():
        if value.strip().lower() not in monai_worker.BACKGROUND:
            labels[value] = {{'code': '0', 'scheme': 'SCT', 'meaning': value}}
    return {{'interactive': False, 'input_geometry': 'volume_3d', 'labels': labels}}

accepted = []
refused = {{}}
for path in paths:
    name = path.stem[3:]
    document = json.loads(path.read_text(encoding='utf-8-sig'))
    entry = card_for(document)
    card = {{name: entry}} if entry is not None else {{}}
    try:
        monai_worker.segments_from_channel_def(document, card, name)
        accepted.append(name)
    except monai_worker.TaskError as error:
        refused[name] = str(error)

expected_accept = [
    'mindgrab',
    'pathology_nuclick_annotation',
    'spleen_deepedit_annotation',
    'ventricular_short_axis_3label',
    'wholeBrainSeg_Large_UNEST_segmentation',
]
expected_refuse = {{
    'maisi_ct_generative': 'bundle declares no contract',
    'breast_density_classification': 'format=labels not encodable',
    'lung_nodule_ct_detection': 'format=dict not encodable',
    'mednist_reg': 'format=magnitude not encodable',
    'pathology_tumor_detection': 'format=classification not encodable',
    'valve_landmarks': 'format=points not encodable',
    'vista2d': 'segmentation with no channel_def',
}}

assert sorted(accepted) == sorted(expected_accept), (accepted, refused)
assert sorted(refused) == sorted(expected_refuse), (accepted, refused)
for name, needle in expected_refuse.items():
    assert needle in refused[name], (name, needle, refused[name])

print('accepted', len(accepted), 'refused', len(refused))
"#,
        tmp_dir = python_literal(&tmp_dir.to_string_lossy())
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "the resolver must report 5 ACCEPT / 7 REFUSE on the 12 real \
         metadata.json, got: {text}"
    );
}

/// Branches 1-4 (and the defensive non-object guards) refuse BY NAME with no
/// dependency on the gitignored `tmp/md_*.json` fixtures: a clean checkout
/// and CI must still prove a contract-less or non-segmentation bundle is
/// refused, never fabricated into a segment.
#[test]
fn the_resolver_refuses_contractless_and_non_segmentation_metadata() {
    let Some(python) = plain_python() else { return };
    let body = r#"
import sys
sys.path.insert(0, '.')
import monai_worker

SPLEEN = {'code': '78961009', 'scheme': 'SCT', 'meaning': 'Spleen'}
CARD = {'demo': {'interactive': False, 'input_geometry': 'volume_3d', 'labels': {'spleen': SPLEEN}}}

def refuse(metadata, needle):
    try:
        monai_worker.segments_from_channel_def(metadata, CARD, 'demo')
    except monai_worker.TaskError as error:
        assert needle in str(error), f'expected {needle!r} in {error!r}'
        return
    raise AssertionError(f'accepted; {needle!r} was not enforced')

def wrap(pred):
    return {'network_data_format': {'outputs': {'pred': pred}}}

# branch 1: no network_data_format at all.
refuse({}, 'no network_data_format')

# branch 1 defensive: outputs.pred is a list, not an object.
refuse({'network_data_format': {'outputs': {'pred': []}}}, 'not an object')

# branch 1 defensive: outputs is a list, not an object.
refuse({'network_data_format': {'outputs': []}}, 'not an object')

# branch 2: outputs.pred.format absent.
refuse(wrap({'spatial_shape': [128, 128, 128]}), 'outputs.pred.format absent')

# branch 3: a non-segmentation format refuses by name, never fabricated.
refuse(wrap({'format': 'labels', 'spatial_shape': [128, 128, 128]}), 'format=labels not encodable')

# branch 4: segmentation with no channel_def.
refuse(wrap({'format': 'segmentation', 'spatial_shape': [128, 128, 128]}), 'no channel_def')

# channel_def keys that are not channel indices.
refuse(
    wrap({'format': 'segmentation', 'num_channels': 2, 'spatial_shape': [128, 128, 128],
          'channel_def': {'a': 'background', '1': 'spleen'}}),
    'keys are not channel indices',
)

print('ok')
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "branches 1-4 must refuse a contract-less or non-segmentation bundle \
         by name without the gitignored fixtures, got: {text}"
    );
}

/// Branch 5: `num_channels` and `channel_def` are both structured fields, so
/// a disagreement is a contradiction, never a choice of one over the other.
#[test]
fn the_resolver_refuses_a_num_channels_contradiction() {
    let Some(python) = plain_python() else { return };
    let body = r#"
import sys
sys.path.insert(0, '.')
import monai_worker

metadata = {
    'network_data_format': {
        'outputs': {
            'pred': {
                'format': 'segmentation',
                'num_channels': 2,
                'spatial_shape': [128, 128, 128],
                'channel_def': {'0': 'background'},
            }
        }
    }
}
card = {
    'demo': {
        'interactive': False,
        'input_geometry': 'volume_3d',
        'labels': {'spleen': {'code': '78961009', 'scheme': 'SCT', 'meaning': 'Spleen'}},
    }
}
try:
    monai_worker.segments_from_channel_def(metadata, card, 'demo')
except monai_worker.TaskError as error:
    assert 'bundle contradicts itself' in str(error), str(error)
else:
    raise AssertionError('num_channels=2 with one channel_def entry was accepted')
print('ok')
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "a num_channels/channel_def disagreement must be refused as a \
         contradiction, got: {text}"
    );
}

/// Branch 6: the ONLY shape check that survives is "every axis is an
/// integer". A non-integer axis is refused; a 2D integer shape is ACCEPTED,
/// which is what proves the old rank gate (len == 3) is gone.
#[test]
fn the_resolver_requires_an_integer_spatial_shape() {
    let Some(python) = plain_python() else { return };
    let body = r#"
import sys
sys.path.insert(0, '.')
import monai_worker

def metadata_with(shape):
    return {
        'network_data_format': {
            'outputs': {
                'pred': {
                    'format': 'segmentation',
                    'num_channels': 2,
                    'spatial_shape': shape,
                    'channel_def': {'0': 'background', '1': 'spleen'},
                }
            }
        }
    }

card = {
    'demo': {
        'interactive': False,
        'input_geometry': 'volume_3d',
        'labels': {'spleen': {'code': '78961009', 'scheme': 'SCT', 'meaning': 'Spleen'}},
    }
}

try:
    monai_worker.segments_from_channel_def(metadata_with(['16*n', '16*n', '8*n']), card, 'demo')
except monai_worker.TaskError as error:
    assert 'field does not set a number' in str(error), str(error)
else:
    raise AssertionError('a non-integer spatial_shape was accepted')

segments = monai_worker.segments_from_channel_def(metadata_with([256, 256]), card, 'demo')
assert [s['label'] for s in segments] == ['spleen'], segments
print('ok')
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "a non-integer spatial_shape must be refused and a 2D integer shape \
         accepted, got: {text}"
    );
}

/// Gate B card facts (resolver branches 7-9): a bundle with no card entry is
/// refused "not configured"; an interactive bundle is refused "requires user
/// hints" naming the bundle; a non-volume geometry is refused naming the
/// geometry; a `volume_3d` bundle passes the geometry branch.
#[test]
fn the_resolver_applies_the_model_card() {
    let Some(python) = plain_python() else { return };
    let body = r#"
import sys
sys.path.insert(0, '.')
import monai_worker

SPLEEN = {'code': '78961009', 'scheme': 'SCT', 'meaning': 'Spleen'}

def metadata_with(channel_def):
    return {
        'network_data_format': {
            'outputs': {
                'pred': {
                    'format': 'segmentation',
                    'num_channels': len(channel_def),
                    'spatial_shape': [128, 128, 128],
                    'channel_def': channel_def,
                }
            }
        }
    }

SPLEEN_META = metadata_with({'0': 'background', '1': 'spleen'})

def refuse(card, bundle, needle):
    try:
        monai_worker.segments_from_channel_def(SPLEEN_META, card, bundle)
    except monai_worker.TaskError as error:
        assert needle in str(error), f'expected {needle!r} in {error!r}'
        return
    raise AssertionError(f'{bundle!r} was accepted; {needle!r} was not enforced')

# branch 7: a bundle with no card entry is refused "not configured".
refuse({}, 'spleen_ct_segmentation', 'not configured')

# branch 8: an interactive bundle requires hints the daemon does not feed.
refuse(
    {'spleen_ct_segmentation': {'interactive': True, 'input_geometry': 'volume_3d', 'labels': {'spleen': SPLEEN}}},
    'spleen_ct_segmentation',
    'requires user hints',
)

# branch 9: a non-volume input geometry is refused, naming the geometry.
refuse(
    {'spleen_ct_segmentation': {'interactive': False, 'input_geometry': 'rgb_patch', 'labels': {'spleen': SPLEEN}}},
    'spleen_ct_segmentation',
    'input is not a DICOMweb volume',
)

# ventricular_short_axis_3label is a 2D patch over a 3D study but IS a
# DICOMweb volume: with its card labels filled it passes branch 9 and accepts.
ventricular_meta = metadata_with({'0': 'background', '1': 'lv_pool', '2': 'myocardium', '3': 'rv_pool'})
ventricular_card = {
    'ventricular_short_axis_3label': {
        'interactive': False,
        'input_geometry': 'volume_3d',
        'labels': {
            'lv_pool': {'code': '0', 'scheme': 'SCT', 'meaning': 'lv_pool'},
            'myocardium': {'code': '0', 'scheme': 'SCT', 'meaning': 'myocardium'},
            'rv_pool': {'code': '0', 'scheme': 'SCT', 'meaning': 'rv_pool'},
        },
    }
}
segments = monai_worker.segments_from_channel_def(
    ventricular_meta, ventricular_card, 'ventricular_short_axis_3label'
)
assert [s['label'] for s in segments] == ['lv_pool', 'myocardium', 'rv_pool'], segments
print('ok')
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "the card facts (branches 7-9) must be enforced, got: {text}"
    );
}

/// Branch 10: a non-background label with no SNOMED code in the card is
/// refused BY NAME - a refusal, never a fabricated or half-mapped segment.
#[test]
fn the_resolver_refuses_an_unknown_label() {
    let Some(python) = plain_python() else { return };
    let body = r#"
import sys
sys.path.insert(0, '.')
import monai_worker

metadata = {
    'network_data_format': {
        'outputs': {
            'pred': {
                'format': 'segmentation',
                'num_channels': 2,
                'spatial_shape': [128, 128, 128],
                'channel_def': {'0': 'background', '1': 'pancreas'},
            }
        }
    }
}
card = {
    'demo': {
        'interactive': False,
        'input_geometry': 'volume_3d',
        'labels': {'spleen': {'code': '78961009', 'scheme': 'SCT', 'meaning': 'Spleen'}},
    }
}
try:
    monai_worker.segments_from_channel_def(metadata, card, 'demo')
except monai_worker.TaskError as error:
    assert 'pancreas' in str(error), str(error)
else:
    raise AssertionError('a label with no SNOMED code was accepted')
print('ok')
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(ok, "an unknown label must be refused by name, got: {text}");
}

/// Branch 11: background is subtracted BY NAME, never by index 0. A bundle
/// that declares a single organ channel with no background keeps its only
/// organ; `background` and `bg` are the excluded names.
#[test]
fn the_resolver_subtracts_background_by_name() {
    let Some(python) = plain_python() else { return };
    let body = r#"
import sys
sys.path.insert(0, '.')
import monai_worker

def resolve(channel_def):
    metadata = {
        'network_data_format': {
            'outputs': {
                'pred': {
                    'format': 'segmentation',
                    'num_channels': len(channel_def),
                    'spatial_shape': [128, 128, 128],
                    'channel_def': channel_def,
                }
            }
        }
    }
    labels = {
        value: {'code': '0', 'scheme': 'SCT', 'meaning': value}
        for value in channel_def.values()
        if value.strip().lower() not in monai_worker.BACKGROUND
    }
    card = {
        'demo': {
            'interactive': False,
            'input_geometry': 'volume_3d',
            'labels': labels,
        }
    }
    return monai_worker.segments_from_channel_def(metadata, card, 'demo')

# A single organ channel with no background is KEPT: subtracting index 0
# would delete the only organ.
segments = resolve({'0': 'Nuclei'})
assert [s['label'] for s in segments] == ['Nuclei'], segments

# Background is subtracted by name, not by index.
segments = resolve({'0': 'background', '1': 'spleen'})
assert [s['label'] for s in segments] == ['spleen'], segments
print('ok')
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "background must be subtracted by name, not by index 0, got: {text}"
    );
}

/// The one lie this stage removes: the segment list must come from the loaded
/// model's contract, never a hardcoded spleen constant. `result_document`
/// reads the resolved list; the synthetic stub keeps its fixed spleen list
/// under a name that says so.
#[test]
fn the_daemon_resolves_segments_instead_of_hardcoding_the_spleen() {
    let source = std::fs::read_to_string(demo().join("monai_worker.py")).expect("daemon source");
    assert!(
        !source.contains("\"segments\": [SPLEEN_SEGMENT]"),
        "the segment list must come from the resolver, not a hardcoded spleen constant"
    );
    assert!(
        source.contains("SYNTHETIC_SEGMENTS"),
        "the synthetic stub keeps its fixed spleen list under a name that says so"
    );
    assert!(
        source.contains("def segments_from_channel_def"),
        "the 11-branch resolver is a named pure function"
    );
    assert!(
        source.contains("MODEL_CARD"),
        "the model card registry carries the facts metadata.json cannot express"
    );
    assert!(
        source.contains("resolve_segments()"),
        "result_document reads the resolved list"
    );
}

// ---------------------------------------------------------------------------
// Stage 3: SNOMED map consistency + refusal tests
// ---------------------------------------------------------------------------

/// Stage 3, SNOMED map consistency: the card's `labels` must equal the
/// standard cards for the four organs this release runs - code AND meaning.
/// The segmentation card is authoritative for both (the CID 4030 rows for
/// spleen/liver, the pre-coordinated SNOMED concepts for the kidneys); the
/// SNOMED anatomy card cross-checks that every code was terminology-verified.
/// A drifted card is caught here, never shipped as a fabricated property type.
#[test]
fn the_card_labels_match_the_standard_cards() {
    let Some(python) = plain_python() else { return };
    let std_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the repo root above clinfer/")
        .join("standard");
    let body = format!(
        r#"
import json, pathlib, sys
sys.path.insert(0, '.')
import monai_worker

std_dir = pathlib.Path({std_dir})

seg_card = json.loads(
    (std_dir / 'ps3.3' / 'segmentation-segment-property-type.json').read_text(encoding='utf-8-sig')
)
snomed_card = json.loads(
    (std_dir / 'snomed' / 'sct' / 'verified-anatomy-and-procedure-codes.json').read_text(encoding='utf-8-sig')
)

# code + meaning from the segmentation card: CID 4030 rows for spleen/liver,
# the pre-coordinated SNOMED concepts for the kidneys.
verified = {{entry['key']: entry for entry in seg_card['verified']}}
expected = {{
    'spleen': (verified['spleen']['codeValue'], verified['spleen']['meaning']),
    'liver': (verified['liver']['codeValue'], verified['liver']['meaning']),
    'kidney_left': (
        seg_card['precoordinatedLaterality']['kidney_left']['codeValue'],
        seg_card['precoordinatedLaterality']['kidney_left']['meaning'],
    ),
    'kidney_right': (
        seg_card['precoordinatedLaterality']['kidney_right']['codeValue'],
        seg_card['precoordinatedLaterality']['kidney_right']['meaning'],
    ),
}}

labels = monai_worker.MODEL_CARD['spleen_ct_segmentation']['labels']
assert len(labels) == 4, (labels,)
for name, (code, meaning) in expected.items():
    assert name in labels, name
    assert labels[name]['code'] == code, (name, labels[name], code)
    assert labels[name]['meaning'] == meaning, (name, labels[name], meaning)
    assert labels[name]['scheme'] == 'SCT', (name, labels[name])

# Every code must also be a terminology-verified anatomy concept: the card
# may not invent a code the SNOMED card never looked up.
snomed_codes = {{entry['code'] for entry in snomed_card['anatomy']}}
for name, (code, _meaning) in expected.items():
    assert code in snomed_codes, (name, code)

print('ok')
"#,
        std_dir = python_literal(&std_dir.to_string_lossy())
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "the card labels must match the standard cards for the four organs, \
         got: {text}"
    );
}

/// Stage 3, branch 10 end to end: a TotalSegmentator-shaped bundle - 105
/// channels (background + 104 organs) - is REFUSED naming the FIRST label
/// with no SNOMED code, never half-mapped. The four organs the card knows
/// pass branch 10; "adrenal_gland_right" is the first unknown and the
/// refusal names it, proving the resolver stops at the first gap rather than
/// silently dropping the unknown labels and writing a partial SEG.
#[test]
fn a_totalsegmentator_shaped_bundle_is_refused_naming_the_first_unknown_label() {
    let Some(python) = plain_python() else { return };
    let body = r#"
import sys
sys.path.insert(0, '.')
import monai_worker

def channel_def_105():
    # background + 104 organ channels; the four this release runs first, then
    # the first unknown, then fillers - so the refusal must name the FIRST.
    channels = {'0': 'background'}
    for index, name in enumerate(['spleen', 'liver', 'kidney_left', 'kidney_right'], start=1):
        channels[str(index)] = name
    channels['5'] = 'adrenal_gland_right'
    for index in range(6, 105):
        channels[str(index)] = 'organ_' + str(index)
    return channels

channel_def = channel_def_105()
assert len(channel_def) == 105, len(channel_def)

metadata = {
    'network_data_format': {
        'outputs': {
            'pred': {
                'format': 'segmentation',
                'num_channels': 105,
                'spatial_shape': [128, 128, 128],
                'channel_def': channel_def,
            }
        }
    }
}

# The real card: only the four organs this release runs, nothing more.
try:
    monai_worker.segments_from_channel_def(
        metadata, monai_worker.MODEL_CARD, 'spleen_ct_segmentation'
    )
except monai_worker.TaskError as error:
    message = str(error)
    assert 'adrenal_gland_right' in message, message
    assert 'no SNOMED code' in message, message
    # it names the FIRST unknown label, not a later filler
    assert 'organ_6' not in message, message
else:
    raise AssertionError('a 104-organ TotalSegmentator-shaped bundle was accepted')
print('ok')
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "a TotalSegmentator-shaped bundle must be refused naming the first \
         unknown label, got: {text}"
    );
}

/// Stage 3, card facts (never metadata): the three interactive bundles are
/// refused "requires user hints" from their card entry alone. The card is the
/// only source of `interactive` - nuclick's 5 input channels are a one-bundle
/// heuristic, not a contract - so the test asserts the card fact AND the
/// resolver's refusal on the real MODEL_CARD.
#[test]
fn the_card_interactive_bundles_are_refused_requiring_user_hints() {
    let Some(python) = plain_python() else { return };
    let body = r#"
import sys
sys.path.insert(0, '.')
import monai_worker

def metadata_with(channel_def):
    return {
        'network_data_format': {
            'outputs': {
                'pred': {
                    'format': 'segmentation',
                    'num_channels': len(channel_def),
                    'spatial_shape': [128, 128, 128],
                    'channel_def': channel_def,
                }
            }
        }
    }

# background-only isolates branch 8: with no organ label, the only card fact
# left to refuse is `interactive`.
meta = metadata_with({'0': 'background'})

for name in ['pathology_nuclick_annotation', 'spleen_deepedit_annotation', 'vista2d']:
    entry = monai_worker.MODEL_CARD.get(name)
    assert entry is not None, name
    assert entry.get('interactive') is True, (name, entry)
    try:
        monai_worker.segments_from_channel_def(meta, monai_worker.MODEL_CARD, name)
    except monai_worker.TaskError as error:
        message = str(error)
        assert 'requires user hints' in message, (name, message)
        assert name in message, (name, message)
    else:
        raise AssertionError(name + ' was accepted; it needs click maps this daemon does not feed')

print('ok')
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "the three interactive bundles must be refused by their card facts, \
         got: {text}"
    );
}

/// Stage 3, vista2d geometry: the card says `input_geometry: rgb_patch`, so
/// vista2d is refused as "not a DICOMweb volume" - a card fact, never guessed
/// from metadata. The first assertion locks the card fact (removing it fails
/// the test); the isolated branch-9 call proves the resolver names the reason.
#[test]
fn the_card_vista2d_rgb_patch_is_refused_as_a_non_volume() {
    let Some(python) = plain_python() else { return };
    let body = r#"
import sys
sys.path.insert(0, '.')
import monai_worker

def metadata_with(channel_def):
    return {
        'network_data_format': {
            'outputs': {
                'pred': {
                    'format': 'segmentation',
                    'num_channels': len(channel_def),
                    'spatial_shape': [128, 128, 128],
                    'channel_def': channel_def,
                }
            }
        }
    }

# The card fact: vista2d takes an RGB patch, not a DICOMweb volume.
vista2d = monai_worker.MODEL_CARD['vista2d']
assert vista2d['input_geometry'] == 'rgb_patch', vista2d

# Branch 9 isolated: interactive neutralised, so the geometry is the first
# card fact left to refuse - "input is not a DICOMweb volume" naming rgb_patch.
card = {
    'vista2d': {
        'interactive': False,
        'input_geometry': 'rgb_patch',
        'labels': {},
    }
}
try:
    monai_worker.segments_from_channel_def(metadata_with({'0': 'background'}), card, 'vista2d')
except monai_worker.TaskError as error:
    message = str(error)
    assert 'input is not a DICOMweb volume' in message, message
    assert 'rgb_patch' in message, message
else:
    raise AssertionError('vista2d rgb_patch geometry was accepted')
print('ok')
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "vista2d's rgb_patch geometry must be refused with the reason, got: {text}"
    );
}

// ---------------------------------------------------------------------------
// MONAI bundle adapter (Stage 2): the bundle's own pipeline, uint8 on source
// ---------------------------------------------------------------------------

/// Stage 2, structural: the adapter runs the bundle's own AsDiscreted
/// (argmax) and casts the result to uint8 BEFORE returning - the fixed order
/// argmax -> uint8 -> return that makes `reject_mask` (run after `segment`
/// returns) pass. MONAI is imported lazily inside a method, never at module
/// top, because the daemon imports the module by name to read metadata.json
/// on a machine that has no runtime venv.
#[test]
fn the_bundle_adapter_casts_argmax_to_uint8_and_keeps_monai_lazy() {
    let source =
        std::fs::read_to_string(demo().join("monai_bundle_adapter.py")).expect("adapter source");
    assert!(
        source.contains("AsDiscreted") && source.contains("argmax"),
        "the adapter must run the bundle's own AsDiscreted(argmax), not a \
         reimplemented softmax/argmax pipeline"
    );
    let cast = source
        .find("dtype=numpy.uint8")
        .expect("the adapter casts the argmax result to uint8");
    // `find("argmax")` would match the docstring, not the code; the real
    // invariant is that the postprocessing loop - which runs the bundle's own
    // AsDiscreted(argmax) - precedes the uint8 cast.
    let postprocessing = source
        .find("_iter_transforms(self._postprocessing)")
        .expect("the adapter runs the bundle's postprocessing loop");
    assert!(
        postprocessing < cast,
        "the postprocessing loop (which runs AsDiscreted(argmax)) must precede \
         the uint8 cast, so reject_mask sees 0/1 bytes, never a float softmax"
    );
    // monai is imported inside `__init__` (indented); a module-top import
    // would make `resolve_segments`' import-by-name fail without the venv.
    for line in source.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("import monai") || trimmed.starts_with("from monai") {
            assert!(
                line.starts_with(|c: char| c.is_whitespace()),
                "monai must be imported inside a function, found at module top: {line}"
            );
        }
    }
    // The daemon calls `segment()` and then `reject_mask()` on the result, so
    // the argmax-to-uint8 cast has to happen inside the adapter, not after it.
    let daemon = std::fs::read_to_string(demo().join("monai_worker.py")).expect("daemon source");
    let segment = daemon
        .find("mask = segmenter().segment")
        .expect("run_task calls segment");
    let reject = daemon
        .find("reject_mask(mask, volume.shape")
        .expect("run_task rejects the mask");
    assert!(
        segment < reject,
        "reject_mask must run after segment returns, so argmax happens inside the adapter"
    );
}

/// Stage 2, mirror: a segmenter whose `segment()` returns float32 softmax
/// logits (the shape the adapter would hand back WITHOUT the argmax->uint8
/// cast) is refused by the daemon's `reject_mask` with a dtype message. The
/// real adapter's uint8 cast is what stands between the bundle's float output
/// and this refusal.
#[test]
fn the_adapter_path_is_refused_when_it_returns_softmax_floats() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import os, pathlib, sys, tempfile
root, _document = staged()
fake_dir = pathlib.Path(
    tempfile.mkdtemp(prefix='monai-fake-', dir=os.environ.get('CLINFER_GATE_SCRATCH'))
)
(fake_dir / 'float_adapter.py').write_text(
    'import numpy\n'
    'class Segmenter:\n'
    '    SYNTHETIC = False\n'
    '    @classmethod\n'
    '    def shared(cls):\n'
    '        return cls()\n'
    '    def segment(self, volume, affine):\n'
    '        return numpy.zeros(volume.shape, dtype=numpy.float32)\n',
    encoding='utf-8',
)
sys.path.insert(0, str(fake_dir))
os.environ['SEGMENTER_MODULE'] = 'float_adapter'
# A float softmax output has the right shape but the wrong dtype: one unpacked
# byte per pixel is the ABI v2 contract, so it is refused with a dtype message
# rather than written at four bytes per pixel.
expect_refusal(lambda: monai_worker.run_task(root, lambda: None), 'dtype')
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "a float softmax output must be refused with a dtype message, got: {text}"
    );
}

/// An interpreter that can import MONAI, or `None` with the reason printed.
/// Same rule as `interpreter()`/`stl_interpreter()`: the probe checks the
/// gate's actual dependency, so a machine with numpy but no monai/torch gets
/// a skip with a reason, not a failed import inside the test.
fn monai_interpreter() -> Option<PathBuf> {
    for candidate in ["python3", "python", "py"] {
        let probe = Command::new(candidate)
            .args(["-c", "import numpy, monai, torch"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if probe.map(|status| status.success()).unwrap_or(false) {
            return Some(PathBuf::from(candidate));
        }
    }
    println!("skipped: no interpreter here can import monai (the real bundle adapter needs it)");
    None
}

/// Stage 2, real path (env-gated): when MONAI is importable, the adapter
/// loads a tiny synthetic bundle through ConfigParser and returns a uint8 0/1
/// mask on the volume's own grid. The tiny bundle declares the same transform
/// order the spleen bundle does - LoadImaged/EnsureChannelFirstd at the head
/// (skipped by the adapter), SaveImaged at the tail (also skipped) - and a
/// 1->2-channel network whose softmax-then-argmax is the input thresholded at
/// 0.5, so the expected mask is derivable without running the network.
#[test]
fn the_real_bundle_adapter_returns_a_uint8_mask_on_the_source_grid() {
    let Some(python) = monai_interpreter() else {
        return;
    };
    let body = r#"
import json, os, pathlib, sys, tempfile
sys.path.insert(0, '.')

root = pathlib.Path(
    tempfile.mkdtemp(prefix='monai-tiny-', dir=os.environ.get('CLINFER_GATE_SCRATCH'))
)
bundle_dir = root / 'tiny_bundle'
(bundle_dir / 'configs').mkdir(parents=True)
(bundle_dir / 'configs' / 'tiny_net.py').write_text(
    'import torch\n'
    'class BinaryIdentity(torch.nn.Module):\n'
    '    def __init__(self):\n'
    '        super().__init__()\n'
    '    def forward(self, x):\n'
    '        return torch.cat([1.0 - x, x], dim=1)\n',
    encoding='utf-8',
)
inference = {
    'imports': ['$import torch'],
    'image_key': 'image',
    'preprocessing': {
        '_target_': 'monai.transforms.Compose',
        'transforms': [
            {'_target_': 'monai.transforms.LoadImaged', 'keys': ['@image_key']},
            {'_target_': 'monai.transforms.EnsureChannelFirstd', 'keys': ['@image_key']},
            {'_target_': 'monai.transforms.Orientationd', 'keys': ['@image_key'], 'axcodes': 'RAS'},
            {'_target_': 'monai.transforms.Spacingd', 'keys': ['@image_key'], 'pixdim': [1.0, 1.0, 1.0], 'mode': 'bilinear'},
            {'_target_': 'monai.transforms.ScaleIntensityRanged', 'keys': ['@image_key'], 'a_min': -1.0, 'a_max': 1.0, 'b_min': 0.0, 'b_max': 1.0, 'clip': True},
            {'_target_': 'monai.transforms.EnsureTyped', 'keys': ['@image_key']},
        ],
    },
    'network': {'_target_': 'tiny_net.BinaryIdentity'},
    'inferer': {
        '_target_': 'monai.inferers.SlidingWindowInferer',
        'roi_size': [4, 4, 4],
        'sw_batch_size': 1,
        'overlap': 0.5,
    },
    'postprocessing': {
        '_target_': 'monai.transforms.Compose',
        'transforms': [
            {'_target_': 'monai.transforms.Activationsd', 'keys': ['pred'], 'softmax': True},
            {'_target_': 'monai.transforms.Invertd', 'keys': ['pred'], 'transform': '@preprocessing', 'orig_keys': ['@image_key'], 'to_tensor': True},
            {'_target_': 'monai.transforms.AsDiscreted', 'keys': ['pred'], 'argmax': True},
            {'_target_': 'monai.transforms.SaveImaged', 'keys': ['pred'], 'output_dir': str(bundle_dir)},
        ],
    },
}
(bundle_dir / 'configs' / 'inference.json').write_text(json.dumps(inference), encoding='utf-8')
sys.path.insert(0, str(bundle_dir / 'configs'))

os.environ['MONAI_BUNDLE_ROOT'] = str(root)
os.environ['MONAI_BUNDLE_NAME'] = 'tiny_bundle'

import monai_bundle_adapter
assert monai_bundle_adapter.Segmenter.SYNTHETIC is False, 'a real adapter is not synthetic'
adapter = monai_bundle_adapter.Segmenter.shared()
assert monai_bundle_adapter.Segmenter.shared() is adapter, 'shared() must return the singleton'

import numpy
volume = numpy.zeros((4, 4, 4), dtype=numpy.float32)
volume[1:3, 1:3, 1:3] = 1.0
affine = numpy.eye(4, dtype=numpy.float64)
mask = adapter.segment(volume, affine)
assert mask.dtype == numpy.uint8, f'dtype {mask.dtype}, not uint8'
assert mask.shape == volume.shape, f'mask {mask.shape} vs source {volume.shape}'
assert set(numpy.unique(mask)) <= {0, 1}, f'values {numpy.unique(mask)}'
print('ok', mask.dtype, mask.shape)
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "the real adapter must return a uint8 0/1 mask on the source grid, got: {text}"
    );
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
    let Some(python) = stl_interpreter() else {
        return;
    };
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

/// STL-mesh bounds the LINE tolerance the way it bounds the axial drift.
///
/// A normal of (0.8, 0.5, sqrt(0.11)) and positions rounded to three decimals
/// leave a perpendicular residual of ~0.0012 mm - over the flat
/// LINE_TOLERANCE_MM (0.001 mm) - although the stack is collinear and only
/// rounded. The line bound must scale with the normal's L1 norm (1.632 here),
/// as the Rust assembler's lateral bound does.
#[test]
fn an_oblique_rounded_stack_stays_on_the_fitted_line() {
    let Some(python) = stl_interpreter() else {
        return;
    };
    let body = format!(
        r#"{STL_PROLOGUE}
import math
n = [0.8, 0.5, math.sqrt(0.11)]
# Row is any unit vector perpendicular to n; column = n x row, so that
# row x column = n (both unit and orthogonal, the C.7.6.2.1.1 contract).
row = [0.0, math.sqrt(0.11), -0.5]
row_norm = math.sqrt(sum(v * v for v in row))
row = [v / row_norm for v in row]
col = [
    n[1] * row[2] - n[2] * row[1],
    n[2] * row[0] - n[0] * row[2],
    n[0] * row[1] - n[1] * row[0],
]
orientation = row + col

positions = []
offset = [-0.00049, -0.00049, 0.00049]
for k in range(2):
    exact = [offset[c] + k * 1.0012 * n[c] for c in range(3)]
    positions.append([round(v, 3) for v in exact])
accept(stack(positions, orientation))
print('ok')
"#
    );
    let (ok, text) = python_snippet_in(&python, demo().parent().unwrap(), &body);
    assert!(
        ok,
        "a rounded oblique collinear stack must stay on the fitted line, got: {text}"
    );
}

/// STL-mesh bounds the AXIAL drift, not only each gap.
///
/// Five hundred gaps of 0.996 mm and five hundred of 1.004 mm each sit well
/// inside the per-gap tolerance, but the last slice lands two millimetres
/// off the grid the plan fitted, so the surface is sheared across the stack.
/// The check that catches it compares each projected position with
/// `first + rank * slice_mm`, where the deviation GROWS with rank.
#[test]
fn an_axially_drifting_stack_is_refused_by_the_mesher() {
    let Some(python) = stl_interpreter() else {
        return;
    };
    let body = format!(
        r#"{STL_PROLOGUE}
# A 1000-slice stack: five hundred gaps of 0.996 mm then five hundred of
# 1.004 mm. The mean is 1.0 (every gap is 0.004 off it, well inside
# STEP_TOLERANCE), but the error accumulates in one direction, so the MIDDLE
# of the stack sits 2 mm off the grid the fitted step places it at - and only
# returns to zero at the far end. Alternating the gaps would cancel the error
# pair by pair and leave the drift invisible.
positions = []
z = 0.0
for k in range(1000):
    positions.append([0.0, 0.0, round(z, 3)])
    z += 0.996 if k < 500 else 1.004
try:
    stl_mesh.geometry(stack(positions), 1)
except SystemExit as error:
    assert 'drift' in str(error) or 'along the normal' in str(error), error
else:
    raise AssertionError(
        'a stack whose accumulated axial error reaches 2 mm was accepted: the '
        'per-gap check cannot see drift'
    )

# The rounded-but-uniform stack stays accepted.
accept(stack([[0.0, 0.0, 0.0], [0.0, 0.0, 0.313], [0.0, 0.0, 0.625],
              [0.0, 0.0, 0.938], [0.0, 0.0, 1.25]]))
print('ok')
"#
    );
    let (ok, text) = python_snippet_in(&python, demo().parent().unwrap(), &body);
    assert!(
        ok,
        "an axially drifting stack must be refused by the mesher: {text}"
    );
}

/// STL-mesh refuses a non-unit direction cosine before the cross product.
///
/// A row of length 2.0 crossed with a unit column has a well-defined normal,
/// and normalising it would hide the defect while the mesh axis stays scaled
/// by two. The refusal must therefore happen on the COSINES, before the
/// normal is computed, and it must name the property (unit length) rather
/// than a generic "degenerate".
#[test]
fn a_non_unit_orientation_is_refused_before_the_cross_product() {
    let Some(python) = stl_interpreter() else {
        return;
    };
    let body = format!(
        r#"{STL_PROLOGUE}
# Row length 2.0: the pair is not parallel, so the cross product is
# well-defined and normalising would hide a doubled mesh axis.
NON_UNIT = [2.0, 0.0, 0.0, 0.0, 1.0, 0.0]
refuse(stack([[0.0, 0.0, 0.0], [0.0, 0.0, 1.0]], NON_UNIT), 'unit')
print('ok')
"#
    );
    let (ok, text) = python_snippet_in(&python, demo().parent().unwrap(), &body);
    assert!(
        ok,
        "a non-unit orientation must be refused by name, got: {text}"
    );
}

/// STL-mesh refuses a sheared (non-orthogonal) direction-cosine pair before
/// the cross product.
///
/// Both cosines are unit length and finite, so the length checks pass; the
/// pair is NOT orthogonal (row dot column = 0.5), and normalising the cross
/// product would hide the skew. The refusal must name the property
/// (orthogonal), the same way the Rust assembler's `check_plane` does.
#[test]
fn a_sheared_orientation_is_refused_before_the_cross_product() {
    let Some(python) = stl_interpreter() else {
        return;
    };
    let body = format!(
        r#"{STL_PROLOGUE}
# Unit cosines, but row dot column = 0.5: the pair is sheared, not
# orthogonal, and the guard must say so before the cross product.
SHEARED = [1.0, 0.0, 0.0, 0.5, 0.866_025_4, 0.0]
refuse(stack([[0.0, 0.0, 0.0], [0.0, 0.0, 1.0]], SHEARED), 'orthogonal')
print('ok')
"#
    );
    let (ok, text) = python_snippet_in(&python, demo().parent().unwrap(), &body);
    assert!(
        ok,
        "a sheared (non-orthogonal) orientation must be refused by name, got: {text}"
    );
}

/// STL-mesh refuses a non-finite direction cosine before the cross product.
///
/// `NaN == 0.0` is False, so the old `length == 0.0` guard let a NaN
/// component through to the division, which made the normal NaN and every
/// downstream projection NaN. The refusal must happen before the normal is
/// computed, and it must name the property (finite).
#[test]
fn a_non_finite_orientation_is_refused_before_the_cross_product() {
    let Some(python) = stl_interpreter() else {
        return;
    };
    let body = format!(
        r#"{STL_PROLOGUE}
NAN = [float('nan'), 0.0, 0.0, 0.0, 1.0, 0.0]
refuse(stack([[0.0, 0.0, 0.0], [0.0, 0.0, 1.0]], NAN), 'finite')
print('ok')
"#
    );
    let (ok, text) = python_snippet_in(&python, demo().parent().unwrap(), &body);
    assert!(
        ok,
        "a non-finite orientation must be refused by name, got: {text}"
    );
}

// ---------------------------------------------------------------------------
// Supervisability: the health endpoint (503 / 200 / 500)
// ---------------------------------------------------------------------------

/// The health endpoint answers while the serve loop is blocked.
///
/// This is the whole reason it is a separate THREAD: a branch inside the
/// serve loop could only answer when the loop reached it, and a hung
/// inference is exactly a loop that never does. The gate drives
/// `serve_health` in a background thread and reads the shared state the way
/// the orchestrator's probe does, covering all three verdicts:
///
/// * 503 while `ready` is false - the model is still loading, so this must
///   not be a restart signal;
/// * 200 once ready with a fresh watchdog;
/// * 500 once the watchdog goes stale, which is the ONLY condition an
///   orchestrator should restart on.
#[test]
fn the_health_endpoint_reports_loading_fresh_and_hung() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import socket, threading, time

# A port the OS chooses, and the LISTENER stays bound: releasing the number
# and re-binding it inside the endpoint thread is a race another process can
# win, so the already-bound, already-listening socket is handed over.
probe = socket.socket()
probe.bind(('127.0.0.1', 0))
probe.listen(8)
port = probe.getsockname()[1]

monai_worker.set_ready(False)
threading.Thread(target=monai_worker.serve_health, args=(port, probe), daemon=True).start()

def ask():
    sock = socket.create_connection(('127.0.0.1', port), timeout=10.0)
    try:
        sock.sendall(b'GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n')
        reply = b''
        while True:
            chunk = sock.recv(4096)
            if not chunk:
                break
            reply += chunk
        return int(reply.split(b' ')[1])
    finally:
        sock.close()

# Wait for the thread to bind before asking.
for _ in range(200):
    try:
        ask()
        break
    except OSError:
        time.sleep(0.02)

status = ask()
assert status == 503, f'a loading daemon reports 503, got {{status}}'

# Ready with a fresh watchdog.
monai_worker.set_ready(True)
monai_worker.stamp_watchdog()
status = ask()
assert status == 200, f'a ready daemon with a fresh watchdog reports 200, got {{status}}'

# A stale watchdog is a HANG: the model call never returned, so the serve
# loop never stamped again.
monai_worker._STATE['watchdog'] = time.monotonic() - (monai_worker.WATCHDOG_STALE_SECS + 5.0)
status = ask()
assert status == 500, (
    f'a daemon whose serve loop stopped accepting work reports 500, got {{status}}'
)

# And it recovers the moment the loop stamps again, which is what keeps a
# slow-but-alive inference from being restarted mid-task.
monai_worker.stamp_watchdog()
status = ask()
assert status == 200, f'recovery reports 200, got {{status}}'
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "the health endpoint must answer 503/200/500/200, got: {text}"
    );
}

/// The serve loop stamps the watchdog only while it is accepting work.
///
/// The stamp is at the TOP of the iteration, before `accept()` blocks, so a
/// loop stuck inside `serve_connection` - a hung inference - never reaches it.
/// This pins the placement rather than trusting the comment: a stamp after
/// the work would make a wedged daemon look healthy forever.
#[test]
fn the_watchdog_is_stamped_before_accepting_not_after() {
    // A source assertion rather than a run: it reads the file, so it needs no
    // interpreter and cannot be skipped on a machine without one.
    let source = std::fs::read_to_string(demo().join("monai_worker.py")).expect("daemon source");
    // There are TWO `listener.accept()` calls: `serve_health` accepts probes,
    // and `_run` accepts work. The stamp this test pins is the WORK loop's,
    // so the accept it searches for is the one inside `_run` - the LAST
    // occurrence in the file, because `_run` is defined after the health
    // thread. Searching the FIRST would match `serve_health`'s accept.
    let accept_pos = source
        .rfind("sock, _ = listener.accept()")
        .expect("the work loop accepts");
    // `def stamp_watchdog():` also contains the substring `stamp_watchdog()`,
    // so searching backwards from accept can still match the DEFINITION. The
    // CALL lives inside `_run`, so restrict the window to `_run`'s body.
    let run_start = source.find("def _run(listener):").expect("_run exists");
    let stamp_pos = source[run_start..accept_pos]
        .rfind("stamp_watchdog()")
        .map(|offset| run_start + offset)
        .expect("the work loop stamps the watchdog before accepting");
    assert!(
        stamp_pos < accept_pos,
        "the watchdog must be stamped BEFORE accept() blocks, so a hung \
         inference stops the stamp (stamp {stamp_pos}, accept {accept_pos})"
    );
    // And the stamp must be INSIDE the loop body, not merely before accept:
    // a stamp moved above `while True:` still precedes accept and the check
    // above would not see it, but an idle daemon would then stop renewing
    // the timestamp on each accept timeout and eventually report 500. The
    // loop that re-stamps is the LAST `while True:` before the accept.
    let loop_pos = source[run_start..accept_pos]
        .rfind("while True:")
        .map(|offset| run_start + offset)
        .expect("the serve loop opens with `while True:`");
    assert!(
        stamp_pos > loop_pos,
        "the stamp must sit INSIDE the loop so an idle wake-up re-stamps it \
         (stamp {stamp_pos}, loop {loop_pos})"
    );
    // And it must NOT be stamped after the work: that would make a wedged
    // daemon look healthy on the iteration that never finished.
    let serve_end = source
        .find("serve_connection(Client(sock))")
        .expect("the loop serves");
    let after = &source[serve_end..(serve_end + 400).min(source.len())];
    assert!(
        !after.contains("stamp_watchdog()"),
        "no stamp after serve_connection: the stamp marks the loop ENTERING \
         work, not completing it"
    );
    println!("stamp at byte {stamp_pos}, accept at byte {accept_pos}, serve at {serve_end}");
}

/// The deploy manifests point at the endpoint that actually exists.
///
/// A probe path is a contract with the daemon: the manifests say `/healthz`
/// on a specific port, so a rename in one place has to fail here rather than
/// at 3 a.m. when a pod starts restarting itself. This pins the three
/// properties the orchestrator depends on:
///
/// * k8s has BOTH a liveness and a readiness probe on the health endpoint;
/// * compose has a `healthcheck` hitting the same port, plus a restart policy;
/// * the systemd unit restarts on FAILURE only, never on a clean exit.
#[test]
fn the_deploy_manifests_target_the_health_endpoint() {
    let deploy = demo().join("deploy");
    assert!(
        deploy.is_dir(),
        "the deploy manifests live in {}",
        deploy.display()
    );

    // The port the manifests must name is not a literal: it is the daemon's
    // own default, TCP_PORT + 1 (8757 + 1 on Unix, where a filesystem socket
    // has no port to derive from). A TCP_PORT bump that left the manifests
    // pinned at 8758 would pass a hard-coded assertion while the endpoint
    // moved, so the expected port is derived from the source. The manifests
    // also set MONAI_HEALTH_PORT explicitly, so its value must agree with
    // that same default rather than diverge from it.
    let source = std::fs::read_to_string(demo().join("monai_worker.py")).expect("daemon source");
    let tcp_port = value_after(&source, "TCP_PORT") as u32;
    let health_port = tcp_port + 1;

    let k8s = std::fs::read_to_string(deploy.join("k8s-deployment.yaml")).expect("k8s manifest");
    assert!(k8s.contains("livenessProbe:"), "k8s has a liveness probe");
    assert!(k8s.contains("readinessProbe:"), "k8s has a readiness probe");
    assert!(k8s.contains("startupProbe:"), "k8s has a startup probe");
    // httpGet dials the POD IP, but the daemon binds the health endpoint to
    // loopback inside the container, so an httpGet probe would fail against a
    // healthy daemon. The probes must exec a loopback dial instead.
    assert!(!k8s.contains("httpGet:"), "no probe dials the pod IP");
    assert_eq!(
        k8s.matches(&format!("127.0.0.1',{health_port}")).count(),
        3,
        "startup, liveness and readiness all dial the loopback health port"
    );
    assert_eq!(
        k8s.matches("/healthz").count(),
        3,
        "startup, liveness and readiness all probe the path the daemon serves"
    );
    assert!(
        k8s.contains("failureThreshold: 30"),
        "the startup probe budgets ~300 s (30 x 10 s) for a cold model load"
    );
    assert!(
        k8s.contains(&format!("containerPort: {health_port}")),
        "the k8s probe port is the daemon's MONAI_HEALTH_PORT"
    );
    assert!(
        k8s.contains(&format!("value: \"{health_port}\"")),
        "the MONAI_HEALTH_PORT the k8s manifest sets agrees with the daemon default"
    );
    assert!(
        k8s.contains("name: MONAI_DEMO_SYNTHETIC") && k8s.contains("value: \"1\""),
        "the stub is synthetic; k8s must set the explicit opt-in or the daemon refuses to start"
    );
    // Recreate, not RollingUpdate: a second pod would hold the same volume
    // and the GPU the model already occupies.
    assert!(
        k8s.contains("type: Recreate"),
        "the deployment is Recreate, so two pods never share the workdir"
    );

    let compose = std::fs::read_to_string(deploy.join("docker-compose.yaml")).expect("compose");
    assert!(
        compose.contains("healthcheck:"),
        "compose has a healthcheck"
    );
    assert!(
        compose.contains("restart: unless-stopped"),
        "compose restarts the daemon, and only the daemon owns its process"
    );
    assert!(
        compose.contains(&format!("127.0.0.1:{health_port}:{health_port}")),
        "compose publishes the health port on loopback, never 0.0.0.0"
    );
    assert!(
        compose.contains(&format!("MONAI_HEALTH_PORT={health_port}")),
        "the MONAI_HEALTH_PORT compose sets agrees with the daemon default"
    );
    assert!(
        compose.contains("MONAI_DEMO_SYNTHETIC=1"),
        "the stub is synthetic; compose must set the explicit opt-in or the daemon refuses to start"
    );
    assert!(
        compose.contains("/healthz"),
        "compose healthcheck probes the path the daemon serves"
    );
    assert!(
        compose.contains("start_period:"),
        "a cold model load must not be reported as an unhealthy container"
    );
    assert!(
        compose.contains("environment:"),
        "compose env vars use the `environment` key; `env` fails Compose validation"
    );
    assert!(
        !compose
            .lines()
            .any(|line| line.trim_start().starts_with("env:")),
        "`env:` is not a Compose key, so no line may carry it"
    );

    let unit = std::fs::read_to_string(deploy.join("monai-worker.service")).expect("unit");
    assert!(
        unit.contains("Restart=on-failure"),
        "systemd restarts on FAILURE, not on a clean exit"
    );
    assert!(
        unit.contains("Environment=MONAI_DEMO_SYNTHETIC=1"),
        "the stub is synthetic; systemd must set the explicit opt-in or the daemon refuses to start"
    );
    assert!(
        unit.contains("Type=simple"),
        "the daemon is a foreground process; systemd owns its lifetime"
    );
    assert!(
        !unit
            .lines()
            .any(|line| line.trim_start().starts_with("Type=forking")),
        "a forking type would mean the daemon daemonizes, which it must not"
    );
    // StartLimitIntervalSec/StartLimitBurst are [Unit] settings: systemd reads
    // them there, and a [Service] copy would be ignored. The section boundary
    // is the line that IS "[Service]", not a mention of it in a comment.
    let unit_head: String = unit
        .lines()
        .take_while(|line| *line != "[Service]")
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        unit_head.contains("StartLimitIntervalSec=") && unit_head.contains("StartLimitBurst="),
        "the start-limit keys live in [Unit], where systemd reads them"
    );
    let service_body: String = unit
        .lines()
        .skip_while(|line| *line != "[Service]")
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !service_body.contains("StartLimitIntervalSec="),
        "StartLimitIntervalSec= is not a [Service] key"
    );
    // A [Timer] has no ExecStart; it activates a oneshot service. The unit's
    // comment must show that pairing, not a timer that carries ExecStart.
    assert!(
        unit.contains("Type=oneshot") && unit.contains("Unit=monai-worker-health.service"),
        "the timer example activates a oneshot service; a [Timer] runs no ExecStart"
    );
    // The daemon does not call sd_notify, so WatchdogSec would kill it on
    // every cycle: the unit must say so rather than carry a trap.
    assert!(
        !unit
            .lines()
            .any(|line| line.trim_start().starts_with("WatchdogSec=")),
        "WatchdogSec requires sd_notify, which this daemon does not call"
    );

    // The systemd probe pair. The oneshot health.service must dial the SAME
    // derived port every other manifest names, and its timer must carry no
    // ExecStart of its own: a [Timer] only activates its Unit=.
    let health_unit =
        std::fs::read_to_string(deploy.join("monai-worker-health.service")).expect("probe unit");
    assert!(
        health_unit.contains("Type=oneshot"),
        "the probe is a oneshot, not a long-running daemon"
    );
    assert!(
        health_unit.contains(&format!("127.0.0.1:{health_port}/healthz")),
        "the probe ExecStart dials the derived loopback health port"
    );
    assert!(
        health_unit.contains("--max-time"),
        "the oneshot probe bounds a stalled curl; Type=oneshot disables the startup timeout"
    );
    let timer =
        std::fs::read_to_string(deploy.join("monai-worker-health.timer")).expect("probe timer");
    assert!(
        timer.contains("OnActiveSec=5min"),
        "the first probe waits five minutes measured from the TIMER's activation"
    );
    assert!(
        !timer
            .lines()
            .any(|line| line.trim_start().starts_with("OnBootSec=")),
        "OnBootSec is measured from boot; a timer enabled later would probe immediately"
    );
    assert!(
        timer.contains("OnUnitActiveSec="),
        "the timer re-arms after each activation"
    );
    assert!(
        timer.contains("Unit=monai-worker-health.service"),
        "the timer activates the oneshot probe unit"
    );
    assert!(
        !timer
            .lines()
            .any(|line| line.trim_start().starts_with("ExecStart=")),
        "a [Timer] has no ExecStart; it activates its Unit="
    );
    // OnFailure= reacts to the unit it is set on entering the failed state. A
    // failed probe fails the SERVICE, not the timer, so the handler belongs
    // in the probe service's [Unit]; a [Timer] never enters that state for a
    // probe that failed.
    assert!(
        !timer.contains("OnFailure="),
        "a [Timer] never enters the failed state for a failed probe; \
         OnFailure= on the timer would never fire"
    );
    let health_unit_head: String = health_unit
        .lines()
        .take_while(|line| *line != "[Service]")
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        health_unit_head.contains("OnFailure="),
        "OnFailure= belongs in the probe service's [Unit], where a failed \
         probe triggers it"
    );
    let health_unit_body: String = health_unit
        .lines()
        .skip_while(|line| *line != "[Service]")
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !health_unit_body.contains("OnFailure="),
        "OnFailure= is a [Unit] key, not a [Service] key"
    );

    // And the daemon owns the endpoint the manifests name.
    assert!(
        source.contains("HTTP/1.1 {status}"),
        "the daemon answers a real HTTP status line, which the probes parse"
    );
    assert!(
        source.contains("503") && source.contains("500") && source.contains("200"),
        "the three verdicts the manifests rely on are all produced"
    );
}

/// The health endpoint starts on EVERY platform, not just Windows.
///
/// `serve_health` was launched only under `if os.name == "nt":`, so a Unix
/// daemon had no endpoint for systemd or k8s-on-Linux to probe. The thread
/// start must sit at `main()`'s own indentation, outside any platform guard.
#[test]
fn the_health_endpoint_starts_on_every_platform() {
    let source = std::fs::read_to_string(demo().join("monai_worker.py")).expect("daemon source");
    let thread_line = source
        .lines()
        .find(|line| line.contains("threading.Thread(target=serve_health"))
        .expect("the health thread is started");
    assert_eq!(
        thread_line.chars().take_while(|c| *c == ' ').count(),
        4,
        "the health thread must start unconditionally in main(), not under a \
         platform guard, got: {thread_line}"
    );
    // The Unix default must be a fixed port: a filesystem socket has no port
    // number to derive "listening port + 1" from.
    assert!(
        source.contains("TCP_PORT + 1"),
        "the Unix health default is TCP_PORT + 1 (8758), a fixed loopback port"
    );
}

/// An IDLE daemon must not read as hung.
///
/// The watchdog is stamped before `accept()` blocks, and an `accept()` with
/// no timeout blocks forever after the stamp: a healthy daemon that simply
/// has no clients goes stale after WATCHDOG_STALE_SECS and the endpoint
/// reports 500. The accept timeout must sit inside the watchdog window, and
/// a timeout must re-enter the loop so the stamp is renewed.
#[test]
fn the_serve_loop_polls_below_the_watchdog_window() {
    let source = std::fs::read_to_string(demo().join("monai_worker.py")).expect("daemon source");
    let poll = value_after(&source, "IDLE_POLL_SECS");
    let stale = value_after(&source, "WATCHDOG_STALE_SECS");
    assert!(
        poll > 0.0 && poll < stale,
        "the accept timeout ({poll}s) must sit inside the watchdog window \
         ({stale}s), or an idle daemon goes stale while blocked in accept"
    );
    assert!(
        source.contains("listener.settimeout(IDLE_POLL_SECS)"),
        "the serve loop's listener carries the idle timeout"
    );
    // `except socket.timeout` also appears in `read_line`, so the serve-loop
    // occurrence is the one AFTER the listener's own timeout is set.
    let settle = source
        .find("listener.settimeout(IDLE_POLL_SECS)")
        .expect("the serve loop sets the idle timeout");
    let timeout = source[settle..]
        .find("except socket.timeout")
        .map(|pos| settle + pos)
        .expect("the accept timeout is caught");
    let after = &source[timeout..(timeout + 300).min(source.len())];
    assert!(
        after.contains("continue"),
        "a timeout re-enters the loop, which re-stamps the watchdog"
    );
}

/// SIGTERM (systemd stop / docker stop / k8s pod stop) must remove the Unix
/// socket.
///
/// The default SIGTERM disposition terminates without running `finally`, so
/// the socket survives and the next start refuses to unlink it. The handler
/// must raise SystemExit so the serve loop's `finally` runs. SIGKILL and OOM
/// still leave the file behind; that is a separate, operator-visible failure.
#[test]
fn sigterm_removes_the_unix_socket() {
    let Some(python) = interpreter() else { return };
    if cfg!(windows) {
        println!("skipped: SIGTERM and the filesystem socket are Unix transports");
        return;
    }
    let body = r#"
import os, shutil, signal, socket, subprocess, sys, tempfile, time
import pathlib

root = pathlib.Path(tempfile.mkdtemp(prefix='monai-sigterm-'))
proc = None
try:
    for name in ('monai_worker.py', 'monai_bundle_stub.py'):
        shutil.copy(name, root / name)
    env = dict(os.environ)
    env['SEGMENTER_MODULE'] = 'monai_bundle_stub'
    env['MONAI_DEMO_SYNTHETIC'] = '1'
    # Reserve a free health port BEFORE the daemon starts. A fixed 8799 could
    # be answered by an unrelated service that happens to listen there, and
    # health() would then return ITS 200 while the child is still loading -
    # so the SIGTERM would land before the serve loop it is meant to test.
    reservation = socket.socket()
    reservation.bind(('127.0.0.1', 0))
    health_port = reservation.getsockname()[1]
    reservation.close()
    env['MONAI_HEALTH_PORT'] = str(health_port)
    proc = subprocess.Popen(
        [sys.executable, str(root / 'monai_worker.py')],
        cwd=str(root), env=env,
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)

    def health():
        sock = socket.create_connection(('127.0.0.1', health_port), timeout=1.0)
        try:
            sock.sendall(b'GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n')
            reply = b''
            while True:
                chunk = sock.recv(4096)
                if not chunk:
                    break
                reply += chunk
            return reply.split(b' ')[1]
        finally:
            sock.close()

    # The daemon's own work socket, bound beside the script the child runs.
    work_socket = root / 'monai_worker.sock'

    def work_accepts():
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            sock.connect(str(work_socket))
            return True
        except OSError:
            return False
        finally:
            sock.close()

    # Wait for READY on the child's OWN port AND for its work socket to
    # accept: the socket file appears at bind() time, before the model loads,
    # so the file's existence is not readiness and a SIGTERM during the load
    # would not exercise the serve loop's finally.
    deadline = time.monotonic() + 60.0
    while True:
        if proc.poll() is not None:
            raise AssertionError('daemon exited before ready: ' + proc.stderr.read().decode())
        try:
            if health() == b'200' and work_accepts():
                break
        except OSError:
            pass
        if time.monotonic() > deadline:
            raise AssertionError('daemon never became ready')
        time.sleep(0.05)

    os.kill(proc.pid, signal.SIGTERM)
    proc.wait(timeout=30)
    assert proc.returncode == 0, (proc.returncode, proc.stderr.read().decode())
    assert not (root / 'monai_worker.sock').exists(), (
        'SIGTERM left the socket behind; the next start would refuse to unlink it'
    )
    print('ok')
finally:
    # A failure on the way to the SIGTERM (readiness timeout, a refusal)
    # must not leak a live daemon whose cwd is `root`: kill and reap it
    # before the directory is removed, so the tree is not deleted out from
    # under a running process.
    if proc is not None and proc.poll() is None:
        proc.kill()
        try:
            proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            pass
    shutil.rmtree(root, ignore_errors=True)
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(ok, "SIGTERM must remove the Unix socket, got: {text}");
}

// ---------------------------------------------------------------------------
// Mechanical robustness (B16)
// ---------------------------------------------------------------------------

/// The verdict send is bounded, so a stopped reader cannot wedge the loop.
///
/// `sendall` blocks until the peer's receive window drains, and the peer
/// chooses when (or whether) that happens. Without a send deadline one client
/// that stops reading holds the single serve loop for as long as it likes,
/// which is precisely the hang the watchdog reports but cannot prevent.
#[test]
fn the_verdict_send_is_bounded() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import os, socket, sys, threading, time
sys.path.insert(0, '.')
import monai_worker

monai_worker.SEND_DEADLINE_SECS = 1.0

LISTENER = socket.socket()
LISTENER.bind(('127.0.0.1', 0))
LISTENER.listen(1)
client_sock = socket.create_connection(LISTENER.getsockname(), timeout=10.0)
server_sock, _ = LISTENER.accept()
# Shrink the receive buffer so a flood cannot hide in kernel space.
client_sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 2048)

# An INDEPENDENT deadline for the sends below: if the per-send deadline
# regresses, `send` blocks until the peer reads, and a gate that hangs holds
# a CI slot until the runner gives up. The watchdog aborts with the
# regression named.
stop = threading.Event()

def watchdog():
    limit = monai_worker.SEND_DEADLINE_SECS * 9.0
    if not stop.wait(limit):
        print(
            f'the send did not return within {limit:.1f}s: the per-send '
            'deadline is not bounding the verdict write',
            file=sys.stderr,
        )
        sys.stderr.flush()
        os._exit(86)


threading.Thread(target=watchdog, daemon=True).start()

client = monai_worker.Client(server_sock)
# A line far larger than any buffer the peer will read: the first `sendall`
# fills the window and blocks.
payload = 'X' * (8 * 1024 * 1024)
started = time.monotonic()
try:
    for _ in range(8):
        client.send(payload)
except OSError:
    pass
elapsed = time.monotonic() - started
stop.set()

client_sock.close()
LISTENER.close()

# Eight sends of 8 MiB each into a 2 KiB window cannot all succeed; the point
# is that the call RETURNS rather than blocking forever.
assert elapsed <= monai_worker.SEND_DEADLINE_SECS * 9 + 5.0, (
    f'the sends took {elapsed:.1f}s: without a per-send deadline a peer that '
    'never reads holds the serve loop'
)
print('ok', round(elapsed, 2))
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(ok, "the verdict send must be bounded, got: {text}");
}

/// The request bound is per LINE, not per aggregate buffer.
///
/// A peer that sends `MAX_BUFFERED_BYTES` of newline-free bytes passes an
/// aggregate check and then produces a single enormous "line" the protocol
/// never allows. Each line is bounded on its own.
#[test]
fn an_overlong_line_is_refused_without_a_newline() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import socket, sys, threading
sys.path.insert(0, '.')
import monai_worker

LISTENER = socket.socket()
LISTENER.bind(('127.0.0.1', 0))
LISTENER.listen(1)
client_sock = socket.create_connection(LISTENER.getsockname(), timeout=20.0)
server_sock, _ = LISTENER.accept()

# MAX_REQUEST_BYTES is 4096; send four times that with NO newline, which fits
# the aggregate buffer but not one line.
client_sock.sendall(b'A' * (monai_worker.MAX_REQUEST_BYTES * 4))

client = monai_worker.Client(server_sock)
try:
    client.read_line()
except monai_worker.TaskError as error:
    assert 'longer than the protocol allows' in str(error), error
else:
    raise AssertionError('an overlong line was accepted')

client_sock.close()
LISTENER.close()
print('ok')
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(ok, "an overlong line must be refused: {text}");
}

/// The daemon refuses a non-loopback bind.
/// The Windows transport has no caller authentication, so binding 0.0.0.0
/// would publish an unauthenticated job runner. `worker.conf` may NAME it;
/// the daemon must not honour it.
#[test]
fn a_non_loopback_bind_is_refused() {
    let Some(python) = interpreter() else { return };
    if !cfg!(windows) {
        println!("skipped: the bind guard is on the Windows TCP transport");
        return;
    }
    let scratch = Scratch::new("bind-guard");
    for name in ["monai_worker.py", "monai_bundle_stub.py"] {
        std::fs::copy(demo().join(name), scratch.path().join(name)).expect("demo copy");
    }
    std::fs::write(
        scratch.path().join("worker.conf"),
        "{\"host\": \"0.0.0.0\", \"port\": 0}\n",
    )
    .expect("worker config");

    // Bounded, because a regression that ACCEPTS the bind makes the daemon
    // LISTEN - and `.output()` would then wait forever for a process that
    // never exits. The gate has to fail with a message, not hang.
    let mut child = Command::new(&python)
        .arg(scratch.path().join("monai_worker.py"))
        .current_dir(scratch.path())
        .env("SEGMENTER_MODULE", "monai_bundle_stub")
        .env("MONAI_DEMO_SYNTHETIC", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("daemon runs");
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "a non-loopback bind left the daemon RUNNING after 30 s: it \
                 accepted a bind it must refuse"
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stderr = String::new();
    if let Some(mut handle) = child.stderr.take() {
        use std::io::Read as _;
        let _ = handle.read_to_string(&mut stderr);
    }
    assert!(
        !status.success(),
        "a daemon told to bind 0.0.0.0 must refuse, got exit {:?}",
        status.code()
    );
    assert!(
        stderr.contains("127.0.0.1"),
        "the refusal names the only address it will bind, got: {stderr}"
    );
    assert!(
        !scratch.path().join("monai_worker.port").exists(),
        "a daemon that refused its bind must not publish a port"
    );
}

/// The health listener is bound SYNCHRONOUSLY, so a taken health port is a
/// startup failure, not a daemon that serves tasks with no health endpoint.
/// The old daemon-thread bind only printed and returned, so the main thread
/// kept serving while the orchestrator had nothing to probe.
#[test]
fn the_daemon_refuses_an_out_of_range_health_port() {
    let Some(python) = interpreter() else { return };
    // MONAI_HEALTH_PORT=65536 is exactly the Windows failure the old code hit
    // when a work port of 65535 derived health_port = bound + 1 = 65536: the
    // daemon-thread bind raised OverflowError (not caught by its OSError
    // handler) and the daemon served tasks with no endpoint. The range check
    // now turns it into a named startup failure before any socket is built.
    let scratch = Scratch::new("health-port-range");
    std::fs::copy(
        demo().join("monai_worker.py"),
        scratch.path().join("monai_worker.py"),
    )
    .expect("daemon copy");
    std::fs::copy(
        demo().join("monai_bundle_stub.py"),
        scratch.path().join("monai_bundle_stub.py"),
    )
    .expect("stub copy");
    std::fs::write(
        scratch.path().join("worker.conf"),
        "{\"host\": \"127.0.0.1\", \"port\": 0}\n",
    )
    .expect("worker config");

    let output = Command::new(&python)
        .arg(scratch.path().join("monai_worker.py"))
        .current_dir(scratch.path())
        .env("SEGMENTER_MODULE", "monai_bundle_stub")
        .env("MONAI_DEMO_SYNTHETIC", "1")
        .env("MONAI_HEALTH_PORT", "65536")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("daemon runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "an out-of-range health port must be a non-zero exit, got {:?}",
        output.status.code()
    );
    assert!(
        stderr.contains("health port 65536 is not in 1..65535"),
        "the refusal names the out-of-range health port, got: {stderr}"
    );
}

/// The health listener is bound SYNCHRONOUSLY, so a taken health port is a
/// startup failure rather than a daemon that serves tasks with no endpoint.
/// Unix only: SO_REUSEADDR lets a Windows bind steal an occupied port, so the
/// occupation is not deterministic there.
#[cfg(unix)]
#[test]
fn a_taken_health_port_is_a_startup_failure() {
    let Some(python) = interpreter() else { return };
    let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("occupy a port");
    let port = occupied.local_addr().expect("the occupied port").port();
    let scratch = Scratch::new("health-port-taken");
    std::fs::copy(
        demo().join("monai_worker.py"),
        scratch.path().join("monai_worker.py"),
    )
    .expect("daemon copy");
    std::fs::copy(
        demo().join("monai_bundle_stub.py"),
        scratch.path().join("monai_bundle_stub.py"),
    )
    .expect("stub copy");
    std::fs::write(
        scratch.path().join("worker.conf"),
        "{\"host\": \"127.0.0.1\", \"port\": 0}\n",
    )
    .expect("worker config");

    let output = Command::new(&python)
        .arg(scratch.path().join("monai_worker.py"))
        .current_dir(scratch.path())
        .env("SEGMENTER_MODULE", "monai_bundle_stub")
        .env("MONAI_DEMO_SYNTHETIC", "1")
        .env("MONAI_HEALTH_PORT", port.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("daemon runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "a daemon whose health port is taken must exit non-zero, got {:?}",
        output.status.code()
    );
    assert!(
        stderr.contains("health endpoint cannot bind"),
        "the refusal names the health bind, got: {stderr}"
    );
    drop(occupied);
}

/// A stale Unix socket (a file with no listener behind it) is unlinked and the
/// daemon comes up; a LIVE one is still refused. The old probe used a blocking
/// connect and then ALWAYS refused, so a SIGKILL/OOM leftover wedged the
/// daemon forever until an operator deleted the file.
#[cfg(unix)]
#[test]
fn a_stale_unix_socket_is_recovered_but_a_live_one_is_refused() {
    let Some(python) = interpreter() else { return };

    // Stage a stale socket: bind a Unix listener, drop it WITHOUT unlink, so
    // the file remains with nothing accepting behind it.
    let stale = Scratch::new("stale-socket");
    std::fs::copy(
        demo().join("monai_worker.py"),
        stale.path().join("monai_worker.py"),
    )
    .expect("daemon copy");
    std::fs::copy(
        demo().join("monai_bundle_stub.py"),
        stale.path().join("monai_bundle_stub.py"),
    )
    .expect("stub copy");
    let socket_path = stale.path().join("monai_worker.sock");
    {
        let listener =
            std::os::unix::net::UnixListener::bind(&socket_path).expect("bind a stale socket");
        drop(listener); // close WITHOUT unlink: the file is now stale
    }
    assert!(socket_path.exists(), "the stale socket file remains");

    // The daemon only unlinks a socket it can PROVE is stale: its age guard
    // (STALE_SOCKET_SECS = 2 s) treats a freshly-created socket as a peer
    // that is bound but not yet listening and refuses to unlink it. Age the
    // staged socket past that threshold so the recovery path this test
    // exercises is the provably-stale one (a crash leaves an OLD file).
    std::thread::sleep(Duration::from_secs(3));

    let mut child = Command::new(&python)
        .arg(stale.path().join("monai_worker.py"))
        .current_dir(stale.path())
        .env("SEGMENTER_MODULE", "monai_bundle_stub")
        .env("MONAI_DEMO_SYNTHETIC", "1")
        .env("MONAI_HEALTH_PORT", free_loopback_port().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("daemon runs");

    let started = Instant::now();
    loop {
        if std::os::unix::net::UnixStream::connect(&socket_path).is_ok() {
            break;
        }
        if started.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the daemon did not recover the stale socket within 60 s");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();

    // A LIVE socket is still refused: bind one, keep it open, and the daemon
    // must not unlink it.
    let live = Scratch::new("live-socket");
    std::fs::copy(
        demo().join("monai_worker.py"),
        live.path().join("monai_worker.py"),
    )
    .expect("daemon copy");
    std::fs::copy(
        demo().join("monai_bundle_stub.py"),
        live.path().join("monai_bundle_stub.py"),
    )
    .expect("stub copy");
    let live_path = live.path().join("monai_worker.sock");
    let _live_listener =
        std::os::unix::net::UnixListener::bind(&live_path).expect("bind a live socket");

    let output = Command::new(&python)
        .arg(live.path().join("monai_worker.py"))
        .current_dir(live.path())
        .env("SEGMENTER_MODULE", "monai_bundle_stub")
        .env("MONAI_DEMO_SYNTHETIC", "1")
        .env("MONAI_HEALTH_PORT", free_loopback_port().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("daemon runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "a live socket must still be refused, got exit {:?}",
        output.status.code()
    );
    assert!(
        stderr.contains("listening"),
        "the refusal names the live daemon, got: {stderr}"
    );
    assert!(
        live_path.exists(),
        "a live daemon's socket must not be unlinked"
    );
}

/// The synthetic opt-in is keyed on the loaded Segmenter's `SYNTHETIC` marker,
/// not on the module NAME. An adapter that re-exports the stub under another
/// name is still the same synthetic model and must keep the opt-in and the
/// synthetic provenance.
#[test]
fn an_adapter_that_reexports_the_stub_still_needs_the_synthetic_opt_in() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import os, pathlib, shutil, sys, tempfile
sys.path.insert(0, '.')
import monai_worker

root = pathlib.Path(tempfile.mkdtemp(prefix='monai-adapter-'))
try:
    (root / 'adapter.py').write_text(
        'from monai_bundle_stub import Segmenter\n', encoding='utf-8'
    )
    sys.path.insert(0, str(root))
    os.environ['SEGMENTER_MODULE'] = 'adapter'
    os.environ.pop('MONAI_DEMO_SYNTHETIC', None)
    monai_worker._SEGMENTER = None
    try:
        monai_worker.segmenter()
    except monai_worker.TaskError as error:
        assert 'MONAI_DEMO_SYNTHETIC=1' in str(error), error
    else:
        raise AssertionError('a re-exported stub must still require the opt-in')

    identity = monai_worker.producer_identity()
    assert identity['model'] == 'monai_bundle_stub', identity
    assert identity['model_version'] == '0.0.0-synthetic', identity
    print('ok')
finally:
    if str(root) in sys.path:
        sys.path.remove(str(root))
    shutil.rmtree(root, ignore_errors=True)
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "a re-exported stub must keep the synthetic opt-in and identity: {text}"
    );
}

/// The client is re-checked AFTER `write_masks` and BEFORE the result is
/// published. A client that dies while the masks are being written must not
/// overwrite the previous run's `result.json` with a document that points at
/// planes it then deletes.
#[test]
fn a_client_that_dies_during_the_mask_write_leaves_the_previous_result() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
root, _document = staged()
sentinel = '{{"previous": "result", "untouched": true}}\n'
(root / 'result.json').write_text(sentinel, encoding='utf-8')

calls = {{'n': 0}}

def checkpoint():
    calls['n'] += 1
    if calls['n'] <= 2:
        return
    raise monai_worker.TaskError('the client went away while masks were being written')

try:
    monai_worker.run_task(root, checkpoint)
except monai_worker.TaskError as error:
    assert 'went away' in str(error), error
else:
    raise AssertionError('a client that dies during the mask write must fail')
assert calls['n'] == 3, (
    f'three checkpoints (pre-inference, post-inference, post-write_masks), got {{calls}}'
)
assert (root / 'result.json').read_text(encoding='utf-8') == sentinel, (
    'a failure after write_masks but before publish must not overwrite result.json'
)
leftover = sorted(p.name for p in root.glob('mask-*.raw'))
assert not leftover, f'the failed run left masks behind: {{leftover}}'
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "a client lost during the mask write must not publish over the previous result: {text}"
    );
}

/// The reply loop is bounded by a size cap, so a local listener that drips
/// fragments without a newline cannot grow the buffer for REPLY_TIMEOUT_SECS.
#[test]
fn a_reply_that_never_ends_is_bounded_by_the_size_cap() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import socket, sys, threading, time
sys.path.insert(0, '.')
import worker_client

# A local "daemon" that accepts and drips fragments forever, no newline. The
# client must stop on its own (the size cap), never waiting out the hour-long
# REPLY_TIMEOUT_SECS deadline.
listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
listener.bind(('127.0.0.1', 0))
listener.listen(1)
port = listener.getsockname()[1]

def drip():
    conn, _ = listener.accept()
    conn.recv(4096)  # swallow WORKDIR
    try:
        while True:
            conn.sendall(b'x' * 2048)
            time.sleep(0.05)
    except OSError:
        pass
    finally:
        conn.close()

threading.Thread(target=drip, daemon=True).start()

addr = ('tcp', ('127.0.0.1', port))
worker_client.load_address = lambda: addr
started = time.monotonic()
status = worker_client.run('/tmp/drip-workdir')
elapsed = time.monotonic() - started
assert status in (5, 6), f'the client must give up on its own, got {status}'
assert elapsed < 30.0, (
    f'the client took {elapsed:.1f}s; the cap must stop it, not the hour deadline'
)
print('bounded reply after', round(elapsed, 2), 'status', status)
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(ok, "a never-ending reply must be bounded, got: {text}");
}

/// SEG-threshold honours the signed manifest the same way STL-mesh.py does: a
/// signed 16-bit sample of -1 (stored 0xFFFF) must be EXCLUDED at threshold
/// 128, not read as unsigned 65535 and included.
#[test]
fn seg_threshold_honors_the_signed_manifest() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import json, pathlib, shutil, sys, tempfile
import importlib.util
sys.path.insert(0, str(pathlib.Path('..').resolve()))  # the abi dir, for `params`
_spec = importlib.util.spec_from_file_location(
    'seg_threshold', str(pathlib.Path('..') / 'SEG-threshold.py')
)
seg_threshold = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(seg_threshold)

root = pathlib.Path(tempfile.mkdtemp(prefix='seg-threshold-signed-'))
try:
    (root / 'frames').mkdir()
    # One signed 16-bit sample: 0xFFFF is -1 at 16 bits stored.
    (root / 'frames' / 'frame.raw').write_bytes(b'\xff\xff')
    (root / 'manifest.json').write_text(json.dumps({
        'frames': [{'index': 1, 'file': 'frame.raw', 'width': 1, 'height': 1,
                    'bits': 16, 'signed': True}],
    }), encoding='utf-8')
    seg_threshold.process_batch(root)
    mask = (root / 'mask-0000.raw').read_bytes()
    assert mask == b'\x00', f'-1 must be excluded at threshold 128, got {mask!r}'
    print('ok')
finally:
    shutil.rmtree(root, ignore_errors=True)
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "SEG-threshold must exclude signed -1 at threshold 128: {text}"
    );
}

/// A failed run leaves a previous `result.json` untouched.
///
/// `result.json` is the completion marker: a reader trusts it to mean the run
/// finished. Writing it before the work completes - or half-writing it over a
/// previous document - would make a partial retry look like a finished task.
/// The gate plants a sentinel, forces a failure, and checks the sentinel
/// survived byte for byte.
#[test]
fn a_failed_run_does_not_touch_the_previous_result() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import numpy

# A workdir that BUILDS fine, so the run gets past the volume and only then
# fails - at the checkpoint after the inference. That is the case where a
# completion marker written early would look finished.
root, _document = staged()
sentinel = '{{"previous": "result", "untouched": true}}\n'
(root / 'result.json').write_text(sentinel, encoding='utf-8')

calls = {{'n': 0}}

def abandoned():
    # Stateful, not a first-call raise: the first checkpoint runs BEFORE the
    # inference, and a callable that raised there would prove nothing about
    # the post-inference path. Returning on the first call and raising on the
    # SECOND means the segmenter had to run for the refusal to fire, which is
    # what the counter assertion below pins.
    calls['n'] += 1
    if calls['n'] == 1:
        return
    raise monai_worker.TaskError('the client went away mid-task')

try:
    monai_worker.run_task(root, abandoned)
except monai_worker.TaskError as error:
    assert 'went away' in str(error), error
else:
    raise AssertionError('a task with an abandoning client must fail')
assert calls['n'] == 2, (
    f'the segmenter must have run before the refusal (two checkpoints), got {{calls}}'
)
assert (root / 'result.json').read_text(encoding='utf-8') == sentinel, (
    'a failed task rewrote result.json, so a partial retry looks finished'
)

# And no mask file was published either: the masks are written after the
# checkpoint that caught the abandonment.
leftover = sorted(p.name for p in root.glob('mask-*.raw'))
assert not leftover, f'a failed task left masks behind: {{leftover}}'
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "a failed run must leave the previous result untouched, got: {text}"
    );
}

/// Two runs must name different mask files, and the suffix must not be a
/// replayable pid+counter: a restarted container can reuse the same pid
/// (Docker permits pid reuse, including pid 1) and the counter restarts at
/// zero with it, so a retry into the same workdir would reuse the previous
/// run's filenames and the cleanup path could unlink masks the old
/// result.json still references.
#[test]
fn the_run_suffix_is_a_fresh_uuid_per_run() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import re
first = monai_worker._run_suffix()
second = monai_worker._run_suffix()
assert first != second, 'two runs must name different files'
assert re.fullmatch(r'[0-9a-f]{{32}}', first), f'not a uuid4 hex: {{first!r}}'
print('ok')
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(ok, "the run suffix must be a fresh uuid4 per run: {text}");
}

/// A malformed handoff is refused by NAME before the engine runs: each of
/// the four corruptions must produce a named refusal, never a traceback or a
/// silent default.
#[test]
fn monai_regression_rejects_invalid_handoff_metadata() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
import numpy

root, _ = staged()
path = root / 'volume.json'
original = json.loads(path.read_text(encoding='utf-8'))
for key, value, message in [
    ('shape', [3, 4, 0], 'shape'),
    ('frames', [1, 2], '3 z ranks'),
    ('frames', [1, 0, 3], 'not a frame number'),
    ('affine_ras', original['affine_ras'][:-1], 'sixteen'),
]:
    document = dict(original)
    document[key] = value
    path.write_text(json.dumps(document), encoding='utf-8')
    expect_refusal(lambda: monai_worker.read_handoff(root, numpy), message)
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(ok, "invalid handoff metadata must be refused: {text}");
}

/// A dropped client must not overwrite a previous run's outputs: the task
/// raises, but the already-written result and masks stay byte-identical.
#[test]
fn monai_regression_keeps_existing_outputs_if_the_client_drops_during_inference() {
    let Some(python) = interpreter() else { return };
    let body = format!(
        r#"{PROLOGUE}
from unittest.mock import Mock, patch

root, _ = staged()
result = root / 'result.json'
mask = root / 'mask-0000.raw'
result.write_bytes(b'previous result')
mask.write_bytes(b'previous mask')
segmenter = Mock()
checkpoint = Mock(side_effect=[None, monai_worker.TaskError('client disconnected')])
with patch.object(monai_worker, 'segmenter', return_value=segmenter):
    expect_refusal(lambda: monai_worker.run_task(root, checkpoint), 'client disconnected')

segmenter.segment.assert_called_once()
assert result.read_bytes() == b'previous result'
assert mask.read_bytes() == b'previous mask'
assert list(root.glob('mask-*.raw')) == [mask]
"#
    );
    let (ok, text) = python_snippet(&python, &body);
    assert!(
        ok,
        "a dropped client must leave existing outputs intact: {text}"
    );
}

/// The client verdict matrix covers exits 0/1/4/4/6 and the keepalive
/// decision: each reply shape maps to exactly one exit status and one
/// keepalive choice.
#[test]
fn monai_regression_client_reports_verdicts_and_closes_the_connection() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import contextlib, io, socket
from unittest.mock import Mock, patch
import worker_client

for chunks, status, diagnostic, heartbeat in [
    ([socket.timeout(), b'O', b'K\n'], 0, '', True),
    ([b'ERROR study refused\n'], 1, 'study refused', False),
    ([b''], 4, 'closed the connection', False),
    ([ConnectionResetError('reset')], 4, 'closed the connection', False),
    ([b'NOT OK\n'], 6, 'unexpected reply', False),
]:
    sock = Mock()
    sock.recv.side_effect = chunks
    stderr = io.StringIO()
    with patch.object(worker_client, 'load_address'), patch.object(
        worker_client, 'connect', return_value=sock
    ), contextlib.redirect_stderr(stderr):
        assert worker_client.run('/study with spaces') == status, chunks

    sent = [entry.args[0] for entry in sock.sendall.call_args_list]
    expected = [b'WORKDIR /study with spaces\n']
    if heartbeat:
        expected.append(b'KEEPALIVE\n')
    assert sent == expected, sent
    if diagnostic:
        assert diagnostic in stderr.getvalue(), stderr.getvalue()
    else:
        assert stderr.getvalue() == '', stderr.getvalue()
    sock.close.assert_called_once_with()
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "the client must preserve its reply and disconnect contract: {text}"
    );
}

/// A daemon that accepts and then drops before the request line completes is
/// a dropped connection (status 4), not a task refusal. The initial
/// `sendall(WORKDIR ...)` used to raise out of `run()` as a traceback and
/// exit 1, which reads as a failed task - a verdict only the daemon's own
/// `ERROR` line may deliver.
#[test]
fn an_initial_write_that_fails_reports_a_dropped_connection() {
    let Some(python) = interpreter() else { return };
    let body = r#"
import contextlib, io
from unittest.mock import Mock, patch
import worker_client

sock = Mock()
sock.sendall.side_effect = ConnectionResetError('reset')
stderr = io.StringIO()
with patch.object(worker_client, 'load_address'), patch.object(
    worker_client, 'connect', return_value=sock
), contextlib.redirect_stderr(stderr):
    assert worker_client.run('/study with spaces') == 4

assert 'closed the connection' in stderr.getvalue(), stderr.getvalue()
sock.close.assert_called_once_with()
"#;
    let (ok, text) = python_snippet(&python, body);
    assert!(
        ok,
        "a failed initial WORKDIR write must be a dropped connection, not a traceback: {text}"
    );
}

/// A non-loopback host in `worker.conf` is a configuration error (exit 7),
/// not a connect attempt. The daemon refuses to bind anything but loopback,
/// so a client that honoured an off-host address would send the study's
/// workdir path to whatever answers there.
#[test]
fn a_non_loopback_host_in_the_client_config_is_a_configuration_error() {
    let Some(python) = interpreter() else { return };
    if !cfg!(windows) {
        println!("skipped: worker.conf does not select the Unix transport");
        return;
    }
    let scratch = Scratch::new("host-config");
    std::fs::copy(
        demo().join("worker_client.py"),
        scratch.path().join("worker_client.py"),
    )
    .expect("client copy");
    std::fs::write(
        scratch.path().join("worker.conf"),
        "{\"host\": \"192.0.2.1\", \"port\": 8757}\n",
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
    assert_eq!(
        output.status.code(),
        Some(7),
        "a non-loopback host must be a configuration error, not a connect attempt: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("loopback") && stderr.contains("worker.conf"),
        "the refusal names the file and the loopback rule, got: {stderr}"
    );
}

/// A `monai_worker.port` holding a number outside 1..65535 is a configuration
/// error, not an OverflowError traceback. The config path validates the
/// configured port, but the published number is read fresh from the port
/// file and must be bounded the same way.
#[test]
fn a_published_port_out_of_range_is_a_configuration_error() {
    let Some(python) = interpreter() else { return };
    if !cfg!(windows) {
        println!("skipped: worker.conf does not select the Unix transport");
        return;
    }
    for published in ["70000\n", "0\n"] {
        let scratch = Scratch::new("port-config");
        std::fs::copy(
            demo().join("worker_client.py"),
            scratch.path().join("worker_client.py"),
        )
        .expect("client copy");
        std::fs::write(
            scratch.path().join("worker.conf"),
            "{\"host\": \"127.0.0.1\", \"port\": 0}\n",
        )
        .expect("worker config");
        std::fs::write(scratch.path().join("monai_worker.port"), published).expect("port file");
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
            "a published port of {published:?} must be a configuration error, got exit {:?}: {stderr}",
            output.status.code()
        );
        assert!(
            stderr.contains("monai_worker.port") && !stderr.contains("Traceback"),
            "the refusal names the port file and is not a traceback, got: {stderr}"
        );
    }
}

/// A dangling `worker.conf` symlink is a present directory entry, not an
/// absent config: `Path.exists()` follows the link and reads ABSENT, which
/// fell through to the default endpoint and contacted a daemon the operator
/// never configured. `os.path.lexists` sees the entry itself, so the read
/// reports it as a configuration error.
#[cfg(windows)]
#[test]
fn a_dangling_worker_conf_link_is_a_configuration_error() {
    let Some(python) = interpreter() else { return };
    let scratch = Scratch::new("dangling-config");
    std::fs::copy(
        demo().join("worker_client.py"),
        scratch.path().join("worker_client.py"),
    )
    .expect("client copy");
    let link = scratch.path().join("worker.conf");
    if std::os::windows::fs::symlink_file("no-such-target", &link).is_err() {
        println!("skipped: creating a symlink needs Developer Mode or elevation");
        return;
    }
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
        "a dangling worker.conf link must be a configuration error, not a fallback: {stderr}"
    );
    assert!(
        stderr.contains("worker.conf") && !stderr.contains("Traceback"),
        "the refusal names the path and is not a traceback, got: {stderr}"
    );
}

/// Both halves of the pair apply the same absence rule: the directory entry,
/// not the symlink target. `Path.exists()` follows links and reads a dangling
/// `worker.conf` as ABSENT, which fell through to the default endpoint and
/// contacted a daemon the operator never configured. The runtime case above
/// covers the client when the host permits symlinks; this pins the source of
/// the rule in BOTH files so a revert fails even where symlinks cannot be
/// created.
#[test]
fn both_processes_treat_a_dangling_worker_conf_as_present() {
    let client = std::fs::read_to_string(demo().join("worker_client.py")).expect("client source");
    let daemon = std::fs::read_to_string(demo().join("monai_worker.py")).expect("daemon source");
    for (name, source) in [("worker_client.py", &client), ("monai_worker.py", &daemon)] {
        assert!(
            source.contains("os.path.lexists(config)"),
            "{name} must test the directory entry itself, not its symlink target"
        );
        assert!(
            !source.contains("config.exists()"),
            "{name} must not follow symlinks when deciding absence"
        );
    }
}
