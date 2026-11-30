// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! T11: the three JPEG XL transfer syntaxes survive the `/frames` dispatch.
//!
//! The conformance statement claims `.110/.111/.112` are "served as-is with
//! `image/jxl` and the mandatory `transfer-syntax=` parameter". Ingress (STOW
//! accept, store, serve) was already covered; what was NOT proven is that a
//! frame request reaches the stored codestream UNCHANGED for all three
//! syntaxes. Storing an instance and reading it back through `/frames/1` is the
//! only way to see the dispatch actually choose that path, because each
//! transfer syntax has its own codec and only one of them can be selected per
//! instance.

#![forbid(unsafe_code)]
#![cfg(feature = "transcode")]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};

use clarus_adapters::codec::ts_uid;
use clarus_core::http::conn::Timeouts;
use clarus_core::http::status;
use clarus_server::config::Config;
use clarus_server::shadow::ShadowTier;
use clarus_server::sse_fanout::DualEventSink;
use clarus_server::state::AppState;

const STUDY: &str = "1.2.826.0.1.3680043.10.1234.9501";
const SERIES: &str = "1.2.826.0.1.3680043.10.1234.9502";
const SOP: &str = "1.2.826.0.1.3680043.10.1234.9503";

/// Enhanced CT Image Storage SOP Class UID, from
/// `standard/ps3.6/sop-class-uids.json`.
const ENHANCED_CT_IMAGE_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2.1";

/// The real codestreams already used by `jxl_decode.rs`, so the probe runs
/// against bytes an independent encoder produced rather than a fabricated
/// payload that any pass-through would echo.
const JXL_LOSSLESS: &[u8] = include_bytes!("fixtures/jxl/lossless_8x8_4x4.jxl");
const JXL_VARDCT: &[u8] = include_bytes!("fixtures/jxl/vardct_200x200.jxl");
const JXL_JBR: &[u8] = include_bytes!("fixtures/jxl/jbr_200x200.jxl");

/// The three JPEG XL transfer syntaxes, each with its own fixture.
const CODECS: [(&str, &str, &[u8], u16, u16); 3] = [
    (ts_uid::JXL_LOSSLESS, "JPEG XL Lossless", JXL_LOSSLESS, 4, 4),
    (
        ts_uid::JXL_JPEG_RECOMPRESSION,
        "JPEG XL JPEG Recompression",
        JXL_JBR,
        200,
        200,
    ),
    (ts_uid::JXL, "JPEG XL VarDCT", JXL_VARDCT, 200, 200),
];

/// Append one Explicit VR Little Endian element, padding the value to an even
/// length.
///
/// PS3.5 7.1: every Value Field is padded to an even number of bytes and the
/// pad is counted in the length. Writing an odd length without the pad leaves
/// the reader one byte short at the next tag, and every attribute after it then
/// reads as absent - which is indistinguishable from a genuinely missing
/// attribute unless the fixture is built carefully.
fn explicit_element(buf: &mut Vec<u8>, group: u16, element: u16, value: &[u8]) {
    // The VR comes from the PS3.6 dictionary, never from a literal beside the
    // tag: a wrong VR turns the element into something a strict reader cannot
    // interpret.
    let vr_str = clarus_adapters::codec::vr_dict::vr_for_tag(group, element);
    let vr: [u8; 2] = vr_str.as_bytes().try_into().unwrap_or(*b"UN");
    buf.extend_from_slice(&group.to_le_bytes());
    buf.extend_from_slice(&element.to_le_bytes());
    buf.extend_from_slice(&vr);
    let mut padded = value.to_vec();
    if !padded.len().is_multiple_of(2) {
        // PS3.5 6.2: string VRs pad with SPACE except UI, which pads with NUL;
        // the binary VRs pad with NUL. The shared pad helper plus the UI
        // exception is the one rule, so a fixture cannot drift from the reader.
        let pad = if vr == *b"UI" || !clarus_adapters::bit_depth::vr_pads_with_space(vr) {
            0x00
        } else {
            b' '
        };
        padded.push(pad);
    }
    // PS3.5 Table 7.1-1 via the shared width-class table (OB/OW/SQ/UN/... take
    // the 12-byte extended header; everything else the 8-byte short form).
    if clarus_adapters::bit_depth::vr_uses_extended_header(vr) {
        buf.extend_from_slice(&[0, 0]);
        buf.extend_from_slice(&(padded.len() as u32).to_le_bytes());
    } else {
        buf.extend_from_slice(&(padded.len() as u16).to_le_bytes());
    }
    buf.extend_from_slice(&padded);
}

