#!/usr/bin/env python3
"""Mesh builder: the reference STL producer, and the seg/stl bridge.

Runs marching cubes over the stack of threshold masks and writes the
resulting surface as a binary STL. The point is not the mesh - it is the
BRIDGE: this script and `SEG-threshold.py` share one piece of mathematics
(`image > THRESHOLD`), and this script proves it by building the surface of
those same masks in 3-D. One runs the filter per frame and stores masks,
the other runs it per frame and stores the surface that bounds the
thresholded volume.

Run by hand from the work directory, which is also how clinfer runs it:

    python STL-mesh.py /path/to/workdir

See ../abi/README.md for the contract.

Dependencies: numpy and scikit-image only. The STL is written by hand
(~25 lines) rather than through a library, because the binary STL format is
trivial and a dependency for it would be a dependency for nothing.

Geometry: the mesh is written in millimetres, using the manifest's Pixel
Spacing (0028,0030) for the in-plane axes and the positions along the volume
normal for the slice axis, and the frames are sorted into ascending slice
order first. The origin is still the volume's own corner, so the mesh is
correctly SCALED and correctly ORDERED but not registered to the patient
coordinate system: a consumer that needs patient coordinates has to place it
with the study's own frame of reference, which the manifest carries as
position and orientation on every frame.
"""

import json
import os
import pathlib
import struct
import sys

import numpy as np
import params
from skimage import measure


def sign_extend(image, bits, signed, bits_stored=None):
    """Decode a signed sample at its STORED width, not the allocated word.

    PS3.5 8.1.1: Bits Stored (0028,0101) is the number of significant bits,
    and the bits above it are not significant (and may be dirty). A 12-bit
    signed sample of -1 stored as 0x0FFF reads as +4095 when the 16-bit word
    is decoded at the allocated width; sign-extending from the stored width's
    high bit recovers -1. The manifest publishes `bits_stored` for exactly
    this; an absent key means the full allocated width.
    """
    if not signed:
        return image
    stored = bits_stored if bits_stored is not None else bits
    if stored >= bits:
        return image
    sign = 1 << (stored - 1)
    mask = (1 << stored) - 1
    narrowed = np.asarray(image, dtype=np.int64) & mask
    return np.where((narrowed & sign) != 0, narrowed - (1 << stored), narrowed)

# The binarization threshold, in the frame's own units. Deliberately the
# same default as SEG-threshold.py: the bridge only means something if the
# two scripts threshold identically. The requester may override it, and the
# constant below is the default either way.
THRESHOLD = 128

# Stride: every STEP-th frame and every STEP-th pixel row/column. The
# reference site stack is 432 frames of 512x512; marching cubes over the
# full-resolution volume grinds for minutes, while STEP=2 quarter-frames
# the stack (1/2 along z, 1/4 per plane) and still resolves the organ
# surface.
STEP = 2

# The marching-cubes spacing is built from the manifest's Image Plane
# geometry, never from the stride: the pitch of a voxel is a property of the
# source study, and reporting a mesh at the stride's integer pitch claims a
# physical size the source never declared (PS3.3 C.7.6.2: Pixel Spacing
# (0028,0030) and Slice Thickness/Spacing define the voxel, not the reader).

# Marching-cubes level, in the same units as the thresholded volume. The
# volume is 0/1 after thresholding, so 0.5 is the midpoint between the two.
LEVEL = 0.5

# Two slices count as normal to the same axis when their Image Orientation
# (0020,0037) direction cosines agree to within this tolerance, per component.
# The bundled fixtures are exactly 0.0 apart; real studies carry float32
# rounding from the scanner's matrix, and re-serialisation moves the last
# digit of a DS value without meaning anything - an exact list comparison
# refused a stack that was one volume.
ORIENTATION_TOLERANCE_MM = 1e-4

