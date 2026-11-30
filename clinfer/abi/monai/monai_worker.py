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

Masks are bit-packed LSB-first over the WHOLE frame (PS3.5 8.1): the first
pixel is the least significant bit, which is `numpy.packbits(...,
bitorder="little")` on the flattened mask. A mask file is padded to a whole
number of bytes because it is read a byte at a time, but those pad bits are
not pixels: clinfer takes only the `rows * cols` significant bits of each
frame and repacks them into one continuous Pixel Data stream, padding ONCE
to an even byte count (PS3.5 8.1, 8.1.1). Do not assume the file's bytes
appear verbatim in the segmentation.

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

import importlib
import json
import os
import pathlib
import socket
import stat
import sys
import tempfile
import threading
import time

# Address of the daemon. On Unix this is a filesystem socket with 0600
# permissions, so the filesystem is the access control; on Windows it is
# loopback TCP, where every local process can connect and the mitigation is
# the work-directory validation below. Both mirror `worker_client.py`.
SOCKET_PATH = pathlib.Path(__file__).with_name("monai_worker.sock")
TCP_HOST = "127.0.0.1"
TCP_PORT = 8757

# Seconds of client silence after which a task is abandoned. The client
# keepalives every half of this; the margin is what lets one keepalive be
# lost without ending a live task.
HEARTBEAT_SECS = 5.0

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


def serve_health(port):
    """Answer health probes on loopback until the process ends.

    A separate THREAD, not a branch in the serve loop: the whole point is to
    answer while the loop is blocked inside a model call, and a loop that is
    blocked cannot answer anything. It binds its own loopback socket and does
    no work beyond reading the two shared values.

    The protocol is a single HTTP/1.1 exchange: read the request line, answer
    with the status, and close. A probe does not reuse connections, and not
    keeping one alive is what makes this fit in a few dozen lines.
    """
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

# The segment this producer declares. The category is "Anatomical Structure"
# (CID 7150, UID 1.2.840.10008.6.1.496) and the type is Spleen (CID 4030
# "CT, MR and PET Anatomy Imaged", UID 1.2.840.10008.6.1.307, reachable from
# CID 7192 "Anatomical Structure Segmentation Property Type", UID
# 1.2.840.10008.6.1.1191). The codes and their sources are recorded in
# standard/ps3.3/segmentation-segment-property-category.json and
# standard/snomed/sct/verified-anatomy-and-procedure-codes.json.
SPLEEN_SEGMENT = {
    "label": "SPLEEN",
    "category": {"code": "T-D0005", "scheme": "SRT", "meaning": "Anatomical Structure"},
    "type": {"code": "T-C3000", "scheme": "SRT", "meaning": "Spleen"},
    # Recommended Display CIELab Value, in the encoding PS3.3 C.10.7.1.1
    # defines: L* scaled by 655.35, a*/b* shifted by 0x8080 and scaled by
    # 257. These are the components of a plain red (L* 53.24, a* 80.09,
    # b* 67.20); a reader decodes the CIELab encoding, so a bare RGB triple
    # here would display as almost black.
    "color": [round(53.24 * 655.35), round(80.09 * 257 + 0x8080), round(67.20 * 257 + 0x8080)],
    "algorithm": "AUTOMATIC",
}


class TaskError(Exception):
    """A failed task: the message is what the client relays to stderr."""


# ---------------------------------------------------------------------------
# Geometry
# ---------------------------------------------------------------------------


def numbers(value, count, index, key):
    try:
        parsed = [float(component) for component in value]
    except (TypeError, ValueError):
        raise TaskError(f"frame {index}: {key} is not a list of numbers") from None
    if len(parsed) != count:
        raise TaskError(f"frame {index}: {key} has {len(parsed)} values, expected {count}")
    if any(component != component or component in (float("inf"), float("-inf")) for component in parsed):
        raise TaskError(f"frame {index}: {key} carries a value that is not finite")
    return parsed


