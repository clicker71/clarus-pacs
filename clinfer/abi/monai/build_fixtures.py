"""Build the two demo manifests, their raw frames, and the volume handoff.

The fixtures are synthetic and small on purpose: what the roundtrip gate
proves is the SHAPE of the daemon's output, and a 4x4x3 volume does that as
well as a study does, without shipping patient data.

`study_ok` carries full Image Plane geometry on every frame - `position`,
`orientation` and `pixel_spacing` - written in the same shape and order
clinfer writes them (abi/README.md 3.1.1), and deliberately NOT in z order:
frame 1 is the middle slice, so the ordering is exercised.

`study_no_geometry` is the same volume with those three keys removed, which
is what an instance that declared none of them produces. The daemon must
refuse it.

Both directories also carry the VOLUME HANDOFF (`volume.raw` and
`volume.json`) that clinfer now assembles for a model, because the producer
reads nothing else: `frames/*.raw` and `manifest.json` remain in the fixture
for clinfer's own side (the manifest is what sizes the study, and
`monai_roundtrip` reads the frames to check the handoff against them), not as
a producer input.

The handoff here is computed by the SAME rules Rust applies - rescale, the
one reference normal, the RAS affine - restated in this fixture builder so a
fixture can be built without a running clinfer. It is not a second
implementation on the production path: nothing but this script reads it, and
the parity gates compare Rust's own output against it.

    python build_fixtures.py
"""

import json
import pathlib
import struct

HERE = pathlib.Path(__file__).resolve().parent
FIXTURES = HERE / "fixtures"

ROWS = 4
COLUMNS = 4
SLICES = 3
PIXEL_SPACING = [0.8, 0.8]
# Axial stack: row direction along +x, column direction along +y, so the
# normal is +z and the positions differ only in z.
ORIENTATION = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
SLICE_SPACING = 2.5
INSTANCE_POSITIONS = [13.0, 10.5, 8.0]
# The manifest lists the middle slice first: series then instance order is
# not z order, and the daemon has to sort.
MANIFEST_ORDER = [1, 0, 2]
# The plate value each SLICE carries. Literal rather than derived: the
# fixture is the one place a producer's classification is pinned, so it states
# the numbers instead of computing them, and the stub keys its mask pattern on
# the exact mean.
PLATES = (7, 13, 19)


def manifest(uid, with_geometry):
    frames = []
    for at, slice_index in enumerate(MANIFEST_ORDER):
        entry = {
            "index": at + 1,
            "file": f"{at:04d}.raw",
            "sop_uid": f"{uid}.{at + 1}",
            "width": COLUMNS,
            "height": ROWS,
            "bits": 16,
            "photometric": "MONOCHROME2",
            "bytes": ROWS * COLUMNS * 2,
        }
        if with_geometry:
            entry["pixel_spacing"] = PIXEL_SPACING
            entry["slice_spacing"] = SLICE_SPACING
            entry["position"] = [10.0, 20.0, INSTANCE_POSITIONS[slice_index]]
            entry["orientation"] = ORIENTATION
        frames.append(entry)
    return {
        "protocol": {"name": "clinfer-abi", "version": 2},
        "clinfer_version": "0.3.5-beta",
        "profile_version": 1,
        "parameters": {},
        "study": {
            "uid": uid,
            "description": "DEMO SPLEEN",
            "modalities": ["CT"],
            "body_part": "ABDOMEN",
        },
        "frames": frames,
    }


def frames():
    """One little-endian uint16 frame per slice, distinct but not noise.

    Each slice is a flat plate at a value the stub recognises, and the three
    plates get three DISTINCT masks (`monai_bundle_stub.MARKER_COLUMNS`). A
    fixture whose slices looked alike would produce three identical masks,
    and a mask/frame mix-up would then be invisible to the roundtrip gate.
    The plate values are literal rather than derived: the fixture is the one
    place a producer's classification is pinned, so it states the numbers it
    writes instead of computing them.
    """
    plates = PLATES
    out = {}
    for slice_index in range(SLICES):
        samples = [plates[slice_index]] * (ROWS * COLUMNS)
        out[slice_index] = b"".join(sample.to_bytes(2, "little") for sample in samples)
    return out