# Largest distance, in millimetres, a slice centre may sit from the line fitted
# through the stack. Two orders below the finest clinical voxel (0.05 mm), so a
# genuine lateral shift is caught while DS rounding is not.
#
# 1e-3 rather than 1e-4 because the residual has TWO rounding sources, not one:
# each of the three position components is rounded independently to the DS
# precision (0.001 mm on the default Template TID), and the fitted step itself
# is a mean of rounded steps. A 0.3125 mm acquisition - z = 0, 0.313, 0.625,
# 0.938, 1.25 - resolved perpendicular to a normal of [0.8, -0.6, 0] leaves
# 0.00032 mm: three times the old bound on a stack that is perfectly sampled.
# A genuine sideways shift is nowhere near: 0.5 mm is 500x this tolerance.
LINE_TOLERANCE_MM = 1e-3

# Largest AXIAL distance, in millimetres, a slice centre may sit from the grid
# position `rank * slice_mm` the plan fit. The per-gap uniformity check bounds
# each step; this bounds the accumulated result, which is what a slow drift
# breaks: 0.996/1.004 mm gaps pass per-gap but leave the last of 1000 slices
# two millimetres off the grid.
#
# 2e-3 mm is twice the DS rounding of one coordinate (half a unit of the third
# decimal) because a position carries three rounded components and its
# projection onto the normal sums all three; it is still three orders below
# the two millimetres a drift produces.
AXIAL_TOLERANCE_MM = 2e-3

# Largest relative difference tolerated between the in-plane spacing of a
# sampled frame and the first frame's. The manifest reports what each instance
# declared, and one volume has one in-plane spacing (abi/README.md 3.1.1):
# inheriting the first frame's value for the rest would scale part of the mesh
# by a number the source never stated.
SPACING_TOLERANCE = 1e-6

# Largest relative deviation of a slice step from the mean step. Uniform
# sampling is the grid marching cubes interpolates on; a mean step over
# 0, 1, 2, 9, 10 mm would place every slice but the ends off its anatomy.
#
# 5e-3 rather than 1e-3 because the step is measured from POSITIONS rounded to
# three decimals: a 0.3125 mm acquisition rounds to z = 0, 0.313, 0.625, 0.938,
# 1.25, whose four steps are 0.313 and 0.312 against a mean of 0.3125 - a
# relative deviation of 1.6e-3 for a stack that is uniformly sampled. Half a
# unit in the last written decimal is the most DS rounding can cost, so 5e-3
# absorbs it with room for one more digit of rounding. A genuinely non-uniform
# stack is nowhere near: 0, 1, 2, 9, 10 deviates by 0.6, two orders of
# magnitude above this bound.
STEP_TOLERANCE = 5e-3

# Largest absolute deviation of a slice step, in millimetres, from DS rounding.
#
# The relative bound above alone rejects a FINE stack: a 0.0625 mm acquisition
# written to three decimals (0, 0.062, 0.125, 0.188, 0.250) has steps of 0.062
# and 0.063 against a mean of 0.0625, an error of 0.0005 mm - which is over
# the 5e-3 * 0.0625 = 0.0003125 mm the relative bound allows. Half a unit in
# the last written decimal is the most a rounded position can cost, and a step
# is the difference of two positions, so one full unit is the absolute
# allowance; the relative bound still governs a large-spacing stack.
STEP_ROUNDING_MM = 1e-3

# Decimation budget: the clustering grid has this many cells along the
# longest bounding-box axis. The raw marching-cubes surface of a torso is
# millions of triangles and no interactive viewer can draw that; 64 cells
# keeps the result around 100-200k triangles (a few CELLS^2 occupied
# vertices) while the organ silhouette stays intact.
DECIMATE_CELLS = 64


