#!/usr/bin/env python3
"""Resident MONAI worker: load the model once, serve work directories.

The cost this pattern removes is the one every one-shot processor pays: a
MONAI Bundle's import and weight load, tens of seconds on a cold start and
seconds on a warm one, repeated per study. The daemon pays it once at start
and then answers `worker_client.py` for as long as it runs.

Protocol (worker_client.py is the only intended peer):

    WORKDIR <absolute workdir>\\n      start a task; one at a time
    KEEPALIVE\\n                       "still here"; resets the silence timer
    -> OK\\n | ERROR <reason>\\n        then the daemon closes the connection

`result.json` is written by THIS process, under a temporary name and
renamed into place, before `OK` is sent.

Operational rules, in the order they bite:

- ONE task at a time, and at most one more waiting: the listening backlog is
  1, and a connection is served to completion before the next is accepted.
- The work directory is read fresh for every task. Nothing about a study is
  cached, so two runs of the same study are two independent computations.
- The workdir arrives from the client, so it is validated here: an absolute
  path, an existing directory, and a `manifest.json` this process can read.
- A task whose client has gone silent for longer than HEARTBEAT_SECS is
  abandoned at the next checkpoint. The client keepalives at half of that.
  A failed send reports the same thing even faster, and it is the signal
  that does not lie: `recv` on a half-open socket reports the peer alive
  until the OS gives up, which is why the CLIENT keeps sending. The
  checkpoints are at the task's boundaries, so a client that dies DURING the
  inference is not noticed until it returns: the delay in noticing abandoned
  work is bounded by one inference run, which is the same budget the study
  itself was given (clinfer's `timeout_secs`).

Geometry (abi/README.md 3.1.1): the manifest carries per-frame
`pixel_spacing`, `position` and `orientation` only when the source instance
declared them. A 3-D bundle needs all three, so a study that lacks any of
them is refused with `ERROR` rather than given a default: a fabricated
spacing produces a mask that is wrong in a way no later check catches. The
slices must also lie ON the line fitted through the stack - a sideways-shifted
slice keeps its projection onto the normal, so projecting alone would place it
on a line it is not on and the affine would drop the offset.

Masks are UNPACKED: one byte per pixel, value 0 or 1, written as a plane per
z rank. clinfer owns the PS3.5 8.1 packing - the bit order inside a byte,
the run across row ends and the end-of-field padding - so the producer writes
`rows * cols` bytes per frame and nothing else. Do not assume the file's
bytes appear verbatim in the segmentation.

Start the daemon (once, by the operator, outside any timed run):

    python monai_worker.py

Environment, read by the daemon itself (never inherited from clinfer, whose
child environment is cleared - abi/README.md 2):

    MONAI_BUNDLE_ROOT   directory holding the bundle, default
                        ~/.monai/bundles (see README.md)
    MONAI_BUNDLE_NAME   bundle directory name, default spleen_ct_segmentation
    MONAI_DEVICE        torch device, default cuda; `cpu` for a demo machine

See README.md in this directory for the pattern, the licence note and the
clinical vocabulary.
"""

import errno
import importlib
import json
import os
import pathlib
import select
import signal
import socket
import stat
import sys
import tempfile
import threading
import time
import uuid

# Address of the daemon. On Unix this is a filesystem socket with 0600
# permissions, so the filesystem is the access control; on Windows it is
# loopback TCP, where every local process can connect and the mitigation is
# the work-directory validation below. Both mirror `worker_client.py`.
SOCKET_PATH = pathlib.Path(__file__).with_name("monai_worker.sock")
# `ProtectSystem=strict` (the systemd unit) makes the directory that holds
# this script read-only, so the socket cannot be created beside it there.
# `MONAI_SOCKET_DIR` points it at a writable runtime directory instead; the
# default stays beside the script, where the dev layout and the Unix
# transport check run.
_socket_dir = os.environ.get("MONAI_SOCKET_DIR")
if _socket_dir:
    SOCKET_PATH = pathlib.Path(_socket_dir) / SOCKET_PATH.name
TCP_HOST = "127.0.0.1"
TCP_PORT = 8757

# The directory a client's workdir must live under, when set. The Windows
# transport has no caller authentication, so this is the one bound that stops
# an arbitrary local process from naming any directory the worker account can
# read. Unset means no bound, which is the operator-accepted default for the
# demo; a site that runs untrusted local processes must set it and keep the
# root writable only by the trusted caller and the worker. Ownership of the
# root itself is the operator's to enforce - the check here is containment.
WORK_ROOT = os.environ.get("MONAI_WORK_ROOT")

# Seconds of client silence after which a task is abandoned. The client
# keepalives every half of this; the margin is what lets one keepalive be
# lost without ending a live task.
HEARTBEAT_SECS = 5.0

# Seconds the Unix-socket existence probe waits before declaring a socket
# BUSY. A live daemon whose backlog is full makes a BLOCKING connect hang
# indefinitely; this bound turns that into a refusal, and a stale socket
# answers ECONNREFUSED at once so it never reaches the wait.
PROBE_TIMEOUT_SECS = 2.0

# Seconds a Unix-socket file must have existed before the daemon will unlink
# it as stale. A socket that is BOUND but not yet LISTENING (the chmod below
# leaves that window open) answers ECONNREFUSED exactly like a stale one, so
# the unlink needs this age guard to avoid deleting a live peer's socket.
STALE_SOCKET_SECS = 2.0

# Largest request line accepted. `WORKDIR <path>` is far shorter; the bound
# only stops a peer that never sends a newline from growing the buffer.
MAX_REQUEST_BYTES = 4096

# Seconds a connection has to complete its line before it is closed. The
# serve loop is one connection at a time with a backlog of 1, so a peer that
# connects and says nothing would otherwise hold the daemon for as long as
# its socket lives. Well above a client's connect-and-send, which is one
# write after `connect`, and well below the timeout clinfer would wait.
LINE_DEADLINE_SECS = 30.0

# Seconds the whole PRE-WORKDIR phase may last, KEEPALIVE lines included. Each
# line gets its own LINE_DEADLINE_SECS, so a peer that sends one keepalive just
# before every deadline would restart the per-line timer forever and never
# name a work directory - on a listener with a backlog of one, that starves
# every real client. This is the ceiling for the phase as a whole: three
# keepalive intervals (the client sends one every 2 s) plus connect slack,
# which is ample for a client that is about to send WORKDIR and no time at all
# for one that is not.
REQUEST_PHASE_SECS = 60.0

# Seconds the close may spend draining what the peer already queued. The peer
# is gone or giving up by then, so this only has to cover a socket's send
# buffer, not a conversation; a longer wait would let one peer hold the serve
# loop after its verdict.
CLOSE_DRAIN_SECS = 2.0

# Seconds a verdict WRITE may take. A peer that stops reading fills the send
# buffer, and `sendall` then blocks until the peer's own timeout - which the
# peer chooses. The daemon must not be bound by that: the verdict is a short
# line, so anything slower than this is a peer that is not reading, and the
# connection is closed with the verdict lost rather than holding the loop.
SEND_DEADLINE_SECS = 5.0

# ---------------------------------------------------------------------------
# Supervisability
# ---------------------------------------------------------------------------
#
# This process is a FOREGROUND service: it never daemonizes, never forks, and
# never detaches. The orchestrator (k8s, Docker, systemd) owns the process
# lifetime, the restart policy and the log capture; the daemon owns only the
# model and the work it does with it.
#
# What the daemon owes the orchestrator is a way to TELL when it is wedged,
# and that is the watchdog below. The serve loop stamps it at the top of every
# iteration, i.e. only while it is actually accepting work. An inference that
# never returns therefore stops the stamp; nothing else in the process needs
# to know, because the health thread reads the same timestamp.

# Seconds the serve loop may go without stamping before the health endpoint
# reports the daemon as hung. The loop stamps once per accepted connection,
# so this has to exceed the longest legitimate gap: one inference plus the
# client's connect slack. A spleen bundle is 10-90 s on a warm GPU; five
# minutes is the ceiling an operator would already call a hang.
WATCHDOG_STALE_SECS = 300.0

# Seconds the serve loop blocks in `accept()` before waking to re-stamp the
# watchdog. It must stay well below WATCHDOG_STALE_SECS: the stamp is taken
# before `accept()` blocks, and an idle daemon has nothing else to renew it,
# so without this timeout a healthy idle daemon would read as hung.
IDLE_POLL_SECS = 60.0

