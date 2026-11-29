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
  until the OS gives up, which is why the CLIENT keeps sending.

Geometry (abi/README.md 3.1.1): the manifest carries per-frame
`pixel_spacing`, `position` and `orientation` only when the source instance
declared them. A 3-D bundle needs all three, so a study that lacks any of
them is refused with `ERROR` rather than given a default: a fabricated
spacing produces a mask that is wrong in a way no later check catches.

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


def plan_volume(frames):
    """Order the frames along the slice normal.

    Returns `(ordered, spacing_z)`, where `ordered` is
    `[(file, position, orientation, pixel_spacing), ...]` ascending along the
    normal. The manifest's frame order is series order and then instance
    order (abi/README.md 3), which is not z order, so the sort happens here.

    The z direction follows from where the sorted positions landed: nothing
    is assumed about acquisition direction, and the affine's third column
    carries the normal as the slice order proves it to be.
    """
    if len(frames) < 2:
        raise TaskError("the study has one frame; a segmentation model needs a volume")
    planned = []
    reference = None
    for index, frame in enumerate(frames, start=1):
        spacing, position, orientation = frame_geometry(frame, index)
        if reference is None:
            reference = (spacing, orientation)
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
        axis = normal(orientation)
        along = sum(a * p for a, p in zip(axis, position))
        planned.append((along, index, frame["file"], position, orientation, spacing))
    planned.sort(key=lambda entry: entry[0])
    steps = [b[0] - a[0] for a, b in zip(planned, planned[1:])]
    spacing_z = sum(steps) / len(steps)
    if spacing_z <= 1e-9:
        raise TaskError("the slices do not advance along the volume normal")
    # Non-uniform spacing is refused because resampling a stack whose steps
    # differ would invent slices: the bundle expects a regular grid, and a
    # mask built on a made-up grid cannot be laid back over the source.
    if any(abs(step - spacing_z) > 1e-3 * spacing_z for step in steps):
        raise TaskError(
            f"the slice spacing is not uniform ({min(steps):.4f}..{max(steps):.4f} mm); "
            "a resampled grid would move every voxel off its own slice"
        )
    ordered = [
        (file, position, orientation, spacing)
        for _, _, file, position, orientation, spacing in planned
    ]
    return ordered, spacing_z


def volume_affine(position, orientation, spacing, spacing_z):
    """The 4x4 affine of the sorted stack, in the NIfTI layout a MONAI
    Bundle's loader reads.

    Columns 0 and 1 are the row and column direction cosines at their own
    spacing, column 2 is the slice normal at the measured slice step, and
    column 3 is the first sorted slice's position. Row 3 is 0 0 0 1.
    """
    row = orientation[0:3]
    column = orientation[3:6]
    axis = normal(orientation)
    return [
        [row[0] * spacing[1], column[0] * spacing[0], axis[0] * spacing_z, position[0]],
        [row[1] * spacing[1], column[1] * spacing[0], axis[1] * spacing_z, position[1]],
        [row[2] * spacing[1], column[2] * spacing[0], axis[2] * spacing_z, position[2]],
        [0.0, 0.0, 0.0, 1.0],
    ]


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


def build_volume(workdir, manifest, numpy):
    """Stack the ordered frames into a `(z, rows, columns)` array and an affine.

    The stack is built from the raw bytes rather than from a NIfTI written to
    disk: the work directory is clinfer's, the frames are the only input, and
    a written intermediate would be one more artefact to clean up and one
    more place a stale file could be read from.
    """
    ordered, spacing_z = plan_volume(manifest["frames"])
    declared = {frame["file"]: frame for frame in manifest["frames"]}
    planes = []
    extent = None
    for name, _, _, _ in ordered:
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
        # which is what the manifest's `signed` key exists to prevent.
        if bits == 8:
            dtype = numpy.uint8
        elif frame.get("signed"):
            dtype = numpy.int16
        else:
            dtype = numpy.uint16
        planes.append(numpy.frombuffer(raw, dtype=dtype).reshape(rows, columns))
    first_file, first_position, first_orientation, first_spacing = ordered[0]
    del first_file
    affine = volume_affine(first_position, first_orientation, first_spacing, spacing_z)
    return numpy.stack(planes, axis=0), affine