def geometry(manifest, step):
    """Voxel pitch in millimetres as (z, y, x), and the frames in slice order.

    The stack is ordered by the projection of Image Position (0020,0032) on
    the volume normal derived from Image Orientation (0020,0037), which is the
    same rule the MONAI worker applies. Manifest order is acquisition order and
    is NOT slice order: a study whose frames were written 10.5, 13.0, 8.0 mm
    down the normal would otherwise build a volume that folds back on itself,
    and marching cubes would emit a surface for a shape the patient does not
    have. Refusing an absent or inconsistent geometry is deliberate - a mesh
    placed on the wrong voxel is worse than no mesh (PS3.3 C.7.6.2 makes these
    attributes Type 1 for the Image Plane Module, so a study without them is
    not one this script can honestly mesh).
    """
    frames = manifest["frames"]
    first = frames[0]
    missing = [
        key
        for key in ("pixel_spacing", "position", "orientation")
        if key not in first
    ]
    if missing:
        raise SystemExit(
            f"frame {first.get('index', 1)} carries no {', '.join(missing)}: a "
            "volume cannot be built without the Image Plane attributes the "
            "source declared, and substituting a default would produce a mesh "
            "nobody can place."
        )

    # Rows then columns: Pixel Spacing (0028,0030) is row spacing first.
    row_mm, column_mm = (float(v) for v in first["pixel_spacing"])
    orientation = [float(v) for v in first["orientation"]]
    # The direction cosines are validated BEFORE the cross product, the same
    # rule the Rust assembler applies in check_plane (PS3.3 C.7.6.2.1.1:
    # "shall be orthogonal", "shall be normal"). A NaN component makes every
    # comparison false and would otherwise reach the normal as NaN; a sheared
    # or non-unit pair still has a well-defined normal, and normalising it
    # would hide a scaled or skewed mesh axis. The tolerance absorbs DS
    # rounding, which is all it is allowed to absorb.
    if not np.isfinite(orientation).all():
        raise SystemExit(
            "Image Orientation (0020,0037) is not finite: a NaN direction "
            "cosine would project every slice onto a NaN position."
        )
    row = np.asarray(orientation[0:3], dtype=np.float64)
    column = np.asarray(orientation[3:6], dtype=np.float64)
    row_length = float(np.sqrt((row * row).sum()))
    column_length = float(np.sqrt((column * column).sum()))
    if abs(row_length - 1.0) > ORIENTATION_TOLERANCE_MM:
        raise SystemExit(
            "Image Orientation (0020,0037) row is not unit length: a scaled "
            "axis would report the mesh at the wrong physical size."
        )
    if abs(column_length - 1.0) > ORIENTATION_TOLERANCE_MM:
        raise SystemExit(
            "Image Orientation (0020,0037) column is not unit length: a scaled "
            "axis would report the mesh at the wrong physical size."
        )
    if abs(float((row * column).sum())) > ORIENTATION_TOLERANCE_MM:
        raise SystemExit(
            "Image Orientation (0020,0037) row and column are not orthogonal: "
            "a sheared pair would scale the mesh axis."
        )
    normal = np.array(
        [
            orientation[1] * orientation[5] - orientation[2] * orientation[4],
            orientation[2] * orientation[3] - orientation[0] * orientation[5],
            orientation[0] * orientation[4] - orientation[1] * orientation[3],
        ],
        dtype=np.float64,
    )
    length = float(np.sqrt((normal * normal).sum()))
    if length == 0.0:
        raise SystemExit(
            "Image Orientation (0020,0037) is degenerate, so the study has no "
            "volume normal to order the frames along."
        )
    normal = normal / length
    # DS rounding is per coordinate (half a unit of the last written decimal),
    # so a normal off the axes turns it into a larger error after projection.
    # The step bound and the line bound below both scale with the normal's L1
    # norm - the same rule the Rust assembler applies to its axial-drift
    # check - or a uniformly sampled oblique stack that is merely rounded is
    # refused as non-uniform / off-axis.
    normal_scale = float(np.abs(normal).sum())

    ordered = []
    for frame in frames:
        if "position" not in frame or "orientation" not in frame:
            raise SystemExit(
                f"frame {frame.get('index', '?')} carries no position or "
                "orientation; the stack cannot be ordered."
            )
        if "pixel_spacing" not in frame:
            raise SystemExit(
                f"frame {frame.get('index', '?')} carries no pixel_spacing; one volume "
                "has one in-plane spacing and this frame does not declare it."
            )
        frame_orientation = [float(v) for v in frame["orientation"]]
        if not all(
            abs(a - b) <= ORIENTATION_TOLERANCE_MM
            for a, b in zip(frame_orientation, orientation)
        ):
            raise SystemExit(
                f"frame {frame.get('index', '?')} is not acquired in the same "
                "plane as the first frame, so the stack is not a volume."
            )
        frame_spacing = [float(v) for v in frame["pixel_spacing"]]
        if any(
            abs(a - b) > SPACING_TOLERANCE * max(abs(b), 1e-9)
            for a, b in zip(frame_spacing, (row_mm, column_mm))
        ):
            raise SystemExit(
                f"frame {frame.get('index', '?')} declares pixel_spacing "
                f"{frame_spacing}, the first frame declares {[row_mm, column_mm]}; "
                "one volume has one in-plane spacing, and inheriting the first "
                "frame's would scale this slice by a number the source never stated."
            )
        offset = float(np.dot(np.array(frame["position"], dtype=np.float64), normal))
        ordered.append((offset, frame))
    ordered.sort(key=lambda item: item[0])

    # A gap larger than half a slice is a hole in the stack, not a rounding
    # error: filling it silently would stretch the surface across missing
    # anatomy. Derived from the positions rather than Slice Spacing, because
    # the spacing tag may be absent while the positions are always present.
    for (low, _), (high, _) in zip(ordered, ordered[1:]):
        if high - low <= 0.0:
            raise SystemExit(
                "two frames share a position along the volume normal, so the "
                "stack has no thickness there."
            )

    if len(ordered) >= 2:
        steps = [b[0] - a[0] for a, b in zip(ordered, ordered[1:])]
        slice_mm = sum(steps) / len(steps)
        # Uniform sampling is what marching cubes interpolates on. A stack
        # whose steps differ is not that grid, and a mean step would place
        # every slice but the ends off its own anatomy - the same refusal the
        # MONAI worker makes, for the same reason.
        if any(
            abs(step - slice_mm)
            > max(STEP_TOLERANCE * slice_mm, STEP_ROUNDING_MM * normal_scale)
            for step in steps
        ):
            raise SystemExit(
                f"the slice spacing is not uniform "
                f"({min(steps):.4f}..{max(steps):.4f} mm); a mesh built on a "
                "mean step would move every slice off its own anatomy."
            )
        # Sorting by the projection onto the normal loses any SIDEWAYS shift:
        # a stack displaced in x or y keeps every projection, and the mesh
        # would be built as if the slices shared one axis. Each position must
        # therefore lie on the fitted line - the first position plus k steps
        # along the normal, within the same tolerance.
        #
        # Only the PERPENDICULAR part of the offset counts. The along-axis part
        # is the slice's own rank times the step, so a source that rounded z to
        # three decimals differs from the fitted step by half a micron while
        # the slice still sits exactly on the line; measuring all three
        # components would report that rounding as a sideways shift. The
        # step-uniformity check above is the axial gate. `normal` is already a
        # unit vector here.
        origin = np.array(ordered[0][1]["position"], dtype=np.float64)
        for rank, (_, frame) in enumerate(ordered):
            position = np.array(frame["position"], dtype=np.float64)
            expected = origin + rank * slice_mm * normal
            offset = position - expected
            # The AXIAL displacement, measured before the perpendicular part
            # is dropped. Per-gap uniformity cannot see cumulative drift: five
            # hundred gaps of 0.996 mm and five hundred of 1.004 mm each pass
            # the step check, yet the last slice lands at 498 mm against a
            # 500 mm grid and the surface is sheared by two millimetres over
            # the stack. Comparing each position with `rank * slice_mm`
            # catches that, because the deviation grows with the rank instead
            # of staying inside one gap. AXIAL_TOLERANCE_MM admits the DS
            # rounding of a single coordinate (half a unit of the last written
            # decimal) and nothing that accumulates.
            axial = float(np.dot(offset, normal))
            if abs(axial) > AXIAL_TOLERANCE_MM:
                raise SystemExit(
                    f"frame {frame.get('index', '?')} sits {axial:+.4f} mm off the "
                    f"grid position {rank * slice_mm:.4f} mm along the normal; the "
                    "stack drifts instead of sampling a regular grid, and meshing "
                    "it would place the surface off the anatomy it came from."
                )
            offset -= float(np.dot(offset, normal)) * normal
            residual = float(np.abs(offset).max())
            if residual > LINE_TOLERANCE_MM * normal_scale:
                raise SystemExit(
                    f"frame {frame.get('index', '?')} sits {residual:.3f} mm off "
                    "the volume normal; slices displaced sideways are not one "
                    "stack, and meshing them on the line would move voxels the "
                    "source did not move."
                )
    else:
        slice_mm = float(first.get("slice_spacing") or row_mm)

    selected = [frame for _, frame in ordered][::step]
    # Returned in array-axis order (slice, row, column): marching_cubes takes
    # one spacing per array axis, and the array is indexed [slice, row,
    # column]. The vertex triplet it returns is labelled (x, y, z) in that
    # same array-axis order, so the STL's x carries the slice pitch - the
    # mesh is written in the volume's index frame, as the A.85.1 note allows,
    # and a consumer that needs patient axes uses the study's orientation.
    return (slice_mm, row_mm, column_mm), selected


