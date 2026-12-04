#!/usr/bin/env python3
# pyright: reportAttributeAccessIssue=false, reportCallIssue=false
"""TotalSegmentator -> result.json with an rtstruct block, one run.

Runs the `craniofacial_structures` task once over the workdir's CT stack and
emits an `rtstruct` block of traced organ contours, in pixel coordinates.

The contours come from ONE inference pass: the multilabel volume
TotalSegmentator returns is already back on the input grid (its own nnunet.py
resamples the prediction back and checks the shape and affine are identical to
the input), so every contour is traced on an array that sits on the frames the
structure set references.

The `seg` block was DROPPED after the 24.09 Weasis rendering finding: the SEG
object was conformant and geometrically correct, yet Weasis v4.7.2 drew it as
broken lines, and an independently built reference object rendered identically
- so the rendering defect is viewer-side and no conformant encoder change can
fix it. The seg machinery stays in clinfer and in `SEG-DX-chest.py` for the DX
chest-seg model; this producer emits the rtstruct block alone.

DISCLAIMER: no clinical claim is made or implied. TotalSegmentator is a
research tool; clinfer is transport, not a diagnostic device. Read the
tool's own documentation and licence before any use beyond a demonstration.

LICENCE / ATTRIBUTION: TotalSegmentator is Apache-2.0 (wasserth/TotalSegmentator,
LICENSE and setup.py). The `craniofacial_structures` task is in the openly
available set - it is NOT one of the commercial models the tool restricts.
WEIGHTS ARE NOT SHIPPED by this repository: the site downloads them, or
copies a pre-populated ~/.totalsegmentator onto an offline machine.

Site setup (see ../abi/README.md), in this order:

    1. A site-managed venv with TotalSegmentator installed into it.
    2. Pre-download the weights ONCE, OUTSIDE a timed run:

           /opt/site/venv/bin/python -m totalsegmentator.bin.totalseg_download_weights

       or one manual run of this script. The first run DOWNLOADS the
       ~2 GB of weights, which alone can exceed a model's timeout and
       would cancel the workitem for a reason that has nothing to do
       with the study.
    3. Only then enable the rule that routes to this producer.

Usage: python RTSTRUCT-CT-totalseg.py <workdir>

See ../abi/README.md for the contract.

WHAT CAN GO WRONG, AND WHAT TO DO ABOUT IT
------------------------------------------

1. NOT CT. TotalSegmentator's models are CT models: their input is
   Hounsfield units. On MR the intensities are meaningless and the masks
   would be confidently wrong, so this script REFUSES a study whose
   modalities do not include CT rather than produce one. The workitem is
   cancelled with that reason in clinfer's log.

2. THE WORKDIR HAS NO VOLUME HANDOFF. clinfer assembles the model-ready
   volume - rescaled, ordered and placed by its RAS affine - and writes it
   as `volume.json` + `volume.raw`. When either file is missing or
   inconsistent this script STOPS rather than falling back to the source
   frames: the geometry and the Modality LUT now live in clinfer, and
   re-reading the frames here would be a second copy of rules that must
   exist once.

3. SLICE GAP. A sparse stack (the demo keeps every 12th slice) is fed as
   it is, with its real z spacing. TotalSegmentator handles anisotropy
   itself. No intermediate slice is invented: the masks come back on the
   frames that were sent, and the structure set references only those.

4. SIGNEDNESS AND RESCALE. clinfer applies the instance's (0028,0103)
   signedness and the Modality LUT (PS3.3 C.11.1) before writing the
   handoff, so the volume is already in modality units (HU for CT). This
   script never sees stored samples.

5. TIMING. The task runs at 0.5 mm and REFUSES `--fast`, so there is no
   faster mode. Budget minutes, not seconds; the demo config uses
   timeout_secs = 1800. See the README for what the weights download
   costs on a cold machine.

6. EMPTY ORGANS. A slice with no `mandible` in it has no mandible
   contour, which is normal. An organ that is empty on EVERY frame is
   dropped from `rois` rather than emitted as an empty ROI, and if all
   the organs are empty the `rtstruct` block is omitted entirely - a
   structure set with no ROIs is not a result and the schema refuses it.

7. RADIUS OF THE ORGANS. Only three classes are declared (see ORGANS),
   although the task predicts seven. Declaring three of seven costs
   nothing at inference (nnU-Net computes every channel in one pass) and
   keeps the segmentation at three segments. The ids come from the run
   report, never from a hard-coded table, so a release that renumbers
   the classes does not silently relabel an organ.
"""