# Seconds between health-endpoint polls of the watchdog. The endpoint is a
# THIN thread: it reads two shared values and writes one line, so it stays
# answerable while the serve loop is blocked in a model call.
HEALTH_POLL_SECS = 1.0

# The `ready` flag and the watchdog timestamp, written by the serve loop and
# read by the health thread. One lock covers both so a reader never sees a
# ready daemon with a watchdog that was never stamped.
_STATE = {
    "ready": False,
    "watchdog": 0.0,
}
_STATE_LOCK = threading.Lock()


def stamp_watchdog():
    """Record that the serve loop is alive and accepting work.

    Called at the TOP of each loop iteration, before `accept()` blocks. An
    inference that hangs means the loop never comes back here, so the stamp
    goes stale and the health endpoint reports 500 - which is the signal the
    orchestrator restarts on.
    """
    with _STATE_LOCK:
        _STATE["watchdog"] = time.monotonic()


def set_ready(ready):
    """Mark the model loaded (or not). Until this is true the endpoint is 503."""
    with _STATE_LOCK:
        _STATE["ready"] = ready
        if ready:
            _STATE["watchdog"] = time.monotonic()


def health_verdict():
    """Return `(status_code, reason)` for the health endpoint.

    503 while the model is still loading, so a readiness probe holds traffic
    back rather than restarting a daemon that is doing exactly what it should.
    500 when the watchdog is stale: the process is alive enough to answer, but
    it is not accepting work, which is a HANG and the only condition worth a
    restart. 200 otherwise.
    """
    with _STATE_LOCK:
        ready = _STATE["ready"]
        stamped = _STATE["watchdog"]
    if not ready:
        return 503, "loading: the segmenter is not ready yet"
    age = time.monotonic() - stamped
    if age > WATCHDOG_STALE_SECS:
        return 500, f"hung: the serve loop has not accepted work for {age:.1f}s"
    return 200, f"ok: ready, last accepted work {age:.3f}s ago"


def serve_health(port, listener=None):
    """Answer health probes on loopback until the process ends.

    A separate THREAD, not a branch in the serve loop: the whole point is to
    answer while the loop is blocked inside a model call, and a loop that is
    blocked cannot answer anything. It binds its own loopback socket and does
    no work beyond reading the two shared values.

    `listener` may be an ALREADY-BOUND, listening socket: a caller that has
    already reserved a port hands it over instead of releasing the number and
    re-binding it here, which is a race another process could win. The daemon
    binds the health socket synchronously before it serves tasks and passes
    the bound listener here; only a caller that did not reserve a port binds
    its own.

    The protocol is a single HTTP/1.1 exchange: read the request line, answer
    with the status, and close. A probe does not reuse connections, and not
    keeping one alive is what makes this fit in a few dozen lines.
    """
    if listener is None:
        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            listener.bind((TCP_HOST, port))
        except OSError as error:
            print(f"monai_worker: health endpoint cannot bind {TCP_HOST}:{port}: {error}", file=sys.stderr)
            listener.close()
            return
        listener.listen(8)
    print(f"monai_worker: health endpoint on {TCP_HOST}:{port}", file=sys.stderr)
    while True:
        try:
            sock, _ = listener.accept()
        except OSError:
            return
        try:
            sock.settimeout(HEALTH_POLL_SECS)
            # The request is read only to unblock the peer's write; its
            # contents (method, path, headers) do not change the answer,
            # because there is one endpoint.
            try:
                sock.recv(4096)
            except OSError:
                pass
            status, reason = health_verdict()
            body = (reason + "\n").encode("utf-8")
            head = (
                "HTTP/1.1 {status} {phrase}\r\n"
                "Content-Type: text/plain; charset=utf-8\r\n"
                "Content-Length: {length}\r\n"
                "Connection: close\r\n"
                "\r\n"
            ).format(
                status=status,
                phrase={200: "OK", 500: "Internal Server Error", 503: "Service Unavailable"}.get(
                    status, "OK"
                ),
                length=len(body),
            )
            sock.sendall(head.encode("ascii") + body)
        except OSError:
            pass
        finally:
            try:
                sock.close()
            except OSError:
                pass

# Bound on the connection's unread buffer. It holds whole protocol lines, so a
# peer that never terminates a line is refused once this much has queued rather
# than growing the buffer for the life of the connection. Several KEEPALIVE
# lines may sit in it at once, which is why it is a multiple of the line bound.
MAX_BUFFERED_BYTES = MAX_REQUEST_BYTES * 4

# The bundled stand-in's module name, and the default when SEGMENTER_MODULE
# names nothing. Both mean "synthetic": the stub has never seen a patient, so
# using it is a deliberate opt-in (`MONAI_DEMO_SYNTHETIC=1`) rather than a
# silent fallback.
STUB_MODULE = "monai_bundle_stub"
DEFAULT_MODULE = STUB_MODULE

# The segment category every anatomical segment this daemon writes:
# "Anatomical Structure" (CID 7150 "Segmentation Property Category", UID
# 1.2.840.10008.6.1.496), SNOMED CT 91723000 (T-D0005). Source:
# standard/ps3.3/segmentation-segment-property-category.json.
ANATOMICAL_STRUCTURE = {
    "code": "91723000",
    "scheme": "SCT",
    "meaning": "Anatomical Structure",
}

# The segment list the SYNTHETIC stub declares - used only when the loaded
# segmenter is the bundled stub, never for a real bundle, whose segments come
# from the resolver below. The type is Spleen (CID 4030 "CT, MR and PET
# Anatomy Imaged", UID 1.2.840.10008.6.1.307, reachable from CID 7192
# "Anatomical Structure Segmentation Property Type", UID 1.2.840.10008.6.1.1191).
# New SEG output carries the SNOMED CT codes (SCT 91723000 / SCT 78961009);
# the SRT forms T-D0005/T-C3000 are the legacy aliases of those same concepts,
# kept for READING only. The codes and their sources are recorded in
# standard/ps3.3/segmentation-segment-property-category.json and
# standard/snomed/sct/verified-anatomy-and-procedure-codes.json.
SYNTHETIC_SEGMENTS = [
    {
        "label": "SPLEEN",
        "category": ANATOMICAL_STRUCTURE,
        "type": {"code": "78961009", "scheme": "SCT", "meaning": "Spleen"},
        # Recommended Display CIELab Value, in the encoding PS3.3 C.10.7.1.1
        # defines: L* scaled by 655.35, a*/b* shifted by 0x8080 and scaled by
        # 257. These are the components of a plain red (L* 53.24, a* 80.09,
        # b* 67.20); a reader decodes the CIELab encoding, so a bare RGB triple
        # here would display as almost black.
        "color": [round(53.24 * 655.35), round(80.09 * 257 + 0x8080), round(67.20 * 257 + 0x8080)],
        "algorithm": "AUTOMATIC",
    }
]


class TaskError(Exception):
    """A failed task: the message is what the client relays to stderr."""


# ---------------------------------------------------------------------------
# Segment resolution: the loaded model's contract, never a constant
# ---------------------------------------------------------------------------

# Background is a channel, not an organ: writing it as a segment would put a
# "background" structure in the SEG object. Excluded BY NAME - a bundle that
# declares a single organ channel with no background (pathology_nuclick's
# {"0": "Nuclei"}) keeps its only organ, and subtracting index 0 would delete
# it. Names are matched case-insensitively; the pair is the set the resolver
# below uses.
BACKGROUND = {"background", "bg"}