def read_volume(workdir, frames, threshold, step):
    """The study's frames as one 3-D array of booleans, in slice order."""
    planes = []
    for frame in frames:
        raw = (workdir / "frames" / frame["file"]).read_bytes()
        # PS3.3 C.7.6.3.1.2: PixelRepresentation=1 means the samples are
        # two's complement, so a signed frame read as unsigned turns air into
        # a value far above everything else. Sign-extend a signed NARROW
        # sample from its stored width's high bit (0x0FFF at 12 bits is -1).
        if frame["bits"] == 8:
            dtype = np.int8 if frame.get("signed") else np.uint8
        else:
            dtype = np.int16 if frame.get("signed") else np.uint16
        image = np.frombuffer(raw, dtype=dtype).reshape(
            frame["height"], frame["width"]
        )
        image = sign_extend(
            image, frame["bits"], frame.get("signed", False), frame.get("bits_stored")
        )
        # The same stride on the in-plane axes keeps the sampling uniform.
        planes.append((image > threshold)[::step, ::step])
    # Stacked in ascending slice order, which `geometry` established.
    return np.stack(planes)


def decimate(vertices, faces, cells):
    """Vertex clustering on a uniform grid: one vertex per occupied cell.

    Bounded by construction: with `cells` cells along the longest axis the
    output has at most a few cells^2 vertices (a surface, not a volume).
    The visible topology is preserved on the grid scale; the triangles the
    clustering collapses are sub-cell detail a viewer cannot resolve.
    """
    lo = vertices.min(axis=0)
    span = vertices.max(axis=0) - lo
    cell = span.max() / cells
    if cell == 0.0:
        cell = 1.0
    keys = np.floor((vertices - lo) / cell).astype(np.int64)
    _, inverse = np.unique(keys, axis=0, return_inverse=True)

    counts = np.bincount(inverse)
    sums = np.column_stack(
        [
            np.bincount(inverse, weights=vertices[:, axis])
            for axis in range(3)
        ]
    )
    clustered = sums / counts[:, None]

    remapped = inverse[faces]
    keep = (
        (remapped[:, 0] != remapped[:, 1])
        & (remapped[:, 1] != remapped[:, 2])
        & (remapped[:, 0] != remapped[:, 2])
    )
    return clustered, remapped[keep]