def frame_geometry(frame, index):
    """Return `(pixel_spacing, position, orientation)` for one manifest frame.

    Every key is required here although the manifest makes them optional:
    that is the difference between the document (which reports what the
    source declared) and a volume builder (which cannot work without it).
    """
    missing = [
        key for key in ("pixel_spacing", "position", "orientation") if frame.get(key) is None
    ]
    if missing:
        raise TaskError(
            f"frame {index} carries no {', '.join(missing)}; a volume cannot be built "
            "without the Image Plane attributes the source declared, and substituting "
            "a default would produce a mask nobody can place"
        )
    return (
        numbers(frame["pixel_spacing"], 2, index, "pixel_spacing"),
        numbers(frame["position"], 3, index, "position"),
        numbers(frame["orientation"], 6, index, "orientation"),
    )


def same_orientation(first, second):
    """Whether two direction-cosine sextets describe the same plane.

    Compared with a tolerance rather than exactly: the six values are DS
    decimals from the source, and re-serialisation can move the last digit
    without meaning anything. 1e-4 is an order below the smallest cosine
    difference that moves a voxel in a clinical volume.
    """
    return all(abs(a - b) <= 1e-4 for a, b in zip(first, second))


# Largest distance, in millimetres, a slice centre may sit from the line fitted
# through the stack. 1e-4 mm is a tenth of a micrometre: two orders below the
# thickness of a single CT voxel (0.05 mm at the finest clinical pitch) and well
# above the rounding of a DS-coded position (a 6-significant-digit DS in a
# whole-body coordinate resolves to ~0.001 mm only when the default Template
# TID is used, so this stays an order finer than the source's own precision).
ORIENTATION_TOLERANCE_MM = 1e-4


def normal(orientation):
    """The slice normal (PS3.3 C.7.6.2.1-1): the cross product of the row and
    column direction cosines."""
    row = orientation[0:3]
    column = orientation[3:6]
    return [
        row[1] * column[2] - row[2] * column[1],
        row[2] * column[0] - row[0] * column[2],
        row[0] * column[1] - row[1] * column[0],
    ]


def unit(vector):
    """`vector` at length one.

    The cross product of two unit direction cosines is a unit vector only when
    they are perpendicular AND exact. A source that rounds the cosines to six
    decimals leaves a normal a few parts in a million off unit length, which is
    invisible when projecting a position but not when measuring a residual
    against 1e-4 mm: an unnormalised axis scales the along-axis subtraction.
    """
    length = sum(component * component for component in vector) ** 0.5
    if length == 0.0:
        raise TaskError("the direction cosines are degenerate; the stack has no normal")
    return [component / length for component in vector]


# How far a direction cosine may stray from unit length or perpendicularity
# before the pair is not an orientation. PS3.3 C.7.6.2.1.1 defines the Image
# Orientation Patient values as "the direction cosines of the first row and
# the first column", and a direction cosine is by definition a component of a
# UNIT vector. 1e-4 is the same bound the orientation comparison uses: it
# covers DS rounding to six decimals (an error of ~5e-7 per component, so
# ~1e-6 on a length) with two orders to spare, and it is far below the 0.5
# of a genuinely sheared pair.
ORTHOGONALITY_TOLERANCE = 1e-4


def check_orientation(orientation, where):
    """Refuse direction cosines that are not two unit, perpendicular vectors.

    PS3.3 C.7.6.2.1.1: (0020,0037) carries "the direction cosines of the first
    row and the first column". A direction cosine is a component of a unit
    vector, and the row and column are orthogonal because they are in-plane
    axes of one image. A pair that violates either property is not an
    orientation - [1,0,0, 0.5,1,0] shears the affine, placing voxels where no
    pixel was acquired, and the shear is invisible in the residual check
    because a sheared basis still projects cleanly onto its own cross product.

    The check is on the COSINES, before the cross product: `normal()` would
    happily return a direction for the sheared pair, and normalising it hides
    the very defect (a normal is always unit after normalisation).
    """
    row = orientation[0:3]
    column = orientation[3:6]
    row_length = sum(component * component for component in row) ** 0.5
    column_length = sum(component * component for component in column) ** 0.5
    if abs(row_length - 1.0) > ORTHOGONALITY_TOLERANCE:
        raise TaskError(
            f"{where}: the row direction cosines {row} are not a unit vector "
            f"(length {row_length:.6f}, expected 1.0). PS3.3 C.7.6.2.1.1 defines "
            "them as direction cosines, so a non-unit pair is not an orientation"
        )
    if abs(column_length - 1.0) > ORTHOGONALITY_TOLERANCE:
        raise TaskError(
            f"{where}: the column direction cosines {column} are not a unit vector "
            f"(length {column_length:.6f}, expected 1.0). PS3.3 C.7.6.2.1.1 defines "
            "them as direction cosines, so a non-unit pair is not an orientation"
        )
    dot = sum(a * b for a, b in zip(row, column))
    if abs(dot) > ORTHOGONALITY_TOLERANCE:
        raise TaskError(
            f"{where}: the row and column direction cosines are not perpendicular "
            f"(dot product {dot:.6f}). A sheared pair is not an image plane, and "
            "building the affine from it would place voxels where no pixel was "
            "acquired"
        )