import json
import os
import pathlib
import subprocess
import sys

import params

# --- site-editable constants ---------------------------------------------

# The task this site runs. craniofacial_structures is the jaw-relevant model
# in TotalSegmentator's openly available set (mandible, teeth_lower, skull,
# head, sinus_maxillary, sinus_frontal, teeth_upper); there is no maxilla
# class in it. Switching tasks is a site decision - edit this constant and
# the ORGANS table together.
TASK = "craniofacial_structures"

# Where the device comes from. CPU is the default because the demo stand is
# a CPU box and a silently-chosen CUDA device is how a run fails on a
# machine that has no GPU.
DEVICE_ENV = "TOTALSEG_DEVICE"
DEVICE_DEFAULT = "cpu"

# TotalSegmentator exit codes, from its AGENTS.md: 0 ok, 1 runtime error,
# 2 argument error. The script reports which one it got rather than a bare
# "failed".
EXIT_OK = 0

# The organs this site declares. `class_name` is matched against the run
# report's classes map (index -> name), so an id is never hard-coded here.
# A site with its own vocabulary edits this table in its own copy - that is
# what it is here for.
#
# Since the 24.09 seg drop the producer emits an rtstruct block only, so a
# row carries what an RT ROI needs: the label, the class name, a description
# and the RGB for ROI Display Color (3006,002A). The SEG-only fields - the
# SRT type code and the CIELab colour - are gone with the block that read
# them; the table's shape is the ABI's rtstruct half and nothing else.
ORGANS = [
    {
        "label": "MANDIBLE",
        "class_name": "mandible",
        "description": "mandible, TotalSegmentator craniofacial_structures",
        "rgb": [255, 170, 60],
    },
    {
        "label": "TEETH_LOWER",
        "class_name": "teeth_lower",
        "description": "lower teeth, TotalSegmentator craniofacial_structures",
        "rgb": [120, 255, 170],
    },
    {
        "label": "TEETH_UPPER",
        "class_name": "teeth_upper",
        "description": "upper teeth, TotalSegmentator craniofacial_structures",
        "rgb": [140, 160, 255],
    },
]

# HOW TO ADD AN ORGAN - copy one of these blocks above (uncommented) into
# the ORGANS list. The task predicts seven classes in one pass, so adding
# a row costs nothing at inference:
#
#   {
#       "label": "SKULL",
#       "class_name": "skull",
#       "description": "skull, TotalSegmentator craniofacial_structures",
#       "rgb": [200, 200, 200],
#   },
#   {
#       "label": "HEAD",
#       "class_name": "head",
#       "description": "head, TotalSegmentator craniofacial_structures",
#       "rgb": [90, 220, 120],
#   },
#   {
#       "label": "SINUS_MAXILLARY",
#       "class_name": "sinus_maxillary",
#       "description": "maxillary sinus, TotalSegmentator craniofacial_structures",
#       "rgb": [255, 120, 120],
#   },
#
# There are NO accuracy knobs: the task runs on its trained 0.5 mm weights
# and refuses --fast, so every run is already at the tool's best quality.
# The only tunables are WHICH organs land in the structure set (this table)
# and WHERE the model runs (TOTALSEG_DEVICE=cpu|cuda).

# Polygon discipline, copied from RTSTRUCT-contours.py because it is the
# same problem: drop dust, keep the biggest components, and keep every
# polygon inside the byte ceiling of the DICOM element it becomes.
MIN_AREA_PX = 100
MAX_COMPONENTS = 24

# ContourData is a DS element and a DS element's length field is 16 bits
# (PS3.5 7.1.2 and Table 7.1-2 - the 16-bit length table, which is where DS
# lives), so ONE polygon's encoded text may not exceed 65534 bytes. clinfer
# writes three text values per point (patient x, y, z in millimetres), so
# the ceiling is on BYTES, not on points: on the live CT this was measured
# against a point cost about 17.7 bytes, and 2000 points is a margin under
# 65534 / 17.7. clinfer's encoder REFUSES an over-long contour rather than
# truncating it, so a polygon kept under this budget is what makes the
# whole chain succeed instead of cancelling. Raise it in your own copy
# only with that arithmetic in mind.
MAX_POINTS = 2000