/// True when the instance declares (7FE0,0010) with an undefined length.
///
/// PS3.5 A.4: encapsulated Pixel Data has no length field value - the Item
/// structure delimits it - so the four bytes after the VR/reserved are
/// FFFFFFFF. A defined length here is a non-conformant encapsulation even
/// though several readers tolerate it. The tag is found by walking the dataset
/// element headers, never by raw byte search.
fn has_undefined_length_pixel_data(data: &[u8]) -> bool {
    let Some(at) = find_top_level_element(data, (0x7FE0, 0x0010)) else {
        return false;
    };
    // PixelData is OB: VR(2) + reserved(2) + 4-byte length, so the length field
    // sits 8 bytes after the tag.
    data.get(at + 8..at + 12)
        .is_some_and(|len| len == [0xFF, 0xFF, 0xFF, 0xFF])
}

/// Whether the File Meta Information group (0002) carries `tag`, matched at an
/// ELEMENT boundary.
///
/// A raw byte search matched the four tag bytes inside a UID value and reported
/// (0002,0016) present when no such element existed - the Version tag is only
/// the tag at a group-0002 element header.
fn has_tag(data: &[u8], tag: (u16, u16)) -> bool {
    let mut pos = if data.len() >= 132 && &data[128..132] == b"DICM" {
        132
    } else {
        0
    };
    // PS3.10 7.1: the File Meta Information group is always Explicit VR LE.
    while pos + 4 <= data.len() {
        let g = u16::from_le_bytes([data[pos], data[pos + 1]]);
        if g != 0x0002 {
            return false; // the meta group ended without the tag
        }
        let e = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
        pos += 4;
        let Some(vr) = data.get(pos..pos + 2) else {
            return false;
        };
        let extended = clarus_adapters::bit_depth::vr_uses_extended_header([vr[0], vr[1]]);
        pos += 2;
        let len = if extended {
            if pos + 6 > data.len() {
                return false;
            }
            pos += 2;
            let l = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                as usize;
            pos += 4;
            l
        } else {
            if pos + 2 > data.len() {
                return false;
            }
            let l = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            l
        };
        if (g, e) == tag {
            return true;
        }
        pos += len;
    }
    false
}

/// The byte offset of the first TOP-LEVEL dataset element with `tag`, walking
/// element headers (skipping the meta group and nested item/sequence streams)
/// rather than searching raw bytes.
fn find_top_level_element(data: &[u8], tag: (u16, u16)) -> Option<usize> {
    let mut pos = if data.len() >= 132 && &data[128..132] == b"DICM" {
        132
    } else {
        0
    };
    // Skip the meta group.
    while pos + 4 <= data.len() {
        let g = u16::from_le_bytes([data[pos], data[pos + 1]]);
        if g != 0x0002 {
            break;
        }
        pos += 4;
        let vr = data.get(pos..pos + 2)?;
        let extended = clarus_adapters::bit_depth::vr_uses_extended_header([vr[0], vr[1]]);
        pos += 2;
        if extended {
            if pos + 6 > data.len() {
                return None;
            }
            pos += 2;
            let l = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                as usize;
            pos += 4 + l;
        } else {
            if pos + 2 > data.len() {
                return None;
            }
            let l = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2 + l;
        }
    }
    let mut depth = 0usize;
    while pos + 4 <= data.len() {
        let g = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let e = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
        // PS3.5 7.5: group FFFE carries no VR - the four bytes after the tag
        // are a length.
        if g == 0xFFFE {
            if pos + 8 > data.len() {
                return None;
            }
            let len =
                u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                    as usize;
            match (e, len) {
                (0xE000, 0xFFFF_FFFF) => {
                    depth += 1;
                    pos += 8;
                }
                (0xE000, _) => pos += 8 + len,
                (0xE00D | 0xE0DD, _) => {
                    depth = depth.saturating_sub(1);
                    pos += 8;
                }
                _ => pos += 8,
            }
            continue;
        }
        pos += 4;
        if depth == 0 && (g, e) == tag {
            return Some(pos - 4);
        }
        let vr = data.get(pos..pos + 2)?;
        let extended = clarus_adapters::bit_depth::vr_uses_extended_header([vr[0], vr[1]]);
        pos += 2;
        let len = if extended {
            if pos + 6 > data.len() {
                return None;
            }
            pos += 2;
            let l = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                as usize;
            pos += 4;
            l
        } else {
            if pos + 2 > data.len() {
                return None;
            }
            let l = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            l
        };
        if len == 0xFFFF_FFFF {
            depth += 1;
            continue;
        }
        pos += len;
        if !len.is_multiple_of(2) {
            pos += 1;
        }
    }
    None
}