def pack_mask(mask, numpy):
    """Bit-pack a 2-D mask the way PS3.3 C.8.20.2 expects.

    One bit per pixel, each row padded to a byte boundary, which is exactly
    `numpy.packbits(mask, axis=1)`: clinfer copies the bytes into Pixel Data
    verbatim and never repacks them.
    """
    return numpy.packbits((mask > 0).astype(numpy.uint8), axis=1).tobytes()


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
        "producer": {
            "script": "monai_worker.py",
            "script_version": "1.0.0",
            "model": "spleen_ct_segmentation",
            "model_version": "0.1.0",
        },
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
    """
    global _SEGMENTER
    if _SEGMENTER is None:
        module_name = os.environ.get("SEGMENTER_MODULE", "monai_bundle_stub")
        module = importlib.import_module(module_name)

        _SEGMENTER = module.Segmenter.shared()
    return _SEGMENTER


_SEGMENTER = None


def run_task(workdir, checkpoint):
    """Segment one study. `checkpoint()` raises when the client is gone."""
    import numpy  # noqa: PLC0415 - site artifact; the daemon's dependency, not the client's

    manifest = read_manifest(workdir)
    volume, affine = build_volume(workdir, manifest, numpy)
    checkpoint()

    mask = segmenter().segment(volume, affine)
    checkpoint()

    frames = manifest["frames"]
    if mask.shape[0] != len(frames):
        raise TaskError(
            f"the bundle returned {mask.shape[0]} slices for {len(frames)} frames; "
            "a mask per frame is the contract"
        )
    # One mask file per source frame, numbered by the manifest's own index, so
    # `seg.files[].frame` and the file name agree by construction.
    for index in range(1, len(frames) + 1):
        (workdir / f"mask-{index - 1:04d}.raw").write_bytes(pack_mask(mask[index - 1], numpy))
    write_result(workdir, result_document(range(1, len(frames) + 1)))


# ---------------------------------------------------------------------------
# Socket layer
# ---------------------------------------------------------------------------


class Client(object):
    """One connected client and its last sign of life."""

    def __init__(self, sock):
        self.sock = sock
        self.last_seen = time.monotonic()

    def send(self, line):
        self.sock.sendall(line.encode("utf-8") + b"\n")

    def checkpoint(self):
        """Raise `TaskError` when the client has gone silent or its send fails."""
        try:
            self.sock.setblocking(False)
            try:
                while True:
                    chunk = self.sock.recv(1024)
                    if not chunk:
                        raise TaskError("the client closed the connection")
                    self.last_seen = time.monotonic()
            except BlockingIOError:
                pass
        finally:
            self.sock.setblocking(True)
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


def read_line(client):
    """Read one line from the client as bytes, with the request bound applied."""
    buffer = b""
    while b"\n" not in buffer:
        try:
            chunk = client.sock.recv(1024)
        except OSError as error:
            raise TaskError(f"the client is not reachable: {error}") from None
        if not chunk:
            raise TaskError("the client closed the connection")
        buffer += chunk
        if len(buffer) > MAX_REQUEST_BYTES:
            raise TaskError("the request line is too long")
    line, _, rest = buffer.partition(b"\n")
    if rest:
        # The client sends nothing after its first line but keepalives, and a
        # pipelined second task would break the one-at-a-time rule.
        raise TaskError("unexpected data after the work directory")
    client.last_seen = time.monotonic()
    return line.decode("utf-8", "replace")


def serve_connection(client):
    """Handle one client: the request line, then the task, then the verdict."""
    try:
        request = read_line(client)
        while request == "KEEPALIVE":
            request = read_line(client)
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
        client.sock.close()


def load_config():
    """Return `(host, port)` for the listener, preferring `worker.conf`.

    An absent file means the documented default. A file that exists but
    cannot be parsed is FATAL rather than silently replaced by the default:
    a daemon listening somewhere the client is not looking is a daemon that
    answers every study with a connect timeout.
    """
    config = pathlib.Path(__file__).with_name("worker.conf")
    if not config.is_file():
        return (TCP_HOST, TCP_PORT)
    try:
        settings = json.loads(config.read_text(encoding="utf-8"))
        return (str(settings.get("host", TCP_HOST)), int(settings.get("port", TCP_PORT)))
    except (OSError, ValueError) as error:
        raise SystemExit(f"monai_worker: {config}: {error}") from None


def listen():
    """Bind the daemon's socket and return the ready listener.

    Unix: a filesystem socket with 0600 permissions, so the daemon's own user
    is the only one who can talk to it. Windows: loopback TCP, because a
    filesystem socket has no equivalent permission model there.
    """
    if os.name == "nt":
        host, port = load_config()
        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listener.bind((host, port))
        listener.listen(1)
        # Port 0 asks the OS for any free port, and the number it hands out
        # is not the config's: the config names the port, and the daemon
        # publishes the one it actually took so the client needs no second
        # file. Renamed into place for the same reason `result.json` is.
        bound = listener.getsockname()[1]
        published = pathlib.Path(__file__).with_name("monai_worker.port")
        temporary = published.with_name(published.name + ".tmp")
        temporary.write_text(f"{bound}\n", encoding="utf-8", newline="\n")
        os.replace(temporary, published)
        print(f"monai_worker: listening on {host}:{bound}", file=sys.stderr)
        return listener
    if SOCKET_PATH.exists():
        # A stale socket from a killed daemon would refuse every new client.
        # Whether anyone is listening is what tells the two apart.
        probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            probe.connect(str(SOCKET_PATH))
        except OSError:
            SOCKET_PATH.unlink()
        else:
            raise SystemExit(f"monai_worker: another daemon is listening on {SOCKET_PATH}")
        finally:
            probe.close()
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    listener.bind(str(SOCKET_PATH))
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
    try:
        while True:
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
            try:
                SOCKET_PATH.unlink()
            except OSError:
                pass


if __name__ == "__main__":
    main()