# The model card registry: the one place the facts metadata.json cannot
# express live. `format`/`channel_def` are NOT validated by MONAI
# (`monai/bundle/properties.py` has no `format` field), and metadata.json has
# no `interactive` or `input_geometry` field - nuclick's 5 input channels are
# a one-bundle heuristic, not a contract. So this card, keyed by bundle name,
# is the only source for:
#   interactive    true for models that need click maps (Stage 2 feeds none)
#   input_geometry volume_3d | single_slice | rgb_patch - whether the input
#                  is a DICOMweb volume at all
#   labels         name -> SNOMED CT {code, scheme, meaning}; a channel name
#                  not in this map is refused, never half-mapped
# A bundle with no entry is refused "not configured" (resolver branch 7). The
# card is filled only for the bundle this release runs (the spleen model) and
# for the bundles the resolver must refuse by card fact. The label values are
# the 4-organ SNOMED map, sourced from
# standard/ps3.3/segmentation-segment-property-type.json (spleen, liver,
# kidney_left/right) and
# standard/snomed/sct/verified-anatomy-and-procedure-codes.json.
MODEL_CARD = {
    "spleen_ct_segmentation": {
        "interactive": False,
        "input_geometry": "volume_3d",
        "labels": {
            "spleen": {"code": "78961009", "scheme": "SCT", "meaning": "Spleen"},
            "liver": {"code": "10200004", "scheme": "SCT", "meaning": "Liver"},
            "kidney_left": {
                "code": "18639004",
                "scheme": "SCT",
                "meaning": "Left kidney structure",
            },
            "kidney_right": {
                "code": "9846003",
                "scheme": "SCT",
                "meaning": "Right kidney structure",
            },
        },
    },
    # Interactive models: the daemon feeds no click maps, so running one would
    # silently produce a mask the user's guidance never shaped. Refused at
    # branch 8 rather than run blind.
    "pathology_nuclick_annotation": {
        "interactive": True,
        "input_geometry": "volume_3d",
        "labels": {},
    },
    "spleen_deepedit_annotation": {
        "interactive": True,
        "input_geometry": "volume_3d",
        "labels": {},
    },
    # vista2d is interactive AND an RGB patch, not a DICOMweb volume. The
    # interactive branch fires first in the resolver's order, but the
    # geometry fact is recorded here so the two refusals are distinct.
    "vista2d": {
        "interactive": True,
        "input_geometry": "rgb_patch",
        "labels": {},
    },
}


def segments_from_channel_def(metadata, card, bundle_name):
    """Resolve a bundle's metadata.json into the SEG segments to declare.

    ONE ordered pipeline of eleven branches. Branches 1-6 read only the
    structured block (`network_data_format`); `label_classes`/`pred_classes`
    prose is NEVER read - it is free text and three of the twelve zoo bundles
    contradict their own structured block. Branches 7-10 read the card, the
    only place `interactive`/`input_geometry`/label codes live. Branch 11
    accepts and builds one segment per non-background channel.

    Returns a list of segment dicts, schema-exact for the `seg.segments`
    array, or raises `TaskError` naming the exact reason - a deviation from
    "a segmentation bundle with a known channel map" is a refusal, never a
    fabricated segment and never a guessed format.
    """
    ndf = metadata.get("network_data_format")
    if not isinstance(ndf, dict):
        raise TaskError(
            "bundle declares no contract: metadata has no network_data_format"
        )
    outputs = ndf.get("outputs")
    if not isinstance(outputs, dict):
        raise TaskError(
            "bundle declares no contract: network_data_format.outputs is not an object"
        )
    out = outputs.get("pred")
    if not isinstance(out, dict):
        raise TaskError(
            "bundle declares no contract: network_data_format.outputs.pred is not an object"
        )
    fmt = out.get("format")
    if fmt is None:
        raise TaskError(
            "outputs.pred.format absent: the bundle does not state what its "
            "output is, so the daemon cannot decide whether it is encodable"
        )
    if fmt != "segmentation":
        raise TaskError(f"format={fmt} not encodable")
    cd = out.get("channel_def")
    if not isinstance(cd, dict) or not cd:
        raise TaskError("segmentation with no channel_def: there is nothing to label")
    # channel_def keys are JSON object names (always strings); they must parse
    # as channel indices, or the field does not name a channel.
    if not all(key.isascii() and key.isdigit() for key in cd):
        raise TaskError(
            "bundle contradicts itself: channel_def keys are not channel indices"
        )
    # Both fields are structured; a disagreement is a contradiction, not a
    # choice. Never take one over the other.
    num_channels = out.get("num_channels")
    if type(num_channels) is not int or num_channels != len(cd):
        raise TaskError(
            f"bundle contradicts itself: num_channels={num_channels!r} but "
            f"channel_def has {len(cd)} entries"
        )
    # The ONLY shape check that survives: every axis must be an integer. The
    # old rank gate (len == 3) cut the working 2D ventricular bundle, and the
    # old channel-count gate (num_channels in {1,3}) let spleen_deepedit pass
    # as "3 channels" when the 3 are image + two click hints. A non-integer
    # axis (lung_nodule's "16*n") is a field that does not name a number.
    spatial_shape = out.get("spatial_shape")
    if (
        not isinstance(spatial_shape, list)
        or not spatial_shape
        or not all(type(axis) is int for axis in spatial_shape)
    ):
        raise TaskError(
            f"field does not set a number: spatial_shape={spatial_shape!r}"
        )
    entry = card.get(bundle_name)
    if entry is None:
        raise TaskError(
            f"bundle {bundle_name!r} is not configured: it has no model card entry"
        )
    if entry.get("interactive"):
        raise TaskError(
            f"bundle {bundle_name!r} requires user hints, which this daemon does not feed"
        )
    geometry = entry.get("input_geometry")
    if geometry != "volume_3d":
        raise TaskError(
            f"bundle {bundle_name!r}: input is not a DICOMweb volume "
            f"(input_geometry={geometry!r})"
        )
    # The channel_def values sorted by their integer keys, background removed
    # BY NAME (see BACKGROUND), never by index 0.
    labels = [value for key, value in sorted(cd.items(), key=lambda kv: int(kv[0]))]
    organs = [name for name in labels if name.strip().lower() not in BACKGROUND]
    labels_map = entry.get("labels") or {}
    for name in organs:
        if name not in labels_map:
            raise TaskError(
                f"bundle {bundle_name!r} declares label {name!r} with no SNOMED "
                "code in its model card"
            )
    segments = []
    for name in organs:
        code = labels_map[name]
        segments.append(
            {
                "label": name,
                "category": ANATOMICAL_STRUCTURE,
                "type": {
                    "code": code["code"],
                    "scheme": code["scheme"],
                    "meaning": code["meaning"],
                },
                "algorithm": "AUTOMATIC",
            }
        )
    return segments


# The resolved segment list, cached on first use. `_run` calls
# `resolve_segments` at startup so a bundle the resolver refuses fails the
# daemon rather than the first study; the direct-call gates get the same list
# lazily.
_SEGMENTS = None


def resolve_segments():
    """The segment list this daemon declares, computed once and reused.

    A SYNTHETIC segmenter never ran a bundle, so its segments stay the fixed
    spleen list. A real adapter's segments come from the loaded bundle's own
    `MONAI_BUNDLE_ROOT/MONAI_BUNDLE_NAME/metadata.json`, run through the
    resolver - the one place a segment list is allowed to come from.
    """
    global _SEGMENTS
    if _SEGMENTS is not None:
        return _SEGMENTS
    module_name = os.environ.get("SEGMENTER_MODULE", DEFAULT_MODULE)
    module = importlib.import_module(module_name)
    if getattr(module.Segmenter, "SYNTHETIC", False):
        _SEGMENTS = SYNTHETIC_SEGMENTS
        return _SEGMENTS
    bundle_root = pathlib.Path(
        os.environ.get("MONAI_BUNDLE_ROOT", "~/.monai/bundles")
    ).expanduser()
    bundle_name = os.environ.get("MONAI_BUNDLE_NAME", "spleen_ct_segmentation")
    metadata_path = bundle_root / bundle_name / "metadata.json"
    try:
        document = json.loads(metadata_path.read_text(encoding="utf-8-sig"))
    except OSError as error:
        raise TaskError(f"{metadata_path} cannot be read: {error}") from None
    except ValueError as error:
        raise TaskError(f"{metadata_path} is not JSON: {error}") from None
    if not isinstance(document, dict):
        raise TaskError(
            f"{metadata_path} is a {type(document).__name__}, not a JSON object"
        )
    _SEGMENTS = segments_from_channel_def(document, MODEL_CARD, bundle_name)
    return _SEGMENTS


# One run's handoff: read the volume Rust assembled and put the mask back.
#
# The producer used to carry the whole of the DICOM geometry - the direction
# cosines, the slice normal, the uniform-step test, the Modality LUT and the
# LPS-to-RAS flip were all implemented here, in Python, beside an identical
# implementation in Rust. Two implementations of one rule is the defect this
# seam removes, so the file now reads exactly two things and the standard
# lives in one place.
#
# What arrives: `volume.raw` is f32 little-endian samples on the SOURCE grid,
# z-major, and `volume.json` carries the shape, the affine and - the part the
# producer needs to do its own job - the source frame index at each z rank.
# What leaves: one UNPACKED byte per pixel, 0 or 1. The packing into PS3.5 8.1
# bit planes is clinfer's, not this file's.