# The engine submodule TotalSegmentator exposes for its CLI.
ENGINE = "totalsegmentator.bin.TotalSegmentator"


def manifest_of(workdir):
    """The workdir's parsed manifest.json."""
    return json.loads((workdir / "manifest.json").read_text())


def read_manifest(workdir, task):
    """The workdir manifest, with the study checked to be one this model can read."""
    manifest = manifest_of(workdir)
    modalities = manifest.get("study", {}).get("modalities") or []
    if "CT" not in modalities:
        raise SystemExit(
            f"this study is not CT (modalities: {', '.join(modalities) or 'none'}).\n"
            f"{task} is a CT model: it reads Hounsfield units, and on another "
            "modality its output would be confidently wrong. Route this study "
            "to a producer for its own modality, or narrow the rule's "
            "`modality` key."
        )
    return manifest


def read_handoff(workdir, numpy):
    """Read `volume.json` and `volume.raw` into `(volume, affine, frames)`.

    The volume arrives assembled by clinfer: rescaled to modality units,
    ordered by position and placed by its RAS affine. This script no longer
    reads the source frames or works out geometry, so each of those rules has
    one implementation and it is not this file.

    `frames[k]` is the SOURCE frame index the z rank `k` belongs to. A traced
    contour is indexed by z RANK and the structure set by SOURCE frame, and
    this is the one mapping between them.
    """
    path = workdir / "volume.json"
    try:
        document = json.loads(path.read_text(encoding="utf-8"))
    except OSError as error:
        raise SystemExit(f"{path} cannot be read: {error}") from None
    except ValueError as error:
        raise SystemExit(f"{path} is not JSON: {error}") from None
    if not isinstance(document, dict):
        raise SystemExit(f"{path} is not a JSON object")

    grid = document.get("grid")
    if grid != "source":
        raise SystemExit(
            f"{path} declares grid {grid!r}; this producer traces the SOURCE "
            "grid only, and a volume on any other grid is one it would have to "
            "resample before its contours fit"
        )

    shape = document.get("shape")
    if (
        not isinstance(shape, list)
        or len(shape) != 3
        or not all(type(axis) is int and axis > 0 for axis in shape)
    ):
        raise SystemExit(f"{path} carries no usable shape, found {shape!r}")
    z, rows, columns = shape

    frames = document.get("frames")
    if not isinstance(frames, list) or len(frames) != z:
        raise SystemExit(
            f"{path} declares {z} z ranks but "
            f"{len(frames) if isinstance(frames, list) else 'no'} source frames; "
            "one frame per rank is what attaches a contour to its image"
        )
    if not all(type(index) is int and index > 0 for index in frames):
        raise SystemExit(f"{path} carries a frame index that is not a frame number")
    # `frames[k]` maps z rank k to a SOURCE frame, and every source frame is
    # one image; a repeat means one image claimed twice and one image lost.
    # The Rust writer emits the ordered source indices, so the only legal
    # shape is a permutation of 1..=z.
    if sorted(frames) != list(range(1, z + 1)):
        raise SystemExit(
            f"{path} maps {z} z ranks to source frames {frames!r}; the map "
            "must be a permutation of the source frame numbers (1..=z)"
        )

    values = document.get("affine_ras")
    if not isinstance(values, list) or len(values) != 16:
        raise SystemExit(
            f"{path} carries {len(values) if isinstance(values, list) else 'no'} "
            "affine components; a 4x4 has sixteen"
        )
    # The Rust writer spells a non-finite component as JSON `null`; reading
    # it as a float here raises TypeError deep inside the reshape instead of
    # naming the volume. A finite number per component is the whole point of
    # the affine, so the document is refused before any conversion.
    if not all(
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and numpy.isfinite(value)
        for value in values
    ):
        raise SystemExit(
            f"{path} carries a non-finite or non-numeric affine component; "
            "a 4x4 of finite numbers is what places the volume"
        )
    affine = numpy.asarray(values, dtype=numpy.float64).reshape(4, 4)

    raw_path = workdir / "volume.raw"
    # The expected length is known from the shape BEFORE the file is read: a
    # stale volume.raw for a different run could be arbitrarily large, and
    # reading it whole first wastes that read and the memory. Size the file
    # and refuse a mismatch without loading the bytes.
    expected = z * rows * columns * 4
    try:
        size = raw_path.stat().st_size
    except OSError as error:
        raise SystemExit(f"{raw_path} cannot be read: {error}") from None
    if size != expected:
        raise SystemExit(
            f"{raw_path} is {size} bytes, {shape} of float32 is {expected}; "
            "the volume was written for a different run"
        )
    try:
        raw = raw_path.read_bytes()
    except OSError as error:
        raise SystemExit(f"{raw_path} cannot be read: {error}") from None
    # little-endian is the format's own statement, not the host's: a producer
    # on a big-endian machine must read the file the same way it was written.
    volume = numpy.frombuffer(raw, dtype="<f4").reshape(z, rows, columns)
    return volume, affine, frames