def check_pixel_spacing(spacing, where):
    """Refuse a spacing that collapses an axis.

    PS3.3 C.7.6.3.1.1 makes Pixel Spacing Type 1 with positive values: a zero
    row or column spacing scales that axis to nothing, and every voxel in it
    maps to the same point. Zero is valid only for a SINGLETON dimension, and
    a volume this builder accepts is never one - the whole stack needs the
    in-plane extent, and `rows * columns` samples imply both gaps are real.
    """
    for axis, value in zip(("row", "column"), spacing):
        if value <= 0.0:
            raise TaskError(
                f"{where}: pixel_spacing {spacing} has a non-positive {axis} gap. "
                "Zero is only valid for a singleton dimension, and a volume's "
                "in-plane axes both span more than one sample"
            )


def plan_volume(frames):
    """Order the frames along the slice normal.

    Returns `(ordered, spacing_z, axis)`, where `ordered` is
    `[(manifest_index, file, position, orientation, pixel_spacing), ...]`
    ascending along the normal, `spacing_z` is the measured slice step and
    `axis` is the ONE reference normal both were measured against. The manifest's frame order is series order and
    then instance order (abi/README.md 3), which is not z order, so the sort
    happens here - and the manifest index travels WITH each slice, because the
    mask that comes back is indexed by z rank while `seg.files[].frame` names
    the SOURCE frame.

    The z direction follows from where the sorted positions landed: nothing
    is assumed about acquisition direction, and the affine's slice column
    carries the normal as the slice order proves it to be.
    """
    if len(frames) < 2:
        raise TaskError("the study has one frame; a segmentation model needs a volume")
    planned = []
    reference = None
    reference_axis = None
    for index, frame in enumerate(frames, start=1):
        spacing, position, orientation = frame_geometry(frame, index)
        check_pixel_spacing(spacing, f"frame {index}")
        check_orientation(orientation, f"frame {index}")
        if reference is None:
            reference = (spacing, orientation)
            # ONE axis for the whole stack. `same_orientation` admits
            # cosines that differ by up to its tolerance, and projecting each
            # position onto its OWN frame's normal makes those differences
            # accumulate along the series: a stack that rotates by 4e-5 rad
            # per slice measures 1.04 mm instead of 1.0, and both the
            # spacing and the affine would be built from the drift. This is
            # deliberately the same axis the residual check and the affine
            # use below, so the step is the step the affine places.
            reference_axis = unit(normal(orientation))
        else:
            reference_spacing, reference_orientation = reference
            if not same_orientation(reference_orientation, orientation):
                raise TaskError(
                    f"frame {index} has a different orientation from frame 1; frames with "
                    "different direction cosines are not one volume (gantry tilt or a second "
                    "series), and concatenating them would place voxels at wrong positions"
                )
            if abs(spacing[0] - reference_spacing[0]) > 1e-6 or abs(spacing[1] - reference_spacing[1]) > 1e-6:
                raise TaskError(
                    f"frame {index} has pixel_spacing {spacing}, frame 1 has {reference_spacing}; "
                    "one volume has one in-plane spacing"
                )
        along = sum(a * p for a, p in zip(reference_axis, position))
        planned.append((along, index, frame["file"], position, orientation, spacing))
    planned.sort(key=lambda entry: entry[0])
    steps = [b[0] - a[0] for a, b in zip(planned, planned[1:])]
    spacing_z = sum(steps) / len(steps)
    if spacing_z <= 1e-9:
        raise TaskError(
            "the slices do not advance along the volume normal (every position "
            "projects to the same point); one task covers one series, and a stack "
            "whose slices overlap along the normal is not one"
        )
    # Two series interleaved along z produce a stack whose steps alternate
    # between two very different values: the uniformity check below catches it
    # as non-uniform, and this message says WHY. A series that shares a
    # position with another is the degenerate case above, so the two checks
    # together cover "this is not one volume" without needing a series UID the
    # manifest does not carry.
    if len(planned) > 2:
        repeats = sum(1 for step in steps if step <= 1e-9)
        if repeats:
            raise TaskError(
                f"{repeats} pair(s) of frames sit at the same position along the "
                "volume normal; two series interleaved in one task cannot be "
                "separated by geometry alone, so they are refused rather than "
                "meshed as one stack"
            )
    # Non-uniform spacing is refused because resampling a stack whose steps
    # differ would invent slices: the bundle expects a regular grid, and a
    # mask built on a made-up grid cannot be laid back over the source.
    #
    # The bound has TWO parts, because a uniform stack can still differ from
    # its own mean. Positions are DS decimals: a 0.3125 mm acquisition written
    # to three decimals is z = 0, 0.313, 0.625, 0.938, 1.25, whose steps are
    # 0.313 and 0.312 against a mean of 0.3125 - a relative deviation of
    # 1.6e-3 that is rounding, not non-uniformity. Half a unit in the last
    # written decimal is the most DS rounding can cost, so that absolute
    # allowance is compared in ADDITION to the relative one; a stack whose
    # steps genuinely differ (1, 1, 7, 1 mm against a mean of 2.5) misses
    # both by two orders of magnitude.
    source_rounding_mm = 1e-3
    if any(
        abs(step - spacing_z) > max(1e-3 * spacing_z, source_rounding_mm)
        for step in steps
    ):
        raise TaskError(
            f"the slice spacing is not uniform ({min(steps):.4f}..{max(steps):.4f} mm); "
            "a resampled grid would move every voxel off its own slice"
        )
    # Sorting by the projection onto the normal says nothing about where a slice
    # sits SIDEWAYS. A stack shifted in x or y keeps every projection and loses
    # the shift, which the affine then drops - so the slice would be placed on
    # a line it is not on. Each position must therefore lie on the fitted line:
    # first slice plus k steps along the normal, within the same tolerance the
    # geometry checks use.
    #
    # The residual is the PERPENDICULAR part of the offset, not a max over all
    # three components: the along-axis part is the slice's own rank times the
    # step, and a source that rounded z to three decimals makes it differ from
    # the fitted step by up to half a micron while the slice still sits exactly
    # on the line. Measuring the components would report that rounding as a
    # sideways shift. The step-uniformity check above is the axial gate.
    axis = reference_axis
    origin = planned[0][3]
    for rank, entry in enumerate(planned):
        _, index, _, position, _, _ = entry
        expected = [origin[c] + rank * spacing_z * axis[c] for c in range(3)]
        offset = [position[c] - expected[c] for c in range(3)]
        # Remove the along-axis part, then measure what is left.
        along = sum(o * a for o, a in zip(offset, axis))
        perpendicular = [offset[c] - along * axis[c] for c in range(3)]
        residual = max(abs(component) for component in perpendicular)
        if residual > ORIENTATION_TOLERANCE_MM:
            raise TaskError(
                f"frame {index} sits {residual:.3f} mm off the volume normal (position "
                f"{position}, expected {['%.3f' % v for v in expected]}); slices displaced "
                "sideways are not one stack, and placing them on the line would move "
                "voxels the source did not move"
            )
    ordered = [
        (index, file, position, orientation, spacing)
        for _, index, file, position, orientation, spacing in planned
    ]
    return ordered, spacing_z, axis