# The handoff pair, beside the manifest Rust wrote.
VOLUME_RAW = "volume.raw"
VOLUME_JSON = "volume.json"

# The only grid this producer handles. clinfer assembles the volume on the
# SOURCE grid because every spatial preprocessing transform a bundle applies is
# invertible and the bundle's own inverse pass returns the mask here. A
# producer handed a resampled grid would have to undo that resampling itself,
# which is the work the handoff exists to remove - so an unknown grid is
# refused rather than guessed at.
GRID_SOURCE = "source"


def read_handoff(workdir, numpy):
    """Read `volume.json` and `volume.raw` into `(volume, affine, frames)`.

    `frames[k]` is the SOURCE frame index the z rank `k` belongs to. The mask
    is indexed by z RANK and the manifest by SOURCE frame, and this is the one
    mapping between them - the producer no longer sorts anything, so it can no
    longer disagree with Rust about the order.
    """
    path = workdir / VOLUME_JSON
    try:
        # utf-8 / newline: clinfer writes `\\n` on every platform, and the
        # file is a document rather than a byte range.
        document = json.loads(path.read_text(encoding="utf-8"))
    except OSError as error:
        raise TaskError(f"{path} cannot be read: {error}") from None
    except ValueError as error:
        raise TaskError(f"{path} is not JSON: {error}") from None
    if not isinstance(document, dict):
        raise TaskError(f"{path} is not a JSON object")

    grid = document.get("grid")
    if grid != GRID_SOURCE:
        raise TaskError(
            f"{path} declares grid {grid!r}; this producer segments the SOURCE "
            "grid only, and a volume on any other grid is one it would have to "
            "resample before returning a mask that fits"
        )

    shape = document.get("shape")
    if (
        not isinstance(shape, list)
        or len(shape) != 3
        or not all(type(axis) is int and axis > 0 for axis in shape)
    ):
        raise TaskError(f"{path} carries no usable shape, found {shape!r}")
    z, rows, columns = shape

    frames = document.get("frames")
    if not isinstance(frames, list) or len(frames) != z:
        raise TaskError(
            f"{path} declares {z} z ranks but {len(frames) if isinstance(frames, list) else 'no'} "
            "source frames; one frame per rank is what attaches a mask to its image"
        )
    if not all(type(index) is int and index > 0 for index in frames):
        raise TaskError(f"{path} carries a frame index that is not a frame number")

    values = document.get("affine_ras")
    if not isinstance(values, list) or len(values) != 16:
        raise TaskError(
            f"{path} carries {len(values) if isinstance(values, list) else 'no'} affine "
            "components; a 4x4 has sixteen"
        )
    affine = numpy.asarray([float(value) for value in values], dtype=numpy.float64).reshape(4, 4)

    raw_path = workdir / VOLUME_RAW
    try:
        raw = raw_path.read_bytes()
    except OSError as error:
        raise TaskError(f"{raw_path} cannot be read: {error}") from None
    expected = z * rows * columns * 4
    if len(raw) != expected:
        raise TaskError(
            f"{raw_path} is {len(raw)} bytes, {shape} of float32 is {expected}; the "
            "volume was written for a different run"
        )
    # little-endian is the format's own statement, not the host's: a producer
    # on a big-endian machine must read the file the same way it was written.
    volume = numpy.frombuffer(raw, dtype="<f4").reshape(z, rows, columns)
    return volume, affine, frames


def write_masks(workdir, mask, frames, suffix):
    """Write one UNPACKED plane file per z rank, named for its SOURCE frame.

    One byte per pixel, value 0 or 1 - NOT bit-packed. clinfer owns the
    packing (PS3.5 8.1), so the bit order, the run across row ends and the
    end-of-field padding are decided once, by the side that also writes the
    DICOM object.

    The file name is the SOURCE frame index from `volume.json["frames"]`, not
    the z rank: a mask for rank k describes the image `frames[k]`, and naming
    it k attached every mask to the wrong image whenever the manifest order was
    not already z order.

    `suffix` is the run's own tag: the name must not collide with a previous
    run's files, because a retry that fails halfway would otherwise leave the
    OLD result.json pointing at a mix of old and new planes.
    """
    for rank, index in enumerate(frames):
        (workdir / f"mask-{index - 1:04d}.{suffix}.raw").write_bytes(mask[rank].tobytes())


def _run_suffix():
    """A per-run tag no earlier run - of this process or any previous one -
    reused.

    The tag has to differ from the PREVIOUS run into the same workdir (a
    retry), so that its masks do not overwrite the planes the old
    result.json still references. pid + counter is NOT enough: a restarted
    container can reuse the same pid (Docker permits pid reuse, including
    pid 1) and the counter restarts at zero with it, so a retry into the same
    workdir would reuse the previous run's mask filenames and the failure
    path would unlink masks the old result.json still references. A random
    uuid4 differs across pid reuse without any shared state.
    """
    return uuid.uuid4().hex


# ---------------------------------------------------------------------------
# Task execution
# ---------------------------------------------------------------------------


def read_manifest(workdir):
    """Validate the client's work directory and return its manifest."""
    if not workdir.is_absolute():
        raise TaskError(f"{str(workdir)!r} is not an absolute path")
    if not workdir.is_dir():
        raise TaskError(f"{workdir} is not a directory")
    # When a work root is configured, the workdir must be inside it: on the
    # Windows transport every local process can connect, and this is the one
    # bound that stops a caller from naming any directory the worker can
    # read. `resolve()` follows symlinks, so a link inside the root that
    # points outside it is refused too.
    if WORK_ROOT:
        root = pathlib.Path(WORK_ROOT)
        try:
            workdir.resolve().relative_to(root.resolve())
        except ValueError:
            raise TaskError(
                f"{str(workdir)!r} is outside the allowed work root "
                f"{root}; the daemon only accepts work directories under it"
            ) from None
    path = workdir / "manifest.json"
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        raise TaskError(f"{path} cannot be read: {error}") from None
    try:
        manifest = json.loads(text)
    except ValueError as error:
        raise TaskError(f"{path} is not JSON: {error}") from None
    # A JSON list (or scalar) parses fine, but `.get` on it raises
    # AttributeError instead of a refusal. The root must be an object before
    # any key is read.
    if not isinstance(manifest, dict):
        raise TaskError(f"{path} is a {type(manifest).__name__}, not a JSON object")
    frames = manifest.get("frames")
    if not isinstance(frames, list) or not frames:
        raise TaskError(f"{path} carries no frames")
    return manifest


def write_result(workdir, result):
    """Write `result.json` atomically: a temporary name, then a rename.

    The rename is what makes `OK` trustworthy - a reader that opens the file
    sees the whole document or no file at all, never a prefix (abi/README.md 6).
    """
    document = json.dumps(result, indent=2) + "\n"
    handle, temporary = tempfile.mkstemp(dir=workdir, prefix="result.json.", suffix=".tmp")
    try:
        with os.fdopen(handle, "w", encoding="utf-8", newline="\n") as out:
            out.write(document)
            out.flush()
            os.fsync(out.fileno())
        os.replace(temporary, workdir / "result.json")
    except BaseException:
        try:
            os.unlink(temporary)
        except OSError:
            pass
        raise


def result_document(frame_indices, suffix):
    """The `seg` block, schema-exact (clinfer/src/abi/schema.rs).

    `protocol.version` is 2: the MANIFEST's version 2 is a different axis (the
    `parameters` shape), and the two are kept apart so a reader is never told
    "version 2" about something it did not change. Here version 2 is the MASK
    ENCODING - one unpacked byte per pixel rather than a bit-packed plane - and
    clinfer refuses a version-1 producer instead of reading its masks at a
    quarter of their real size.

    There is no SOP UID and no `modality`/`series_description` key: clinfer
    maps `seg.files[].frame` onto the manifest's own frames and writes the
    object, so the producer supplies masks and labels only. `suffix` is the
    run's mask-file tag, so the declared `file` names are exactly the planes
    `write_masks` wrote.
    """
    return {
        "protocol": {"name": "clinfer-abi", "version": 2},
        "producer": producer_identity(),
        "seg": {
            "segments": resolve_segments(),
            "files": [
                {"file": f"mask-{index - 1:04d}.{suffix}.raw", "frame": index}
                for index in frame_indices
            ],
            # The resolver's segments are argmax classes, so no pixel belongs
            # to two - a fact this producer knows rather than a guess
            # (PS3.3 C.8.20.3).
            "overlap": "NO",
        },
    }