def check_handoff_against_manifest(manifest, volume):
    """The handoff must describe the frames the manifest declares.

    Two documents describe the run - the manifest (source frames) and the
    handoff (the assembled volume) - and the engine consumes the handoff
    while the structure set references the manifest's frames. A shape or a
    frame count that does not match means one of them is stale, and the
    contours would be traced on a grid the result does not reference. Only
    the COUNT and the in-plane extent are compared; a valid non-identity
    frame map (a permutation) stays legal.
    """
    manifest_frames = manifest.get("frames")
    if not isinstance(manifest_frames, list):
        raise SystemExit("manifest.json carries no frames")
    z, rows, columns = volume.shape
    if len(manifest_frames) != z:
        raise SystemExit(
            f"the handoff declares {z} z ranks but the manifest has "
            f"{len(manifest_frames)} frames; one volume per manifest"
        )
    for frame in manifest_frames:
        if not isinstance(frame, dict):
            raise SystemExit("manifest.json frames are not objects")
        if frame.get("height") != rows or frame.get("width") != columns:
            raise SystemExit(
                f"manifest frame {frame.get('index')} is {frame.get('width')}x"
                f"{frame.get('height')} but the handoff is {columns}x{rows}; "
                "the volume was assembled for a different run"
            )


def run_engine(run_dir, nifti, task):
    """One TotalSegmentator pass. Returns its output path and run report.

    `--ml` asks for ONE multilabel file rather than one file per class.
    `--fast` is deliberately absent: this task refuses it (its config
    declares disallow_fast), so passing it would be an argument error rather
    than a faster run.

    The child is given THIS SCRIPT'S OWN DIRECTORY on its import path. `-m`
    puts the child's working directory on `sys.path`, not the directory of
    whoever invoked it, so without this a site that keeps the producer and
    its modules side by side would get "No module named totalsegmentator" and
    a cancelled workitem - and a site whose modules live in its venv would
    never notice, which is the worst kind of difference between two
    installations.
    """
    output = run_dir / "seg.nii.gz"
    report = run_dir / "run_report.json"
    device = os.environ.get(DEVICE_ENV) or DEVICE_DEFAULT
    argv = [
        sys.executable,
        "-m",
        ENGINE,
        "-i",
        str(nifti),
        "-o",
        str(output),
        "-ta",
        task,
        "--ml",
        "-d",
        device,
        "--quiet",
        "--report",
        str(report),
    ]
    child_env = dict(os.environ)
    here = str(pathlib.Path(__file__).resolve().parent)
    existing = child_env.get("PYTHONPATH")
    child_env["PYTHONPATH"] = here if not existing else os.pathsep.join([here, existing])
    completed = subprocess.run(argv, cwd=str(run_dir), env=child_env, check=False)
    if completed.returncode != EXIT_OK:
        raise SystemExit(
            f"TotalSegmentator exited {completed.returncode} "
            f"({'runtime error' if completed.returncode == 1 else 'argument error'}).\n"
            f"Its run report is {report} and its output directory is {run_dir}.\n"
            f"The command was: {' '.join(argv)}"
        )
    if not report.is_file():
        raise SystemExit(
            f"TotalSegmentator wrote no run report at {report}, so the "
            "organ ids cannot be resolved from it. Older releases may not "
            "support --report; upgrade the tool rather than hard-coding ids."
        )
    return output, json.loads(report.read_text())