def volume_affine(position, orientation, spacing, spacing_z, axis=None):
    """The 4x4 affine of the sorted stack, in RAS space.

    The columns follow the ARRAY's own axes, which is what an affine maps:
    `build_volume` returns `(z, rows, columns)`, so column 0 is the slice
    normal at the measured slice step, column 1 is the COLUMN direction cosine
    at `spacing[0]` (the row index advancing), and column 2 is the ROW
    direction cosine at `spacing[1]` (the column index advancing). Putting the
    slice normal anywhere but column 0 moves a point in-plane for every slice
    step, which is a volume sheared one way per slice.

    Column 3 is the first sorted slice's position, row 3 is 0 0 0 1.

    The result is in RAS (right-anterior-superior), the space MONAI's
    MetaTensor defaults to, NOT the DICOM LPS the manifest carries: the
    geometry above is built from (0020,0032)/(0020,0037) verbatim and then
    converted by [`to_ras_affine`], which is what MONAI's own DICOM readers do
    (`affine_lps_to_ras=True`). The ARRAY is not reordered by that conversion -
    it negates the x and y rows of the affine, never touches the data.
    """
    row = orientation[0:3]
    column = orientation[3:6]
    # The slice axis is the caller's, when it has one: `plan_volume` measures
    # the z step against ONE reference normal, and the affine has to place the
    # slices along that same axis or the step it was measured at is not the
    # step the grid uses.
    if axis is None:
        axis = normal(orientation)
    lps = [
        [axis[0] * spacing_z, column[0] * spacing[0], row[0] * spacing[1], position[0]],
        [axis[1] * spacing_z, column[1] * spacing[0], row[1] * spacing[1], position[1]],
        [axis[2] * spacing_z, column[2] * spacing[0], row[2] * spacing[1], position[2]],
        [0.0, 0.0, 0.0, 1.0],
    ]
    return to_ras_affine(lps)