/// One single-frame JPEG XL instance in encapsulated Pixel Data.
///
/// PS3.5 A.4.12 requires each frame to be one Fragment, so the codestream goes
/// into a single Item with no Basic Offset Table.
fn jxl_instance(ts: &str, rows: u16, columns: u16, codestream: &[u8]) -> Vec<u8> {
    let mut d = Vec::with_capacity(codestream.len() + 512);
    d.extend_from_slice(&[0u8; 128]);
    d.extend_from_slice(b"DICM");
    // (0002,0000) File Meta Information Group Length, UL. PS3.10 7.1 makes it
    // Type 1 and the reader uses it to bound the meta group.
    //
    // PS3.10 Table 7.1-1 fixes the File Meta Information for a Part 10 file:
    // (0002,0001) Version, (0002,0002) Media Storage SOP Class UID,
    // (0002,0003) Media Storage SOP Instance UID and (0002,0010) Transfer
    // Syntax UID are all Type 1. (0002,0016) is Source Application Entity
    // Title (VR AE), NOT a class UID - writing the class UID there produced a
    // header no conformant reader can interpret, even though this parser
    // happened to accept it.
    let meta: Vec<u8> = {
        let mut m = Vec::new();
        // (0002,0001) File Meta Information Version, OB, two bytes.
        explicit_element(&mut m, 0x0002, 0x0001, &[0x00, 0x01]);
        explicit_element(&mut m, 0x0002, 0x0002, ENHANCED_CT_IMAGE_STORAGE.as_bytes());
        explicit_element(&mut m, 0x0002, 0x0003, SOP.as_bytes());
        // UI values carry no explicit NUL here: `explicit_element` pads them.
        explicit_element(&mut m, 0x0002, 0x0010, ts.as_bytes());
        explicit_element(&mut m, 0x0002, 0x0012, b"1.2.826.0.1.3680043.10.1234");
        explicit_element(&mut m, 0x0002, 0x0013, b"1");
        m
    };
    explicit_element(&mut d, 0x0002, 0x0000, &(meta.len() as u32).to_le_bytes());
    d.extend_from_slice(&meta);
    explicit_element(&mut d, 0x0008, 0x0016, ENHANCED_CT_IMAGE_STORAGE.as_bytes());
    explicit_element(&mut d, 0x0008, 0x0018, SOP.as_bytes());
    // PS3.5 7.1: the Data Set is ordered by ascending tag. An out-of-order
    // element is not a syntax error the reader can recover from - it has no
    // length to skip past the element it did not expect - so the walk would end
    // there and the required tags after it read as absent.
    explicit_element(&mut d, 0x0008, 0x0060, b"CT");
    explicit_element(&mut d, 0x0010, 0x0010, b"JXL^DISPATCH ");
    explicit_element(&mut d, 0x0010, 0x0020, b"JXLDISPATCH01");
    explicit_element(&mut d, 0x0020, 0x000D, STUDY.as_bytes());
    explicit_element(&mut d, 0x0020, 0x000E, SERIES.as_bytes());
    explicit_element(&mut d, 0x0028, 0x0002, &1u16.to_le_bytes());
    explicit_element(&mut d, 0x0028, 0x0004, b"MONOCHROME2 ");
    explicit_element(&mut d, 0x0028, 0x0008, b"1 ");
    explicit_element(&mut d, 0x0028, 0x0010, &rows.to_le_bytes());
    explicit_element(&mut d, 0x0028, 0x0011, &columns.to_le_bytes());
    explicit_element(&mut d, 0x0028, 0x0100, &8u16.to_le_bytes());
    explicit_element(&mut d, 0x0028, 0x0101, &8u16.to_le_bytes());
    explicit_element(&mut d, 0x0028, 0x0102, &7u16.to_le_bytes());
    explicit_element(&mut d, 0x0028, 0x0103, &0u16.to_le_bytes());

    // (7FE0,0010) OB, UNDEFINED length (FFFFFFFF) - PS3.5 A.4 requires it for
    // encapsulated Pixel Data. The Item structure is otherwise the same: an
    // empty Basic Offset Table, one Item carrying the codestream, then the
    // Sequence Delimitation Item.
    let mut items = Vec::new();
    // PS3.5 A.4: the Basic Offset Table is the FIRST Item and is an EMPTY one
    // for a single fragment (length 0).
    items.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0, 0x00, 0x00, 0x00, 0x00]);
    items.extend_from_slice(&[0xFE, 0xFF, 0x00, 0xE0]);
    let item_len = codestream.len() + usize::from(!codestream.len().is_multiple_of(2));
    items.extend_from_slice(&(item_len as u32).to_le_bytes());
    items.extend_from_slice(codestream);
    if item_len != codestream.len() {
        items.push(0);
    }
    items.extend_from_slice(&[0xFE, 0xFF, 0xDD, 0xE0, 0x00, 0x00, 0x00, 0x00]);
    d.extend_from_slice(&0x7FE0u16.to_le_bytes());
    d.extend_from_slice(&0x0010u16.to_le_bytes());
    d.extend_from_slice(b"OB");
    d.extend_from_slice(&[0, 0]);
    // PS3.5 A.4: encapsulated Pixel Data has UNDEFINED length; the Item
    // structure, not a byte count, carries the framing.
    d.extend_from_slice(&u32::MAX.to_le_bytes());
    d.extend_from_slice(&items);
    d
}