def resolve_organs(run_report, task):
    """The site's ORGANS table with each entry's class id resolved.

    The ids come from the run report's own `classes` map (index -> name),
    never from a table in this file: a release that renumbers the classes
    would otherwise silently relabel every mask, and a mandible drawn as a
    sinus looks like a result.

    A declared organ that the task does not carry is a HARD STOP rather than
    a skip. Dropping it would produce a segmentation with one segment fewer
    than the site declared, and a reader counting segments against the
    configuration would find a result that looks complete and is not - the
    same failure mode as an invented affine. The remedy is to fix the
    ORGANS/TASK pair, which the message says.
    """
    classes = run_report.get("classes") or {}
    by_name = {}
    for index, name in classes.items():
        by_name[str(name).strip().lower()] = int(index)

    resolved = []
    for organ in ORGANS:
        class_id = by_name.get(organ["class_name"].lower())
        if class_id is None:
            raise SystemExit(
                f"the run report for task '{task}' has no class "
                f"'{organ['class_name']}' (it has: "
                f"{', '.join(sorted(by_name))}).\n"
                f"{organ['label']} is declared in this script's ORGANS table, "
                "so the TASK constant and that table disagree. Fix one of "
                "them: a segmentation missing a declared organ looks complete "
                "and is not."
            )
        resolved.append({**organ, "class_id": class_id})
    return resolved