def to_ras_affine(affine):
    """Convert an LPS affine to RAS: `diag(-1,-1,1,1) @ affine`.

    This is MONAI's `orientation_ras_lps` recipe (`monai/data/utils.py`), which
    its ITKReader and PydicomReader apply by default (`affine_lps_to_ras=True`)
    so a reader path and a path reading a MetaTensor agree. The operation
    negates the two COORDINATE rows that carry x and y - never the array axes -
    and it is valid for any stack orientation (axial, sagittal, coronal,
    oblique), because a row of the affine is a point's coordinate, not a
    slice's position in the array.

    Involutive: the same call converts RAS back to LPS, which is why
    [`from_ras_affine`] exists as a named partner rather than a second formula.
    """
    return [[-affine[r][c] if r < 2 else affine[r][c] for c in range(4)] for r in range(4)]


def from_ras_affine(affine):
    """Convert an affine from RAS back to DICOM LPS.

    The inverse of [`to_ras_affine`], and the same arithmetic: the conversion
    is its own inverse, so a producer that maps a RAS output back onto the
    source grid lands in the LPS the manifest and the SEG writer speak.

    Nothing on the mask path needs it today - a mask is per frame on the
    source grid and clinfer re-attaches the source's own LPS geometry - but the
    boundary contract has to be symmetric, and a real bundle adapter has to
    have the documented way back.
    """
    return to_ras_affine(affine)


# ---------------------------------------------------------------------------
# Task execution
# ---------------------------------------------------------------------------


def read_manifest(workdir):
    """Validate the client's work directory and return its manifest."""
    if not workdir.is_absolute():
        raise TaskError(f"{str(workdir)!r} is not an absolute path")
    if not workdir.is_dir():
        raise TaskError(f"{workdir} is not a directory")
    path = workdir / "manifest.json"
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        raise TaskError(f"{path} cannot be read: {error}") from None
    try:
        manifest = json.loads(text)
    except ValueError as error:
        raise TaskError(f"{path} is not JSON: {error}") from None
    frames = manifest.get("frames")
    if not isinstance(frames, list) or not frames:
        raise TaskError(f"{path} carries no frames")
    return manifest


