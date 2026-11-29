"""Build the two demo manifests and their raw frames.

The fixtures are synthetic and small on purpose: what the roundtrip gate
proves is the SHAPE of the daemon's output, and a 4x4x3 volume does that as
well as a study does, without shipping patient data.

`study_ok` carries full Image Plane geometry on every frame - `position`,
`orientation` and `pixel_spacing` - written in the same shape and order
clinfer writes them (abi/README.md 3.1.1), and deliberately NOT in z order:
frame 1 is the middle slice, so the daemon's sort is exercised.

`study_no_geometry` is the same volume with those three keys removed, which
is what an instance that declared none of them produces. The daemon must
refuse it.

    python build_fixtures.py
"""

import json
import pathlib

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
    plates = (7, 13, 19)
    out = {}
    for slice_index in range(SLICES):
        samples = [plates[slice_index]] * (ROWS * COLUMNS)
        out[slice_index] = b"".join(sample.to_bytes(2, "little") for sample in samples)
    return out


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


if __name__ == "__main__":
    write("study_ok", True, "1.2.840.113857.2.1")
    write("study_no_geometry", False, "1.2.840.113857.2.2")
