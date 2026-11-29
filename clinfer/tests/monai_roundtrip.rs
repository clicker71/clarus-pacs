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
        // The client and the daemon must both find their config beside their
        // own file, so the client runs from a copy and the config is copied
        // to both places below.
        let client_dir = config.path().join("client");
        std::fs::create_dir_all(&client_dir).expect("client directory");
        std::fs::copy(
            demo().join("worker_client.py"),
            client_dir.join("worker_client.py"),
        )
        .expect("client copy");
        std::fs::copy(
            config.path().join("worker.conf"),
            client_dir.join("worker.conf"),
        )
        .expect("client config copy");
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
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("daemon starts");
        let mut daemon = Self { child, config };
        daemon.wait_until_listening();
        daemon
    }

    /// Wait for the daemon's own ready marker. Reported as a panic naming
    /// the reason, so a demo that cannot start says why instead of hanging.
    fn wait_until_listening(&mut self) {
        let started = Instant::now();
        let port_file = self.config.path().join("monai_worker.port");
        loop {
            if port_file.is_file() {
                let port = std::fs::read_to_string(&port_file).expect("published port");
                // The client reads the port from beside its own file, so the
                // number is copied into the client's directory: a client and
                // a daemon that disagreed about the port would look like a
                // daemon that never answers.
                std::fs::write(self.config.path().join("client/monai_worker.port"), port)
                    .expect("client port copy");
                return;
            }
            if started.elapsed() > Duration::from_secs(60) {
                panic!("the daemon did not publish a port within 60 s");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn client(&self, python: &Path, workdir: &Path) -> std::process::Output {
        Command::new(python)
            .arg(self.config.path().join("client/worker_client.py"))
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
    for index in 0..FRAMES {
        let mask = workdir.path().join(format!("mask-{index:04}.raw"));
        let meta = std::fs::metadata(&mask).expect("one mask file per frame");
        // One bit per pixel, each 4-pixel row padded to a byte: one byte per
        // row, four rows per frame (abi/README.md 4.6).
        assert_eq!(meta.len(), 4, "4x4 mask is 4 bytes");
    }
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