def handoff(document, slices):
    """The `volume.raw` / `volume.json` pair for a geometry-bearing manifest.

    Returns `(raw_bytes, json_document)`. The array is `[z][rows][cols]` in
    f32 little-endian and the affine is RAS, which is what clinfer writes and
    what `read_handoff` expects.

    The order is derived from the positions, not from the manifest order: the
    fixture lists the middle slice first precisely so that a producer which
    trusted the file order would produce a different mask assignment than one
    which honoured `frames`.
    """
    frames = document["frames"]
    # One reference normal from the first frame's cosines - the fixture is
    # axial, so this is +z and the projection is the position's z.
    first = frames[0]
    orientation = first["orientation"]
    axis = [
        orientation[1] * orientation[5] - orientation[2] * orientation[4],
        orientation[2] * orientation[3] - orientation[0] * orientation[5],
        orientation[0] * orientation[4] - orientation[1] * orientation[3],
    ]
    length = sum(component * component for component in axis) ** 0.5
    axis = [component / length for component in axis]

    planned = sorted(
        frames, key=lambda frame: sum(a * p for a, p in zip(axis, frame["position"]))
    )
    steps = [
        sum(a * p for a, p in zip(axis, later["position"]))
        - sum(a * p for a, p in zip(axis, earlier["position"]))
        for earlier, later in zip(planned, planned[1:])
    ]
    spacing_z = sum(steps) / len(steps)

    rows = planned[0]["height"]
    columns = planned[0]["width"]
    # The slice index each manifest entry carries, so the samples follow the
    # SAME slice the manifest's position describes: `frames[at]` was written
    # from `MANIFEST_ORDER[at]` in `write()`.
    raw = bytearray()
    source_frames = []
    for position, frame in enumerate(planned):
        source_frames.append(frame["index"])
        at = document["frames"].index(frame)
        plate = PLATES[MANIFEST_ORDER[at]]
        for _ in range(rows * columns):
            raw += struct.pack("<f", float(plate))

    # LPS affine, then diag(-1,-1,1,1): column 0 the normal at the step,
    # column 1 the COLUMN cosine at spacing[0], column 2 the ROW cosine at
    # spacing[1], as PS3.3 C.7.6.2.1-1 lays them out.
    first_planned = planned[0]
    spacing = first_planned["pixel_spacing"]
    origin = first_planned["position"]
    lps = [
        [axis[0] * spacing_z, orientation[3] * spacing[0], orientation[0] * spacing[1], origin[0]],
        [axis[1] * spacing_z, orientation[4] * spacing[0], orientation[1] * spacing[1], origin[1]],
        [axis[2] * spacing_z, orientation[5] * spacing[0], orientation[2] * spacing[1], origin[2]],
        [0.0, 0.0, 0.0, 1.0],
    ]
    ras = [
        [-lps[row][column] if row < 2 else lps[row][column] for column in range(4)]
        for row in range(4)
    ]
    sidecar = {
        "shape": [len(planned), rows, columns],
        "affine_ras": [value for row in ras for value in row],
        "frames": source_frames,
        "grid": "source",
    }
    return bytes(raw), sidecar


def write(name, with_geometry, uid):
    root = FIXTURES / name
    (root / "frames").mkdir(parents=True, exist_ok=True)
    document = manifest(uid, with_geometry)
    for at, entry in enumerate(document["frames"]):
        slice_index = MANIFEST_ORDER[at]
        (root / "frames" / entry["file"]).write_bytes(frames()[slice_index])
    # `open()` rather than `Path.write_text(newline=...)`: `newline` is a 3.10
    # parameter, and the fixture builder has to run on the same interpreter
    # the daemon does. The explicit "\n" keeps the file LF on every platform,
    # which is what the committed fixture has.
    with open(root / "manifest.json", "w", encoding="utf-8", newline="\n") as out:
        out.write(json.dumps(document, indent=2) + "\n")
    print(f"wrote {root / 'manifest.json'}")

    # The handoff is only meaningful for a study that HAS geometry: a volume
    # cannot be assembled without it, and `study_no_geometry` exists to be
    # refused. Writing a handoff for it would delete the case under test.
    if with_geometry:
        raw, sidecar = handoff(document, document["frames"])
        (root / "volume.raw").write_bytes(raw)
        with open(root / "volume.json", "w", encoding="utf-8", newline="\n") as out:
            out.write(json.dumps(sidecar, indent=2) + "\n")
        print(f"wrote {root / 'volume.json'}")


if __name__ == "__main__":
    write("study_ok", True, "1.2.840.113857.2.1")
    write("study_no_geometry", False, "1.2.840.113857.2.2")