// -- Server harness ------------------------------------------------------

struct TestServer {
    addr: SocketAddr,
    /// Kept so `Drop` can signal the accept loop to stop.
    shutdown: clarus_core::shutdown::Shutdown,
    /// The serving thread, joined in `Drop` so a test cannot leave a listener
    /// (and its temp directory) behind - including when an assertion fails,
    /// because `Drop` runs on unwind too.
    handle: Option<std::thread::JoinHandle<()>>,
    _temp: tempfile::TempDir,
}

impl TestServer {
    fn start() -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        let btree_root = temp.path().join("btree");
        let manifest_dir = btree_root.join("manifests");
        let idx_dir = btree_root.join("idx");
        std::fs::create_dir_all(&manifest_dir).expect("manifests dir");
        std::fs::create_dir_all(&idx_dir).expect("idx dir");

        let mut config = Config::test_default();
        config.btree.manifest_dir = manifest_dir.to_string_lossy().to_string();
        config.btree.idx_dir = idx_dir.to_string_lossy().to_string();
        config.port = 0;
        config.min_free_disk_mb = 0;
        config.min_free_disk_pct = 0.0;

        let state = AppState {
            cas: clarus_adapters::storage::ContentAddressedStorage::new(temp.path().join("cas"))
                .expect("open cas"),
            codec_registry: clarus_adapters::codec::CodecRegistry::default(),
            ups_events: DualEventSink::new(),
            start_time: Instant::now(),
            metrics_ring: Arc::new(StdRwLock::new(std::collections::VecDeque::new())),
            log_buffer: Arc::new(StdRwLock::new(std::collections::VecDeque::new())),
            maintenance: Arc::new(StdRwLock::new(
                clarus_server::state::MaintenanceState::default(),
            )),
            #[cfg(feature = "s3")]
            s3: std::sync::Arc::new(std::sync::OnceLock::new()),
            cold_cas: None,
            shadow: ShadowTier::new(idx_dir.clone()),
            study_scanner: clarus_core::query::StudyScanner::new(manifest_dir, idx_dir.clone()),
            config: config.clone(),
            workitems_dir: btree_root.join("workitems"),
            commitments_dir: btree_root.join("commitments"),
            transcode_pool: clarus_server::state::TranscodePool::new(32),
            readiness: clarus_server::handlers::readiness::Readiness::new(),
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let state = Arc::new(state);
        let shutdown = clarus_core::shutdown::Shutdown::new();
        let timeouts = Timeouts::from_secs(10, 30, 5, 60);
        // A CLONE of the shutdown goes to the thread; the original stays here so
        // Drop has something to signal.
        let thread_shutdown = shutdown.clone();
        let handle = std::thread::spawn(move || {
            clarus_server::serve::serve(listener, state, thread_shutdown, timeouts, u32::MAX);
        });
        Self {
            addr,
            shutdown,
            handle: Some(handle),
            _temp: temp,
        }
    }