def segmenter():
    """The model, loaded once and reused for every task.

    The import and the weight load are the cost this daemon exists to pay
    once, so the object is created on first use and kept.

    `SEGMENTER_MODULE` names the module that provides it and defaults to the
    stub beside this file, which returns a region of the volume's own shape
    and needs neither torch nor weights. A site points it at its own module
    (`python monai_worker.py` with `SEGMENTER_MODULE=my_bundle_adapter`), or
    edits this function and drops the stub: the daemon's own half - reading
    the handoff, writing the 0/1 planes, the result document - is identical
    either way, and that is what the fixture and the roundtrip gate cover.

    The stub is a SYNTHETIC demo model, not a production segmenter: it paints
    a marker from the slice's mean value and has never seen a patient. Using
    it has to be a deliberate choice, so `MONAI_DEMO_SYNTHETIC=1` is required
    when the module resolves to the stub. Without that the daemon refuses to
    start rather than quietly labelling synthetic masks as inference.
    """
    global _SEGMENTER
    if _SEGMENTER is None:
        module_name = os.environ.get("SEGMENTER_MODULE", "monai_bundle_stub")
        module = importlib.import_module(module_name)
        if getattr(module.Segmenter, "SYNTHETIC", False) and not demo_opt_in():
            raise TaskError(
                f"the configured segmenter is the bundled stub ({module_name}), which "
                "produces SYNTHETIC masks and is not a production model. Set "
                "MONAI_DEMO_SYNTHETIC=1 to acknowledge that, or point "
                "SEGMENTER_MODULE at a real bundle adapter"
            )

        _SEGMENTER = module.Segmenter.shared()
    return _SEGMENTER


def demo_opt_in():
    """Whether the operator acknowledged that the stub is synthetic.

    The only acknowledged value is "1". Anything else - "0", "false", "" or
    a stray non-empty string - is NOT acknowledgement, because a value nobody
    documented must not silently enable a synthetic model. The old rule
    treated every non-empty string except "0" as true, so MONAI_DEMO_SYNTHETIC
    =false still ran the stub.
    """
    return os.environ.get("MONAI_DEMO_SYNTHETIC", "").strip() == "1"


def producer_identity():
    """The `producer` block for `result.json`.

    A real adapter names its own model and version; the stub says so plainly,
    so a downstream reader can tell a synthetic mask from an inference without
    guessing from the producer script's name.
    """
    module_name = os.environ.get("SEGMENTER_MODULE", DEFAULT_MODULE)
    module = importlib.import_module(module_name)
    if getattr(module.Segmenter, "SYNTHETIC", False):
        return {
            "script": "monai_worker.py",
            "script_version": "1.0.0",
            "model": "monai_bundle_stub",
            "model_version": "0.0.0-synthetic",
        }
    return {
        "script": "monai_worker.py",
        "script_version": "1.0.0",
        "model": module_name,
        "model_version": os.environ.get("MONAI_MODEL_VERSION", "unversioned"),
    }


_SEGMENTER = None


def reject_mask(mask, source_shape, frame_count):
    """Refuse a mask that is not a uint8/bool 0/1 plane on the source grid.

    Three properties are checked, because a segmentation is a foreground/
    background decision encoded as one unpacked byte per pixel (ABI v2) and
    `write_masks` writes `tobytes()` verbatim. Shape: a bundle resamples the
    volume to a spacing of its own, so its output is on ITS grid; a mask that
    is still on that grid names a frame it no longer covers. Dtype: a float
    or multi-byte mask would write 4+ bytes per pixel where the reader
    expects one. Values: anything but 0/1 is a confidence or a class index,
    neither of which the unpacked plane can carry. The bundle's own name is
    in the refusal, because the daemon did not produce the mask.
    """
    import numpy  # noqa: PLC0415 - site artifact; the daemon's dependency, not the client's

    shape = tuple(mask.shape)
    expected = (frame_count,) + tuple(source_shape[1:])
    if shape != expected:
        # Formatted with a join rather than by indexing: a 1-D or 2-D mask is
        # exactly the case this guard exists to refuse, and indexing
        # `shape[1]`/`shape[2]` on it would raise IndexError INSTEAD of the
        # refusal, turning a wrong-shaped mask into an unexplained crash.
        returned = "x".join(map(str, shape))
        wanted = "x".join(map(str, expected))
        raise TaskError(
            f"the bundle returned a mask of {returned}, but the "
            f"volume is {wanted}; a mask that is not "
            "the source's own shape covers a different grid, and resampling it back "
            "would move every voxel off its own slice"
        )

    bundle = os.environ.get("SEGMENTER_MODULE", DEFAULT_MODULE)
    if mask.dtype != numpy.uint8 and mask.dtype != numpy.bool_:
        raise TaskError(
            f"the bundle {bundle!r} returned a mask of dtype {mask.dtype}; "
            "the ABI v2 mask is one unpacked byte per pixel, so it must be "
            "uint8 or bool - any other dtype would write a different number "
            "of bytes per pixel and be read as the wrong grid"
        )
    # Values are checked after dtype: a bool array cannot hold anything but
    # 0/1, and uint8 is the only other dtype that reached this line.
    invalid = (mask != 0) & (mask != 1)
    if invalid.any():
        # One flat index, not the coordinates of EVERY invalid voxel:
        # argwhere materialises the full coordinate array first, which on a
        # 512x512x400 mask filled with 2s is ~2.3 GiB for a refusal that
        # names one pixel. `argmax` on a bool mask returns the FIRST True
        # without allocating the index list, which is what flatnonzero builds
        # (~104 million indices, ~800 MiB) before [0] keeps one. The index is
        # unfolded into coordinates.
        flat = int(numpy.argmax(invalid))
        offset = tuple(int(v) for v in numpy.unravel_index(flat, mask.shape))
        raise TaskError(
            f"the bundle {bundle!r} returned a mask with value {int(mask[offset])} "
            f"at pixel {offset}; a segmentation is a foreground/background "
            "decision, and only 0 and 1 can be written as the unpacked plane"
        )


def run_task(workdir, checkpoint):
    """Segment one study. `checkpoint()` raises when the client is gone."""
    import numpy  # noqa: PLC0415 - site artifact; the daemon's dependency, not the client's

    manifest = read_manifest(workdir)
    # The volume arrives assembled: rescaled, ordered and placed. This
    # producer no longer reads the source frames at all, so it cannot
    # disagree with Rust about the slice order, the spacing or the rescale -
    # there is one implementation of each and it is not this file.
    volume, affine, source_frames = read_handoff(workdir, numpy)
    # The handoff's source frames and the manifest's must be the SAME SET. A
    # handoff that maps two z ranks onto one source frame would make
    # `write_masks` overwrite that frame's mask and leave another frame with
    # none, while `read_handoff` only checks each index is positive. A
    # permutation is legal - only the SET is compared, and it is compared
    # before the model runs so a bad mapping cannot waste an inference.
    manifest_indices = sorted(frame["index"] for frame in manifest["frames"])
    if sorted(set(source_frames)) != manifest_indices:
        raise TaskError(
            f"the handoff names source frames {sorted(set(source_frames))}, but the "
            f"manifest declares {manifest_indices}; one mask must exist per source frame"
        )
    checkpoint()

    mask = segmenter().segment(volume, affine)
    # The model ran, so the wall clock has moved: check that the client is
    # still there BEFORE consuming the masks, so a task whose peer died during
    # the inference does not overwrite a previous result.
    checkpoint()

    # The source frame count is the manifest's; the volume's rank count is the
    # handoff's. They agree by construction, and a mismatch is the bundle's
    # shape problem or a stale directory's, not something to paper over.
    frames = manifest["frames"]
    reject_mask(mask, volume.shape, len(frames))
    # Masks are written under the run's own suffix and `result.json` is
    # published atomically AFTER them. A retry that fails partway through the
    # write leaves the previous run's planes untouched - the old result.json
    # still points at the old, intact files - and the uncommitted planes of
    # THIS run are removed on the failure path.
    suffix = _run_suffix()
    mask_names = [
        f"mask-{index - 1:04d}.{suffix}.raw" for index in sorted(source_frames)
    ]
    # Masks are written under the run's own suffix and are committed only by
    # the `result.json` that follows. The failure paths below delete the
    # planes THIS run wrote and re-raise, so a retry finds either the
    # previous run's intact pair or none at all.
    try:
        write_masks(workdir, mask, source_frames, suffix)
    except BaseException:
        # No document references these planes, so they are garbage: remove
        # them and re-raise without touching the previous run's result.json.
        for name in mask_names:
            try:
                (workdir / name).unlink()
            except OSError:
                pass
        raise
    # The client may have died while the masks were being written. Check it
    # BEFORE publishing: a result.json written here would overwrite the
    # previous run's document before the next socket operation notices the
    # loss, which is exactly the silent overwrite the earlier checkpoint
    # catches only for inference.
    try:
        checkpoint()
    except BaseException:
        for name in mask_names:
            try:
                (workdir / name).unlink()
            except OSError:
                pass
        raise
    # `result.json` is written LAST, and NOTHING after this line may unlink
    # the masks: once the document is published (or publication is attempted)
    # it may reference these planes, so they are kept even if the write
    # fails - the run's unique suffix means a retry's planes cannot collide
    # with them. A failed write before the rename leaves the old result.json
    # and the old masks intact.
    #
    # The declared frames are the SOURCE indices from the handoff, which is
    # exactly which files `write_masks` wrote: the schema wants one entry per
    # source frame, and the rank order is not the manifest order.
    write_result(workdir, result_document(sorted(source_frames), suffix))