def modality_lut(frame, name):
    """The linear Modality LUT a frame declares, as `(slope, intercept)` or None.

    PS3.3 C.11.1 defines the stage as `output = m*SV + b`, with Rescale Slope
    (0028,1053) as `m` and Rescale Intercept (0028,1052) as `b`. An instance
    that declares neither is the IDENTITY transformation, not a slope of 1
    with an intercept of -1024: inventing that pair would shift an MR whose
    samples are already meaningful.

    The sequence form is refused rather than approximated. C.11.1 makes the
    two forms exclusive and the sequence is an arbitrary table with no slope
    to substitute, so treating it as the identity would hand the bundle
    stored samples under the name of modality units.
    """
    if frame.get("modality_lut_sequence"):
        raise TaskError(
            f"{name} carries a Modality LUT Sequence; this producer applies only the "
            "linear rescale and will not treat stored samples as modality units"
        )
    slope = frame.get("rescale_slope")
    intercept = frame.get("rescale_intercept")
    if slope is None and intercept is None:
        # BOTH absent is the identity transformation (C.11 C.11-1 note).
        return None
    if slope is None or intercept is None:
        # Half a pair is a truncated source, not an identity: Table C.11-1b
        # makes Rescale Slope 1C "Required if Rescale Intercept is present",
        # and an intercept with no slope cannot be applied either. Falling
        # back to the identity would hand the bundle stored samples while the
        # manifest says a LUT exists - the confusion the keys exist to avoid.
        missing = "rescale_slope" if slope is None else "rescale_intercept"
        raise TaskError(
            f"{name} declares only half of its Modality LUT ({missing} is absent); "
            "the linear form needs both Rescale Slope and Rescale Intercept, and "
            "treating it as the identity would pass stored samples off as modality units"
        )
    return float(slope), float(intercept)