    fn store(&self, instance: &[u8]) {
        let r = self.post("/dicomweb/studies", "application/dicom", instance);
        assert!(
            r.status == status::OK || r.status == status::ACCEPTED,
            "STOW must be accepted, got {}: {}",
            r.status,
            String::from_utf8_lossy(&r.body)
        );
        // A 200 with a Failure Reason in the response body is a REJECTED
        // instance: PS3.18 10.5 wraps the status per instance, so the HTTP code
        // alone does not mean the instance is stored and retrievable.
        let text = String::from_utf8_lossy(&r.body);
        assert!(
            !text.contains("\"00081198\"") && !text.contains("Failed"),
            "STOW reported a per-instance failure: {text}"
        );
    }

    fn get(&self, path: &str, headers: &[(&str, &str)]) -> Response {
        self.request("GET", path, headers, None)
    }

    fn post(&self, path: &str, content_type: &str, body: &[u8]) -> Response {
        self.request("POST", path, &[("Content-Type", content_type)], Some(body))
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Response {
        let mut stream = TcpStream::connect(self.addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("timeout");
        let body = body.unwrap_or(&[]);
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.addr.port(),
            body.len()
        );
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let mut req = head.into_bytes();
        req.extend_from_slice(body);
        stream.write_all(&req).expect("write");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).expect("read");
        Response::parse(&buf)
    }
}

struct Response {
    status: u16,
    headers: HashMap<String, Vec<String>>,
    body: Vec<u8>,
}

impl Response {
    fn parse(buf: &[u8]) -> Self {
        let end = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header terminator");
        let head = String::from_utf8_lossy(&buf[..end]).to_string();
        let status: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .expect("status");
        let mut headers: HashMap<String, Vec<String>> = HashMap::new();
        for line in head.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                headers
                    .entry(k.trim().to_ascii_lowercase())
                    .or_default()
                    .push(v.trim().to_string());
            }
        }
        let mut body = buf[end + 4..].to_vec();
        let chunked = headers
            .get("transfer-encoding")
            .is_some_and(|v| v.first().is_some_and(|s| s.contains("chunked")));
        if chunked {
            body = decode_chunked(&body).expect("chunked body");
        }
        Self {
            status,
            headers,
            body,
        }
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(name)
            .and_then(|v| v.first())
            .map(String::as_str)
    }

    fn boundary(&self) -> String {
        let ct = self.header("content-type").unwrap_or_default();
        ct.split("boundary=")
            .nth(1)
            .map(|b| b.trim_matches('"').to_string())
            .unwrap_or_default()
    }

    /// The multipart body split into `(part headers, part body)`.
    fn parts(&self) -> Vec<(String, Vec<u8>)> {
        let boundary = self.boundary();
        let marker = format!("--{boundary}");
        let mut out = Vec::new();
        let mut pos = 0usize;
        let bytes = &self.body;
        while let Some(start) = find(&bytes[pos..], marker.as_bytes()) {
            let after = pos + start + marker.len();
            if bytes[after..].starts_with(b"--") {
                break;
            }
            let sep = *b"\r\n\r\n";
            let Some(head_end) = find(&bytes[after..], &sep) else {
                break;
            };
            let head = String::from_utf8_lossy(&bytes[after..after + head_end]).to_string();
            let body_start = after + head_end + sep.len();
            let Some(next) = find(&bytes[body_start..], marker.as_bytes()) else {
                break;
            };
            let mut body_end = body_start + next;
            if body_end >= 2 && &bytes[body_end - 2..body_end] == b"\r\n" {
                body_end -= 2;
            }
            out.push((head, bytes[body_start..body_end].to_vec()));
            pos = body_start + next;
        }
        out
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn decode_chunked(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = find(&data[pos..], b"\r\n")?;
        let size_line = std::str::from_utf8(&data[pos..pos + line_end]).ok()?;
        let size = usize::from_str_radix(size_line.split(';').next()?.trim(), 16).ok()?;
        pos += line_end + 2;
        if size == 0 {
            // RFC 9112 7.1.2: the zero-size chunk ends the message and is
            // followed by a trailer (optional header lines) terminated by an
            // EMPTY line. Consume it so the returned body stops at the real end;
            // a message that closes before the blank line is truncated.
            loop {
                let term = find(&data[pos..], b"\r\n")?;
                pos += term + 2;
                if term == 0 {
                    break;
                }
            }
            break;
        }
        out.extend_from_slice(data.get(pos..pos + size)?);
        pos += size + 2;
    }
    Some(out)
}