# ---------------------------------------------------------------------------
# Socket layer
# ---------------------------------------------------------------------------


def request_timeout_error(phase_bounded):
    """The message for a request phase that ran out, naming which limit did.

    Two limits can end it - the per-line deadline and the phase deadline - and
    an operator reading "no complete request within 30s" about a connection
    that was cut off at 60 s would chase the wrong number.
    """
    limit = REQUEST_PHASE_SECS if phase_bounded else LINE_DEADLINE_SECS
    return (
        f"the client sent no complete request within {limit:.0f}s; closing a "
        "connection that would otherwise stall the serve loop"
    )


class Client(object):
    """One connected client, its receive buffer, and its last sign of life."""

    def __init__(self, sock):
        self.sock = sock
        self.last_seen = time.monotonic()
        # Bytes received but not yet consumed as protocol lines. A client may
        # send WORKDIR and its first KEEPALIVE in ONE write, and dropping the
        # remainder refused a task the protocol allows - the buffered bytes are
        # the next line, not an error.
        self.pending = b""

    def send(self, line):
        """Write one protocol line under a send deadline.

        `sendall` on a peer that has stopped reading blocks until the peer's
        own receive window drains - a duration the PEER chooses, not this
        process. The verdict is a short line, so a write that cannot finish in
        `SEND_DEADLINE_SECS` is a peer that is not reading, and the connection
        is abandoned instead of holding the single serve loop.
        """
        try:
            self.sock.settimeout(SEND_DEADLINE_SECS)
            self.sock.sendall(line.encode("utf-8") + b"\n")
        finally:
            self.sock.settimeout(None)

    def read_line(self, phase_deadline=None):
        """Return the next protocol line, reading only when the buffer is dry.

        Every `recv` that is needed to complete a line runs under
        `LINE_DEADLINE_SECS`. Without it a peer that connects and then says
        nothing holds the serve loop in a blocking `recv` for as long as its
        socket lives - the listener has a backlog of 1, so one silent
        connection is one client that never gets served. The limit is a
        REQUEST-line limit, not a silence limit: once the request is in, the
        task's own checkpoints and `HEARTBEAT_SECS` take over, and a client
        that has already committed to a task is not abandoned mid-inference
        for being slow to type its first line.

        `phase_deadline` is the absolute time the WHOLE request phase ends.
        It bounds the wait as well as the per-line timer, so a peer that
        sends a keepalive just before each deadline cannot extend the phase
        for as long as it likes.
        """
        deadline = time.monotonic() + LINE_DEADLINE_SECS
        if phase_deadline is not None:
            deadline = min(deadline, phase_deadline)
        # The phase is checked even when a WHOLE line is already buffered:
        # a peer that sends several KEEPALIVE lines in one write would
        # otherwise walk the buffer past the phase deadline without a single
        # `recv`, and the phase cap would never be consulted.
        if phase_deadline is not None and time.monotonic() > phase_deadline:
            raise TaskError(request_timeout_error(True))
        while b"\n" not in self.pending:
            remaining = deadline - time.monotonic()
            if remaining <= 0.0:
                # Report the bound that ACTUALLY ended the wait. A phase
                # deadline that arrived first is not the 30 s line limit, and
                # saying "no complete request within 30s" for a 60 s phase
                # sends the operator looking at the wrong number.
                phase_ended = (
                    phase_deadline is not None and phase_deadline <= deadline + 1e-9
                )
                raise TaskError(request_timeout_error(phase_ended))
            try:
                self.sock.settimeout(remaining)
                chunk = self.sock.recv(1024)
            except socket.timeout:
                phase_ended = (
                    phase_deadline is not None and phase_deadline <= deadline + 1e-9
                )
                raise TaskError(request_timeout_error(phase_ended)) from None
            except OSError as error:
                raise TaskError(f"the client is not reachable: {error}") from None
            finally:
                self.sock.settimeout(None)
            if not chunk:
                raise TaskError("the client closed the connection")
            self.pending += chunk
            # The bound is per LINE, not per aggregate buffer: a peer that
            # sends MAX_BUFFERED_BYTES of newline-free bytes would otherwise
            # pass on the aggregate check and then fail in `partition`.
            unterminated = len(self.pending) - self.pending.rfind(b"\n") - 1
            if unterminated > MAX_REQUEST_BYTES:
                raise TaskError("the client sent a line longer than the protocol allows")
            # The SILENCE timer tracks the last byte this process received,
            # not the last time it looked: a keepalive the peer queued early
            # in an inference is still a byte that arrived, and counting it
            # when `checkpoint` drains the buffer would make a peer that died
            # mid-inference look alive.
            self.last_seen = time.monotonic()
        line, _, self.pending = self.pending.partition(b"\n")
        # The in-loop check bounds only the bytes AFTER the last newline, so
        # a chunk that ends a line in the same recv would slip a too-long
        # line past it. Bound the extracted line itself, BEFORE decoding it,
        # and leave the remainder buffer intact: a coalesced WORKDIR followed
        # by its first KEEPALIVE stays in `self.pending` for the next read.
        if len(line) > MAX_REQUEST_BYTES:
            raise TaskError("the client sent a line longer than the protocol allows")
        return line.decode("utf-8", "replace")

    def checkpoint(self):
        """Raise `TaskError` when the client has gone silent or its send fails."""
        try:
            self.sock.setblocking(False)
            try:
                while True:
                    chunk = self.sock.recv(1024)
                    if not chunk:
                        raise TaskError("the client closed the connection")
                    # A byte ARRIVED, so it counts - that is exactly what
                    # `last_seen` means. Keepalives the peer queued during the
                    # inference are processed here, which is what keeps a
                    # healthy 90 s inference from being rejected against a
                    # timestamp taken before it started.
                    self.pending += chunk
                    self.last_seen = time.monotonic()
                    # The drain is bounded: a peer that keeps the socket
                    # readable (dripping bytes) must not hold this checkpoint
                    # in an endless receive, and the buffer must not grow
                    # without a bound. A whole line and the aggregate buffer
                    # both have the same ceilings `read_line` enforces.
                    if len(self.pending) > MAX_BUFFERED_BYTES:
                        raise TaskError(
                            "the client sent more buffered data than the protocol allows"
                        )
                    unterminated = len(self.pending) - self.pending.rfind(b"\n") - 1
                    if unterminated > MAX_REQUEST_BYTES:
                        raise TaskError(
                            "the client sent a line longer than the protocol allows"
                        )
            except BlockingIOError:
                pass
        finally:
            self.sock.setblocking(True)
        # Consume the KEEPALIVE lines that arrived; anything else is a
        # protocol error the serve loop will report when it next reads. The
        # receive bound above caps this loop at one buffer per checkpoint.
        while b"\n" in self.pending:
            line, _, self.pending = self.pending.partition(b"\n")
            if line.strip() and line.strip() != b"KEEPALIVE":
                raise TaskError(f"unexpected request {line.decode('utf-8', 'replace')!r} during a task")
        silent = time.monotonic() - self.last_seen
        if silent > HEARTBEAT_SECS:
            raise TaskError(f"the client has been silent for {silent:.1f}s; aborting the task")
        # A failed send is the second reliable signal, and the faster one: it
        # reports a peer that is gone even before any FIN reaches this host.
        try:
            self.sock.settimeout(1.0)
            self.sock.sendall(b"")
        except OSError as error:
            raise TaskError(f"the client is not reachable: {error}") from None
        finally:
            self.sock.settimeout(None)