def contours_of(mask, limits):
    """Outer contours of one organ's mask, decimated, as [column, row] pairs."""
    import cv2

    found, _hierarchy = cv2.findContours(mask, cv2.RETR_EXTERNAL, cv2.CHAIN_APPROX_NONE)
    if not found:
        return []
    found = sorted(found, key=cv2.contourArea, reverse=True)[: limits["max_components"]]
    polygons = []
    for contour in found:
        if cv2.contourArea(contour) < limits["min_area_px"]:
            continue
        points = contour.reshape(-1, 2).tolist()  # (x=column, y=row) from OpenCV
        if len(points) < 3:
            continue
        if len(points) > limits["max_points"]:
            # Decimation, not a drop: the polygon keeps its shape and its
            # first point, and only its resolution changes. Ceiling division
            # so the kept count is always AT OR BELOW max_points - a float
            # step could land one point over and put the polygon back over
            # the 65534-byte ceiling the encoder enforces.
            step = -(-len(points) // limits["max_points"])  # ceiling division
            points = points[::step]
        # ABI points are [column, row], which is EXACTLY what OpenCV hands
        # over: findContours returns (x, y) and x is the column index, y the
        # row index. So the pair is emitted AS-IS - renaming the elements
        # (for (row, col) in points) and re-emitting them swapped is the bug
        # the 24.09 Weasis run found: every contour landed transposed on the
        # anatomy because x and y had been exchanged. The values stay
        # INTEGERS: clinfer multiplies them by the pixel spacing, which this
        # script never sees, so the precision of the millimetre value is
        # clinfer's to decide.
        polygons.append([[int(point[0]), int(point[1])] for point in points])
    return polygons


def build(workdir):
    """The whole producer: one inference pass, one rtstruct block."""
    import numpy as np

    workdir = pathlib.Path(workdir)
    # The task names the model to run and the limits are the encoder's
    # polygon budget; the requester tunes both, and each read falls back to
    # the site constant above.
    task = params.text(manifest_of(workdir), "TASK", TASK)
    manifest = read_manifest(workdir, task)
    limits = {
        "min_area_px": params.number(manifest, "MIN_AREA_PX", MIN_AREA_PX),
        "max_components": params.count(manifest, "MAX_COMPONENTS", MAX_COMPONENTS),
        "max_points": params.count(manifest, "MAX_POINTS", MAX_POINTS),
    }
    for key in ("max_components", "max_points"):
        # Both are slice lengths and divisors: zero would drop every contour
        # or divide by zero, so an unusable request keeps the default.
        if limits[key] < 1:
            limits[key] = {
                "max_components": MAX_COMPONENTS,
                "max_points": MAX_POINTS,
            }[key]

    # The volume arrives assembled: rescaled, ordered and placed. This
    # producer no longer reads the source frames or builds an affine, so it
    # cannot disagree with clinfer about the slice order, the spacing or the
    # rescale - there is one implementation of each and it is not this file.
    volume, affine, source_frames = read_handoff(workdir, np)
    # The engine is only run after the handoff is known to describe the
    # manifest's frames: a mismatched shape is a stale workdir, and running
    # the model on it would waste the inference and trace contours on the
    # wrong grid.
    check_handoff_against_manifest(manifest, volume)

    # One subdirectory of the workdir per engine run, so the nifti and the
    # tool's report sit beside the result rather than in the frames'
    # listing - an operator reproducing this by hand needs to see which
    # files were the tool's.
    run_dir = workdir / "totalseg"
    run_dir.mkdir(exist_ok=True)

    import nibabel as nib

    nifti = run_dir / "ct.nii.gz"
    # The handoff array is [z][row][col] and its affine maps a
    # (slice, row, col) index to a RAS point, so the pair is handed to the
    # engine as-is: nibabel maps an array index through the affine, and the
    # engine reorients to its own training grid and resamples the prediction
    # back onto this input grid. Reorienting here would be this script
    # re-implementing a transform the engine owns.
    image = nib.Nifti1Image(volume.astype(np.float64), affine)
    image.header.set_slope_inter(1, 0)
    image.header.set_xyzt_units(2)  # millimetres for xyz
    nib.save(image, str(nifti))

    output, run_report = run_engine(run_dir, nifti, task)
    predicted = np.asanyarray(nib.load(str(output)).dataobj)

    # The tool guarantees the output is back on the input grid
    # (its nnunet.py resamples the prediction back and then checks the
    # shape and affine are identical). A cheap assert keeps a future
    # release honest: a mismatched grid here would silently misalign every
    # contour against the frames the structure set references.
    if predicted.shape != volume.shape:
        raise SystemExit(
            f"TotalSegmentator returned {predicted.shape} for a "
            f"{volume.shape} input ({run_dir / 'run_report.json'} describes "
            "the run). The ABI needs masks on the source grid; a resampling "
            "step here would be this script inventing geometry."
        )

    organs = resolve_organs(run_report, task)

    # TotalSegmentator's own version, for the producer block: a result that
    # does not say which model produced it cannot be reproduced.
    model_version = str(
        run_report.get("totalsegmentator_version")
        or run_report.get("version")
        or "unknown"
    )

    contours = {organ["label"]: [] for organ in organs}
    for rank, frame_index in enumerate(source_frames):
        for organ in organs:
            mask = (predicted[rank] == organ["class_id"]).astype(np.uint8)
            for polygon in contours_of(mask, limits):
                contours[organ["label"]].append(
                    {"frame": frame_index, "points": polygon}
                )

    # The result carries an rtstruct block ONLY. The seg half was dropped
    # after the 24.09 Weasis rendering finding: the SEG object was
    # conformant and geometrically correct (frame-by-frame agreement with an
    # independently built reference mask was 1.000), yet Weasis v4.7.2 drew
    # it as broken lines - and the manual reference object, built by a
    # DIFFERENT builder, rendered identically. That places the rendering
    # defect on the viewer side, so no change to a conformant encoder can
    # fix it; emitting an object the one target viewer cannot read is work
    # spent for nothing. The seg machinery - seg.rs, the Seg schema,
    # store_segmentation and SEG-DX-chest.py - is untouched and stays for the
    # DX chest-seg model.
    result = {
        "protocol": {"name": "clinfer-abi", "version": 2},
        "producer": {
            "script": "RTSTRUCT-CT-totalseg.py",
            "script_version": "1.0.1",
            "model": "TotalSegmentator",
            "model_version": model_version,
        },
    }

    rois = [
        {
            "name": organ["label"],
            "color": organ["rgb"],
            "interpreted_type": "ORGAN",
            "generation_algorithm": "AUTOMATIC",
            "description": organ["description"],
            "contours": contours[organ["label"]],
        }
        for organ in organs
        if contours[organ["label"]]
    ]
    if rois:
        result["rtstruct"] = {
            "label": "TOTALSEG",
            "name": f"TotalSegmentator {task}",
            "rois": rois,
        }
    return result


def main(workdir):
    result = build(workdir)
    workdir = pathlib.Path(workdir)
    tmp = workdir / "result.json.tmp"
    tmp.write_text(json.dumps(result, indent=2))
    tmp.rename(workdir / "result.json")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <workdir>", file=sys.stderr)
        raise SystemExit(2)
    main(sys.argv[1])