def write_binary_stl(path, vertices, faces):
    """Write a binary STL: 80-byte header, u32 count, 50 bytes per face.

    The 1989 specification, which is what A.85.1 encapsulates. Every field
    is little-endian; the header is free-form and left as zeroes rather
    than a comment, because some readers treat a header beginning with
    "solid" as ASCII STL and mis-parse the rest. Faces are packed through
    numpy rather than a per-face Python loop: the decimated mesh is small,
    but the undecimated path is what the loop made unbearable.
    """
    tris = vertices[faces].astype("<f4")
    u = tris[:, 1] - tris[:, 0]
    v = tris[:, 2] - tris[:, 0]
    normals = np.cross(u, v)
    # The facet normal, computed from the winding so the file is
    # self-consistent: a reader that trusts the normal and one that
    # recomputes it must agree.
    length = np.sqrt((normals * normals).sum(axis=1))
    length[length == 0.0] = 1.0
    normals = normals / length[:, None]

    dtype = np.dtype(
        [
            ("normal", "<f4", (3,)),
            ("v1", "<f4", (3,)),
            ("v2", "<f4", (3,)),
            ("v3", "<f4", (3,)),
            ("attr", "<u2"),
        ]
    )
    records = np.empty(len(faces), dtype=dtype)
    records["normal"] = normals
    records["v1"] = tris[:, 0]
    records["v2"] = tris[:, 1]
    records["v3"] = tris[:, 2]
    # Attribute byte count: unused, and zero is what every writer emits.
    records["attr"] = 0

    buf = bytearray(80)
    buf += struct.pack("<I", len(faces))
    buf += records.tobytes()
    path.write_bytes(bytes(buf))
    return len(faces)