def serve_connection(client):
    """Handle one client: the request line, then the task, then the verdict."""
    try:
        phase_deadline = time.monotonic() + REQUEST_PHASE_SECS
        request = client.read_line(phase_deadline)
        # A KEEPALIVE may legitimately arrive before the WORKDIR; it carries
        # nothing and only restarts the silence timer. The PHASE deadline does
        # not restart, so a peer that keeps itself alive without ever naming a
        # work directory is cut off instead of holding the only listener.
        while request == "KEEPALIVE":
            request = client.read_line(phase_deadline)
        prefix = "WORKDIR "
        if not request.startswith(prefix):
            raise TaskError(f"unexpected request {request!r}")
        workdir_text = os.fsdecode(request[len(prefix):].encode("utf-8"))
        run_task(pathlib.Path(workdir_text), client.checkpoint)
        client.send("OK")
    except TaskError as error:
        try:
            client.send(f"ERROR {error}")
        except OSError:
            pass
        print(f"monai_worker: {error}", file=sys.stderr)
    except Exception as error:  # noqa: BLE001 - the reply is the only report the operator gets
        try:
            client.send(f"ERROR {type(error).__name__}: {error}")
        except OSError:
            pass
        print(f"monai_worker: {type(error).__name__}: {error}", file=sys.stderr)
    finally:
        close_gracefully(client.sock)


def close_gracefully(sock):
    """Half-close, drain, then close - so the verdict is not lost to an RST.

    A `close()` with unread bytes still in the receive buffer makes Windows
    send a reset instead of a FIN, and a reset DISCARDS the data already sent:
    a peer that queued keepalives but has not read the reply loses the
    `OK`/`ERROR` and reports a connection it never got an answer on. This was
    reproduced on loopback before the change.

    `shutdown(SHUT_WR)` sends the FIN while the read side stays open, so the
    kernel can finish delivering the reply. The bounded drain then empties
    what the peer had already sent - the peer is gone, or about to be, so
    there is nothing else to wait for - and only then is the socket closed
    with nothing left unread. The shutdown is best-effort: a peer that already
    reset the connection has nothing to half-close, and that is not an error.
    """
    # The close is in `finally` around the shutdown as well: a socket whose
    # shutdown failed still has to be CLOSED, and returning early left the
    # file descriptor open for the life of the process - one leak per peer
    # that vanished mid-handshake.
    try:
        try:
            sock.shutdown(socket.SHUT_WR)
        except OSError:
            return
        try:
            # ONE deadline for the whole drain, not one per `recv`. A peer
            # that sends a byte every CLOSE_DRAIN_SECS/2 resets a per-call
            # timeout forever, and because the serve loop is single-threaded
            # that peer holds the daemon - no other client is accepted while
            # it drips. The remaining budget is computed on each pass so the
            # total stays CLOSE_DRAIN_SECS whatever the peer's cadence.
            deadline = time.monotonic() + CLOSE_DRAIN_SECS
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0.0:
                    break
                sock.settimeout(remaining)
                if not sock.recv(1024):
                    break
        except OSError:
            pass
    finally:
        try:
            sock.close()
        except OSError:
            pass