impl Drop for TestServer {
    fn drop(&mut self) {
        // Signal first, then join: the thread only exits once the accept loop
        // observes the flag, and joining before signalling would block until
        // the next connection (which never comes).
        self.shutdown.request_stop();
        if let Some(handle) = self.handle.take() {
            // The temp directory is removed by `_temp`'s own Drop, which runs
            // AFTER this one, so the server is not deleted underneath itself.
            //
            // A PANIC in the serving thread must fail the test. Discarding the
            // JoinHandle's result (`let _ = handle.join()`) reported it as a
            // pass: the assertions about the response body ran before the thread
            // was joined, so a server that panicked while serving could still
            // leave every assertion green.
            //
            // A panic inside Drop would abort the process instead of failing one
            // test - and it would do so during unwinding when the test is already
            // failing for another reason. `thread::panicking()` distinguishes the
            // two: report the join failure only when nothing else is unwinding.
            if let Err(payload) = handle.join()
                && !std::thread::panicking()
            {
                panic!("the serving thread panicked: {payload:?}");
            }
        }
    }
}

fn frame_path() -> String {
    format!("/dicomweb/studies/{STUDY}/series/{SERIES}/instances/{SOP}/frames/1")
}

/// The value of one header field in a part, matched case-insensitively.
fn part_header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// Validate a frame part's Content-Type: media type `image/jxl` plus a
/// `transfer-syntax=` parameter naming `ts`.
///
/// A part may carry any number of OTHER headers, and the earlier check searched
/// the whole header block for the two substrings - so a part whose
/// `Content-Type` was `application/octet-stream` with an `X-Debug:` line that
/// happened to spell `image/jxl; transfer-syntax=...` passed both checks. The
/// media type and its parameter must come from the Content-Type field itself.
fn validate_jxl_part_content_type(head: &str, ts: &str) -> Result<(), String> {
    let content_type = part_header(head, "content-type")
        .ok_or_else(|| "the part has no Content-Type header".to_string())?;
    let mut params = content_type.split(';');
    let media_type = params.next().unwrap_or("").trim();
    if !media_type.eq_ignore_ascii_case("image/jxl") {
        return Err(format!(
            "Content-Type media type is {media_type:?}, expected image/jxl"
        ));
    }
    let has_transfer_syntax = params.any(|param| {
        param.split_once('=').is_some_and(|(key, value)| {
            key.trim().eq_ignore_ascii_case("transfer-syntax") && value.trim() == ts
        })
    });
    if !has_transfer_syntax {
        return Err(format!(
            "Content-Type has no transfer-syntax={ts} parameter: {content_type:?}"
        ));
    }
    Ok(())
}

// -- The probe -----------------------------------------------------------

/// D3: the Content-Type check reads the Content-Type field, not every header.
/// A lying part whose media type is octet-stream but whose X-Debug header
/// spells the JXL tokens must be rejected.
#[test]
fn a_part_whose_media_type_is_not_image_jxl_is_rejected() {
    let ts = ts_uid::JXL_LOSSLESS;
    let lying = format!(
        "Content-Type: application/octet-stream\r\nX-Debug: image/jxl; transfer-syntax={ts}\r\n"
    );
    assert!(
        validate_jxl_part_content_type(&lying, ts).is_err(),
        "a lying part must not pass"
    );

    let good = format!("Content-Type: image/jxl; transfer-syntax={ts}\r\n");
    assert!(
        validate_jxl_part_content_type(&good, ts).is_ok(),
        "a correct part passes"
    );
}