def build_volume(workdir, manifest, numpy):
    """Stack the ordered frames into a `(z, rows, columns)` array and an affine.

    The stack is built from the raw bytes rather than from a NIfTI written to
    disk: the work directory is clinfer's, the frames are the only input, and
    a written intermediate would be one more artefact to clean up and one
    more place a stale file could be read from.
    """
    ordered, spacing_z, axis = plan_volume(manifest["frames"])
    declared = {frame["file"]: frame for frame in manifest["frames"]}
    planes = []
    extent = None
    for _manifest_index, name, _, _, _ in ordered:
        frame = declared[name]
        raw = (workdir / "frames" / name).read_bytes()
        bits = int(frame["bits"])
        if bits not in (8, 16):
            raise TaskError(f"{name} declares {bits} bits; this producer reads 8 and 16")
        rows = int(frame["height"])
        columns = int(frame["width"])
        if extent is None:
            extent = (rows, columns)
        elif (rows, columns) != extent:
            raise TaskError(f"{name} is {columns}x{rows}, frame 1 is {extent[1]}x{extent[0]}")
        expected = rows * columns * (bits // 8)
        if len(raw) != expected:
            raise TaskError(
                f"{name} is {len(raw)} bytes, the manifest declares {expected}; the work "
                "directory was modified after clinfer built it"
            )
        # Only the sample DECODING happens here: the bundle resamples the
        # volume to a spacing of its own, but the values are its input. A
        # signed source read as unsigned is an inverted-contrast volume,
        # which is what the manifest's `signed` key exists to prevent - and it
        # applies at 8 bits too (PS3.3 C.7.6.3.1.2: Pixel Representation 1 is
        # two's complement, at 8 bits as much as at 16).
        if frame.get("signed"):
            dtype = numpy.int8 if bits == 8 else numpy.int16
        else:
            dtype = numpy.uint8 if bits == 8 else numpy.uint16
        plane = numpy.frombuffer(raw, dtype=dtype).reshape(rows, columns)
        # The rescale is applied AFTER decoding, in float32, because the
        # output of the Modality LUT stage is REAL: a CT whose samples are
        # unsigned 0..4095 becomes -1024..3071 HU, and fitting that back into
        # the stored integer range would clip every value below zero - the
        # air a segmentation model is asked to find.
        lut = modality_lut(frame, name)
        if lut is not None:
            slope, intercept = lut
            plane = (slope * plane.astype(numpy.float32)) + numpy.float32(intercept)
        planes.append(plane)
    first_index, first_file, first_position, first_orientation, first_spacing = ordered[0]
    del first_file, first_index
    affine = volume_affine(first_position, first_orientation, first_spacing, spacing_z, axis)
    # The manifest indices in z order, so `run_task` does not sort a second
    # time. The mask array is indexed by z RANK and the manifest by SOURCE
    # frame; one list is the mapping between them.
    ordered_indices = [index for index, _file, _position, _orientation, _spacing in ordered]
    return numpy.stack(planes, axis=0), affine, ordered_indices



def pack_mask(mask, numpy):
    """Bit-pack a 2-D mask the way PS3.5 8.1 expects.

    One bit per pixel over the WHOLE frame: rows run into each other inside a
    byte, and the only padding is at the end of the Value Field. PS3.5 8.1
    says the individual frames of a multi-frame image "are not padded" and
    that padding bits (if any) go "to the end of the Value Field", so a
    row-aligned reading is a different, non-conformant image as soon as the
    column count is not a multiple of 8: a 100-column frame is 1250 bytes,
    while 100 columns padded per row is 1300 and shifts every later frame by
    50 bytes. That is why the array is flattened before packing.

    The bit order is LSB-first: the FIRST pixel is the least significant bit
    of its byte, which is `bitorder="little"`. numpy's default packs
    MSB-first and reverses every byte of the frame; a viewer that decodes
    LSB-first (PS3.3 C.7.6.3.1.3, Composite Pixel Code) then draws it
    mirrored inside each byte.
    """
    flat = (mask > 0).astype(numpy.uint8).ravel()
    return numpy.packbits(flat, bitorder="little").tobytes()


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


def result_document(frame_indices):
    """The `seg` block, schema-exact (clinfer/src/abi/schema.rs).

    `protocol.version` is 1: version 2 belongs to the MANIFEST, whose
    `parameters` shape changed, and a result that copied it is refused with
    both versions named.

    There is no SOP UID and no `modality`/`series_description` key: clinfer
    maps `seg.files[].frame` onto the manifest's own frames and writes the
    object, so the producer supplies masks and labels only.
    """
    return {
        "protocol": {"name": "clinfer-abi", "version": 1},
        "producer": producer_identity(),
        "seg": {
            "segments": [SPLEEN_SEGMENT],
            "files": [
                {"file": f"mask-{index - 1:04d}.raw", "frame": index} for index in frame_indices
            ],
            # One segment means no pixel can belong to two, which is a fact
            # this producer knows rather than a guess (PS3.3 C.8.20.3).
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
    edits this function and drops the stub: the daemon's own half - frame
    ordering, the affine, mask packing, the result document - is identical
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
        if module_name in (STUB_MODULE, DEFAULT_MODULE) and not demo_opt_in():
            raise TaskError(
                f"the configured segmenter is the bundled stub ({module_name}), which "
                "produces SYNTHETIC masks and is not a production model. Set "
                "MONAI_DEMO_SYNTHETIC=1 to acknowledge that, or point "
                "SEGMENTER_MODULE at a real bundle adapter"
            )
        module = importlib.import_module(module_name)

        _SEGMENTER = module.Segmenter.shared()
    return _SEGMENTER


def demo_opt_in():
    """Whether the operator acknowledged that the stub is synthetic."""
    return os.environ.get("MONAI_DEMO_SYNTHETIC", "").strip() not in ("", "0")


def producer_identity():
    """The `producer` block for `result.json`.

    A real adapter names its own model and version; the stub says so plainly,
    so a downstream reader can tell a synthetic mask from an inference without
    guessing from the producer script's name.
    """
    module_name = os.environ.get("SEGMENTER_MODULE", DEFAULT_MODULE)
    if module_name in (STUB_MODULE, DEFAULT_MODULE):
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


def reject_mask_shape(mask, source_shape, frame_count):
    """Refuse a mask that is not the shape of the volume it came from.

    All three axes are checked, not just the slice count. A bundle resamples
    the volume to a spacing of its own, so its output is on ITS grid; a mask
    that is still on that grid names a frame it no longer covers, and writing
    it would lay a resampled image over the source. The comparison is on the
    DECLARED source volume, which `build_volume` already checked against the
    manifest, so the mismatch this catches is the bundle's, not the work
    directory's.
    """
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


def run_task(workdir, checkpoint):
    """Segment one study. `checkpoint()` raises when the client is gone."""
    import numpy  # noqa: PLC0415 - site artifact; the daemon's dependency, not the client's

    manifest = read_manifest(workdir)
    # ONE sort, one mapping. `build_volume` returns the ordered manifest
    # indices it stacked by z rank, and the mask writer reuses them: sorting
    # twice risked the two agreeing only by luck, and the mapping is exactly
    # what attaches each mask to its source frame.
    volume, affine, ordered_indices = build_volume(workdir, manifest, numpy)
    checkpoint()

    mask = segmenter().segment(volume, affine)
    # The model ran, so the wall clock has moved: check that the client is
    # still there BEFORE consuming the masks, so a task whose peer died during
    # the inference does not overwrite a previous result.
    checkpoint()

    frames = manifest["frames"]
    reject_mask_shape(mask, volume.shape, len(frames))
    # The mask array is indexed by z RANK, the manifest by SOURCE frame: the
    # mask for z-rank k belongs to `ordered_indices[k]`'s manifest frame, and
    # writing `mask-{k}.raw` with `frame: k` attached every mask to the wrong
    # image whenever the manifest order was not already z order.
    for rank, index in enumerate(ordered_indices):
        (workdir / f"mask-{index - 1:04d}.raw").write_bytes(pack_mask(mask[rank], numpy))
    # `result.json` is written LAST and only on the success path: it is the
    # completion marker, and a run that fails before this line leaves the
    # previous document untouched rather than half-overwritten.
    write_result(workdir, result_document(range(1, len(frames) + 1)))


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
            except BlockingIOError:
                pass
        finally:
            self.sock.setblocking(True)
        # Consume the KEEPALIVE lines that arrived; anything else is a
        # protocol error the serve loop will report when it next reads.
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
    # `is_file()` is false for a DIRECTORY named worker.conf, which made the
    # daemon listen on the default port while the client, reading the same
    # path, also fell back - two processes agreeing only by accident. Absence
    # is the one state that earns the default; anything else is attempted so
    # the read below reports it.
    if not config.exists():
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
        # Refuse to REPLACE a socket this process did not create. `unlink()`
        # was previously taken as "the old one is dead", but the file may be
        # a live daemon's socket - its owner could not have known a second
        # process was about to take its name - and a stale one is the
        # operator's to remove. The probe below only decides the MESSAGE;
        # neither branch deletes anything.
        probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            probe.connect(str(SOCKET_PATH))
        except OSError:
            raise SystemExit(
                f"monai_worker: {SOCKET_PATH} exists but nothing is listening on it. "
                "Refusing to unlink a socket this process did not create; remove "
                "the stale file yourself once you are sure no daemon owns it."
            ) from None
        else:
            raise SystemExit(f"monai_worker: another daemon is listening on {SOCKET_PATH}")
        finally:
            probe.close()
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


def main():
    if len(sys.argv) != 1:
        print(f"usage: {sys.argv[0]}   (takes no arguments; see README.md)", file=sys.stderr)
        raise SystemExit(2)
    listener = listen()
    if os.name != "nt":
        print(f"monai_worker: listening on {SOCKET_PATH}", file=sys.stderr)
    # The model is loaded HERE, on the serve thread, before the first accept:
    # a request that arrives while torch is still importing would otherwise
    # pay the load inside its own task. `set_ready` is what turns the health
    # endpoint from 503 into 200, so a readiness probe holds traffic back
    # until the load actually finished.
    try:
        segmenter()
    except Exception as error:  # noqa: BLE001 - a failed load is reported, not swallowed
        print(f"monai_worker: the segmenter did not load: {type(error).__name__}: {error}", file=sys.stderr)
        listener.close()
        raise SystemExit(1) from None
    set_ready(True)
    if os.name == "nt":
        host, _port = load_config()
        # The health port is the listening port plus one, or the explicit
        # MONAI_HEALTH_PORT. It is a separate loopback socket because it has
        # to answer while the serve loop is blocked inside a model call.
        try:
            bound = int(pathlib.Path(__file__).with_name("monai_worker.port").read_text().strip())
        except (OSError, ValueError):
            bound = _port
        health_port = int(os.environ.get("MONAI_HEALTH_PORT", bound + 1))
        del host
        threading.Thread(target=serve_health, args=(health_port,), daemon=True).start()
    try:
        while True:
            # The watchdog is stamped BEFORE `accept` blocks, i.e. only while
            # this loop is genuinely ready to take work. A hung inference
            # never reaches here again, so the stamp goes stale and the health
            # endpoint reports 500 - the one signal an orchestrator restarts on.
            stamp_watchdog()
            sock, _ = listener.accept()
            serve_connection(Client(sock))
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


if __name__ == "__main__":
    main()