def load_config():
    """Return `(host, port)` for the listener, preferring `worker.conf`.

    An absent file means the documented default. A file that exists but
    cannot be parsed or completed is FATAL rather than silently replaced by
    the default: a daemon listening somewhere the client is not looking is a
    daemon that answers every study with a connect timeout.

    Validation is the CLIENT's (`worker_client.load_address`), rule for rule,
    and for the same reason: a document that is not an object, a non-string
    host or a port that is not an integer would otherwise raise
    `AttributeError`/`TypeError` out of startup and reach the operator as a
    traceback with no statement of what is wrong. `bool` is an `int` in Python
    and `true` is not a port, so it is refused too.
    """
    config = pathlib.Path(__file__).with_name("worker.conf")
    # `Path.exists()` follows symlinks, so a DANGLING worker.conf link reads
    # as absent and the daemon listened on the default port while the client,
    # reading the same path, also fell back - two processes agreeing only by
    # accident. `os.path.lexists` reports the directory entry itself, not its
    # target: absence is the one state that earns the default; anything else
    # is attempted so the read below reports it.
    if not os.path.lexists(config):
        return (TCP_HOST, TCP_PORT)
    try:
        settings = json.loads(config.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise SystemExit(f"monai_worker: {config}: {error}") from None
    if not isinstance(settings, dict):
        raise SystemExit(
            f"monai_worker: {config}: the document is a {type(settings).__name__}, not an object"
        )
    host = settings.get("host", TCP_HOST)
    if not isinstance(host, str):
        raise SystemExit(f"monai_worker: {config}: host is {host!r}, not a string")
    port = settings.get("port", TCP_PORT)
    if not isinstance(port, int) or isinstance(port, bool):
        raise SystemExit(f"monai_worker: {config}: port is {port!r}, not an integer")
    if not 0 <= port <= 65535:
        raise SystemExit(f"monai_worker: {config}: port {port} is not in 0..65535")
    return (host, port)


def write_published_port(bound):
    """Publish the bound port beside this file, atomically.

    Written through `open()` and `os.replace` rather than
    `Path.write_text(newline=...)`: `newline` is a 3.10 parameter, and this
    file runs on whatever interpreter a site has for its bundle. The rename
    keeps the same guarantee `result.json` has - a reader sees the number or
    no file, never a prefix.
    """
    published = pathlib.Path(__file__).with_name("monai_worker.port")
    temporary = published.with_name(published.name + ".tmp")
    with open(temporary, "w", encoding="utf-8", newline="\n") as out:
        out.write(f"{bound}\n")
    os.replace(temporary, published)


def listen():
    """Bind the daemon's socket and return the ready listener.

    Unix: a filesystem socket with 0600 permissions, so the daemon's own user
    is the only one who can talk to it. Windows: loopback TCP, because a
    filesystem socket has no equivalent permission model there.
    """
    if os.name == "nt":
        host, port = load_config()
        # Loopback ONLY. The Windows transport has no caller authentication -
        # every local process may connect - so binding anything wider would
        # publish an unauthenticated job runner to the network. `worker.conf`
        # could name 0.0.0.0, and a daemon that honoured it would be reachable
        # from every host that can route to this one.
        if host not in ("127.0.0.1", "localhost"):
            raise SystemExit(
                f"monai_worker: refusing to bind {host!r}; this daemon serves an "
                "unauthenticated job protocol and may only listen on 127.0.0.1"
            )
        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listener.bind((host, port))
        listener.listen(1)
        # Port 0 asks the OS for any free port, and the number it hands out
        # is not the config's: the config names the port, and the daemon
        # publishes the one it actually took so the client needs no second
        # file. Renamed into place for the same reason `result.json` is.
        bound = listener.getsockname()[1]
        write_published_port(bound)
        print(f"monai_worker: listening on {host}:{bound}", file=sys.stderr)
        return listener
    if SOCKET_PATH.exists():
        # The path already holds a socket. It is either a LIVE daemon's
        # (refuse), a BUSY daemon's whose backlog is full (refuse: a blocking
        # connect would hang forever), or a STALE one left by SIGKILL/OOM
        # (unlink and continue). A blocking `connect` cannot tell the last
        # two apart, so the probe is non-blocking and bounded: `connect_ex`
        # reports the immediate result, and `select` waits at most
        # PROBE_TIMEOUT_SECS for a writable socket.
        probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        probe.setblocking(False)
        result = probe.connect_ex(str(SOCKET_PATH))
        if result == 0:
            # A listener accepted at once: a live daemon owns the socket.
            probe.close()
            raise SystemExit(f"monai_worker: another daemon is listening on {SOCKET_PATH}")
        if result == errno.ECONNREFUSED:
            # Nobody accepted the connect. A socket that is BOUND but not yet
            # LISTENING (a peer inside its own bind->listen window, which the
            # chmod below keeps open) answers ECONNREFUSED exactly like a
            # stale file, so the unlink needs an age guard: a crash leaves the
            # file at its old bind-time mtime, while a live peer's
            # freshly-bound socket is seconds old. Unlink only the
            # provably-stale case.
            probe.close()
            age = time.time() - SOCKET_PATH.stat().st_mtime
            if age > STALE_SOCKET_SECS:
                print(
                    f"monai_worker: {SOCKET_PATH} is stale (no listener, "
                    f"{age:.1f}s old); unlinking it",
                    file=sys.stderr,
                )
                SOCKET_PATH.unlink()
            else:
                raise SystemExit(
                    f"monai_worker: {SOCKET_PATH} is not listening yet "
                    f"({age:.1f}s old); refusing to unlink a socket a running "
                    "process may still be bringing up"
                )
        else:
            # The connect is in progress: a listener may exist but has not
            # accepted within the bound. Either way the socket is owned by a
            # process that is still running, so it is NOT unlinked; the only
            # provably-dead case (ECONNREFUSED) was handled above.
            writable = select.select([], [probe], [], PROBE_TIMEOUT_SECS)[1]
            probe.close()
            if writable:
                raise SystemExit(
                    f"monai_worker: another daemon is listening on {SOCKET_PATH}"
                )
            raise SystemExit(
                f"monai_worker: {SOCKET_PATH} is busy (a live daemon did not accept "
                "within the probe window); refusing to unlink a socket a running "
                "process owns"
            )
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    # The socket is created with the process umask applied and chmod'ed to 0600
    # afterwards, which leaves a window in which a permissive umask makes it
    # world-readable and -connectable. Creating and binding it under 0177 (no
    # group or other bits at all) closes that window; the chmod stays because
    # it states the mode the file must end up with rather than relying on the
    # umask arithmetic.
    previous = os.umask(0o177)
    try:
        listener.bind(str(SOCKET_PATH))
    finally:
        os.umask(previous)
    os.chmod(SOCKET_PATH, stat.S_IRUSR | stat.S_IWUSR)
    listener.listen(1)
    return listener


def _terminate(_signum, _frame):
    """SIGTERM handler: unwind like a keyboard interrupt.

    systemd stop, `docker stop` and a k8s pod stop all send SIGTERM. The
    DEFAULT disposition terminates the process WITHOUT running `finally`, so
    the socket and port file would survive and the next start would refuse to
    unlink them (`listen()` treats a stale socket as the operator's to
    remove). Raising SystemExit runs `main`'s `finally`, which is
    what removes them - the `finally` now wraps the model load, not just the
    serve loop. SIGKILL and OOM still leave the file behind; they
    cannot run cleanup, and that is a separate, operator-visible failure.
    """
    raise SystemExit(0)


def main():
    if len(sys.argv) != 1:
        print(f"usage: {sys.argv[0]}   (takes no arguments; see README.md)", file=sys.stderr)
        raise SystemExit(2)
    listener = listen()
    # The `finally` here is the ONE place that removes the socket and port
    # file, and it must run whether the process exits from the serve loop, a
    # SIGTERM that lands during the model load, or a failed load - so it wraps
    # `_run`, which is the rest of main's work.
    try:
        _run(listener)
    except KeyboardInterrupt:
        pass
    finally:
        listener.close()
        for name in ("monai_worker.port",):
            try:
                pathlib.Path(__file__).with_name(name).unlink()
            except OSError:
                pass
        if os.name != "nt":
            # This process created the socket, so it is the owner that may
            # remove it - and the only one that may.
            try:
                SOCKET_PATH.unlink()
            except OSError:
                pass


def _run(listener):
    if os.name != "nt":
        print(f"monai_worker: listening on {SOCKET_PATH}", file=sys.stderr)
    # SIGTERM is what systemd stop, `docker stop` and a k8s pod stop send. The
    # default disposition terminates without unwinding, so `main`'s `finally`
    # would never run and the socket would survive for the next start to trip
    # over. Raising SystemExit instead lets that `finally` remove it - and the
    # `finally` covers the model load too, because a SIGTERM that lands while
    # `segmenter()` is still importing must clean up exactly like one that
    # lands in the serve loop.
    signal.signal(signal.SIGTERM, _terminate)
    # The health endpoint starts BEFORE the model load, with readiness false:
    # a probe that arrives while torch is still importing gets the documented
    # 503, not a connection failure - the endpoint is the one thing an
    # orchestrator must be able to ask while the daemon does nothing else.
    #
    # The endpoint must answer on EVERY platform. A Unix supervisor (systemd,
    # k8s on Linux) cannot HTTP-GET a filesystem socket, so the endpoint is
    # loopback TCP there too; only the work socket changes transport. The
    # default follows the listening port on Windows (a config may name port 0
    # and publish the real one) and is the documented fixed TCP_PORT + 1
    # (8758) on Unix, where a filesystem socket has no port to derive from.
    # MONAI_HEALTH_PORT overrides both.
    if os.name == "nt":
        try:
            bound = int(pathlib.Path(__file__).with_name("monai_worker.port").read_text().strip())
        except (OSError, ValueError):
            bound = TCP_PORT
        health_port = int(os.environ.get("MONAI_HEALTH_PORT", bound + 1))
    else:
        health_port = int(os.environ.get("MONAI_HEALTH_PORT", TCP_PORT + 1))
    # The health listener is bound HERE, on the serve thread, before the
    # serve loop starts. A failed bind used to live inside a daemon thread
    # that only printed and returned, so the main thread kept serving tasks
    # with no health endpoint; binding synchronously turns it into a startup
    # failure the supervisor sees. On Windows a work port of 65535 derives
    # health_port 65536, which `bind` cannot express, so the range check
    # catches it with a named message instead of an OverflowError inside the
    # thread.
    if not 1 <= health_port <= 65535:
        raise SystemExit(
            f"monai_worker: health port {health_port} is not in 1..65535; set "
            "MONAI_HEALTH_PORT to a valid port or use a work port below 65535"
        )
    health_listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    health_listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    try:
        health_listener.bind((TCP_HOST, health_port))
        health_listener.listen(8)
    except (OSError, OverflowError) as error:
        health_listener.close()
        raise SystemExit(
            f"monai_worker: health endpoint cannot bind {TCP_HOST}:{health_port}: {error}"
        ) from None
    threading.Thread(target=serve_health, args=(health_port, health_listener), daemon=True).start()
    # The model is loaded HERE, on the serve thread, before the first accept:
    # a request that arrives while torch is still importing would otherwise
    # pay the load inside its own task. `set_ready` is what turns the health
    # endpoint from 503 into 200, so a readiness probe holds traffic back
    # until the load actually finished. A failed load still exits non-zero,
    # so the orchestrator sees a crash rather than a silently unready daemon.
    try:
        segmenter()
    except Exception as error:  # noqa: BLE001 - a failed load is reported, not swallowed
        print(f"monai_worker: the segmenter did not load: {type(error).__name__}: {error}", file=sys.stderr)
        raise SystemExit(1) from None
    # The segment list is resolved HERE, before readiness: a real bundle the
    # resolver refuses (not a DICOMweb volume, unknown label, no card) fails
    # startup rather than lying about it on the first study. The synthetic
    # stub keeps its fixed spleen list.
    try:
        resolve_segments()
    except Exception as error:  # noqa: BLE001 - a failed resolve is reported, not swallowed
        print(f"monai_worker: the segment list did not resolve: {type(error).__name__}: {error}", file=sys.stderr)
        raise SystemExit(1) from None
    set_ready(True)
    # The accept timeout keeps an IDLE daemon healthy. The watchdog is stamped
    # at the top of the loop, and `accept()` without a timeout would block
    # forever after the stamp: a daemon that simply has no clients would read
    # as hung once WATCHDOG_STALE_SECS elapsed. A timeout well inside that
    # window wakes the loop to stamp again; each wake-up is an idle poll, not
    # work.
    listener.settimeout(IDLE_POLL_SECS)
    while True:
        # The watchdog is stamped BEFORE `accept` blocks, i.e. only while
        # this loop is genuinely ready to take work. A hung inference
        # never reaches here again, so the stamp goes stale and the health
        # endpoint reports 500 - the one signal an orchestrator restarts on.
        stamp_watchdog()
        try:
            sock, _ = listener.accept()
        except socket.timeout:
            # Idle wake-up: no client arrived. Re-enter the loop, which
            # re-stamps the watchdog, so a healthy idle daemon never
            # reports 500.
            continue
        # The task's watchdog window starts at ACCEPT, not at the top of the
        # loop: `accept` may have blocked for up to IDLE_POLL_SECS before the
        # client arrived, and the stamp above is then already that old. A
        # task that legitimately runs WATCHDOG_STALE_SECS would otherwise
        # read as hung while still inside its own window.
        stamp_watchdog()
        serve_connection(Client(sock))


if __name__ == "__main__":
    main()