/// Each JPEG XL transfer syntax, stored once, is served at `/frames/1` as the
/// UNCHANGED codestream with `image/jxl` and its own `transfer-syntax`.
#[test]
fn every_jxl_transfer_syntax_is_dispatched_to_frames_unchanged() {
    for (ts, name, codestream, rows, columns) in CODECS {
        let srv = TestServer::start();
        let instance = jxl_instance(ts, rows, columns, codestream);
        // PS3.5 A.4: encapsulated Pixel Data has UNDEFINED length. Asserted on
        // the fixture itself so a defined-length regression cannot make the rest
        // of this test pass against a non-conformant encapsulation.
        assert!(
            has_undefined_length_pixel_data(&instance),
            "{name}: the fixture must carry undefined-length (FFFFFFFF) Pixel Data"
        );
        // PS3.10 Table 7.1-1: (0002,0002) holds the Media Storage SOP Class UID,
        // and (0002,0016) is Source Application Entity Title - not a class UID.
        assert!(
            !has_tag(&instance, (0x0002, 0x0016)),
            "{name}: a Part 10 File Meta block must not carry a class UID at (0002,0016)"
        );
        assert!(
            has_tag(&instance, (0x0002, 0x0001))
                && has_tag(&instance, (0x0002, 0x0002))
                && has_tag(&instance, (0x0002, 0x0003)),
            "{name}: the File Meta block needs the (0002,0001/0002/0003) Type 1 set"
        );
        // Parse the fixture with the SAME parser STOW uses, so a rejection
        // names the attribute rather than surfacing as an opaque 400.
        let parser = clarus_adapters::dicom_rs::DicomRsParser;
        use clarus_ports::dicom::DicomParser as _;
        match parser.extract_metadata(&instance) {
            Ok(meta) => println!(
                "{name}: parsed study={} series={} sop={} modality={}",
                meta.study_instance_uid,
                meta.series_instance_uid,
                meta.sop_instance_uid,
                meta.modality
            ),
            Err(e) => panic!("{name}: the fixture must parse: {e}"),
        }
        srv.store(&instance);

        // First with no Accept at all: proves the route itself serves the
        // stored instance before the media-type negotiation is exercised.
        let plain = srv.get(&frame_path(), &[]);
        assert_eq!(
            plain.status,
            status::OK,
            "{name}: /frames/1 with no Accept must serve the instance, got {}: {}",
            plain.status,
            String::from_utf8_lossy(&plain.body)
        );

        let accept = format!("multipart/related; type=\"image/jxl\"; transfer-syntax={ts}");
        let r = srv.get(&frame_path(), &[("Accept", &accept)]);
        assert_eq!(
            r.status,
            status::OK,
            "{name}: /frames/1 must serve a stored JXL instance, got {}: {}",
            r.status,
            String::from_utf8_lossy(&r.body)
        );

        let parts = r.parts();
        assert_eq!(parts.len(), 1, "{name}: one frame is one part");
        let (head, body) = &parts[0];

        validate_jxl_part_content_type(head, ts)
            .unwrap_or_else(|e| panic!("{name}: {e}, got part headers {head:?}"));
        // "served as-is": the stored fragment must come back byte-for-byte. A
        // decode-and-reencode would also produce a decodable frame, so the
        // comparison is the only assertion that proves the pass-through.
        //
        // The stored fragment is the codestream plus the PS3.5 A.4 even-length
        // pad byte when the codestream's own length is odd - the pad is part of
        // what was stored, so it is part of what is served. Comparing against
        // the bare codestream would fail on a conformant store for a reason
        // that has nothing to do with the dispatch.
        let mut stored = codestream.to_vec();
        if !stored.len().is_multiple_of(2) {
            stored.push(0);
        }
        assert_eq!(
            body, &stored,
            "{name}: the stored fragment must be served unchanged"
        );
        assert!(
            body.starts_with(codestream),
            "{name}: the served bytes begin with the original codestream"
        );
    }
}