def process_batch(workdir):
    workdir = pathlib.Path(workdir)
    manifest = json.loads((workdir / "manifest.json").read_text())

    threshold = params.number(manifest, "THRESHOLD", THRESHOLD)
    step = params.count(manifest, "STEP", STEP)
    if step < 1:
        # A stride of zero would slice the stack to nothing; one is the
        # identity stride and the only value below the default that still
        # describes a volume.
        step = 1
    level = params.number(manifest, "LEVEL", LEVEL)
    cells = params.count(manifest, "DECIMATE_CELLS", DECIMATE_CELLS)
    if cells < 2:
        # Vertex clustering needs at least two cells along an axis to have a
        # grid at all, so a smaller request falls back to the default rather
        # than collapsing the mesh.
        cells = DECIMATE_CELLS
    # The spacing comes from the manifest's geometry and the stride, never
    # from the stride alone: STEP=2 asks marching cubes to skip every second
    # voxel, so the surviving pitch is twice the source pitch. Holding a
    # uniform (step, step, step) reported a 2 mm cube for a study whose real
    # voxel was 0.8 x 0.8 x 2.5 mm.
    spacing, frames = geometry(manifest, step)
    spacing = (
        spacing[0] * step,
        spacing[1] * step,
        spacing[2] * step,
    )

    volume = read_volume(workdir, frames, threshold, step)
    # A volume too thin for marching cubes, or one whose values all sit on one
    # side of the threshold, has no surface to extract: the call below raises a
    # bare traceback that says nothing about which of the two happened. Both are
    # legitimate outcomes of the rule (a mask with no object in it), so they are
    # reported as a diagnosis instead of a crash.
    if volume.size == 0 or min(volume.shape) < 2:
        raise SystemExit(
            f"volume is {volume.shape}, but marching cubes needs at least 2 "
            f"voxels on each axis to form a cell. Nothing to extract at "
            f"threshold {threshold}."
        )
    low, high = float(volume.min()), float(volume.max())
    # The volume is already binarized (0/1) by the threshold rule above, so the
    # level being crossed is LEVEL, not THRESHOLD: a mask with no object in it
    # is all zeros and never reaches it.
    if not (low <= level <= high):
        raise SystemExit(
            f"the volume spans [{low}, {high}] and never crosses the "
            f"marching-cubes level {level}, so there is no surface to "
            f"extract. The threshold ({threshold}) and the shape are the two "
            "things to check."
        )
    # Negative coordinates are normal and expected: the mesh is written in
    # the volume's own index space, and A.85.1.4.1 Note says medical meshes
    # routinely carry them.
    vertices, faces, _, _ = measure.marching_cubes(
        volume.astype(np.float32), level=level, spacing=spacing
    )
    # The raw marching-cubes surface is beyond what a viewer can draw;
    # cluster it to the decimation budget before writing.
    vertices, faces = decimate(vertices, faces, cells)
    write_binary_stl(workdir / "mesh.stl", vertices, faces)

    return {
        "protocol": {"name": "clinfer-abi", "version": 2},
        "producer": {
            "script": "STL-mesh.py",
            "script_version": "1.0.0",
            "model": "marching-cubes",
            "model_version": f"t{threshold}s{step}c{cells}",
        },
        "stl": {"file": "mesh.stl"},
    }


def main(workdir):
    result = process_batch(workdir)
    workdir = pathlib.Path(workdir)
    # Written under a temporary name and moved into place: a reader then sees
    # either no result.json or a complete one. os.replace rather than
    # Path.rename, because rename refuses to overwrite an existing target on
    # Windows and a second run of the same work directory has to work.
    tmp = workdir / "result.json.tmp"
    tmp.write_text(json.dumps(result, indent=2))
    os.replace(tmp, workdir / "result.json")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <workdir>", file=sys.stderr)
        raise SystemExit(2)
    main(sys.argv[1])
