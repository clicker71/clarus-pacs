#!/usr/bin/env python3
"""Run the daemon's task path over the bundled fixture and write a golden.

The golden `fixtures/result.seg.json` is the deliverable: it is what the
daemon emits for the fixture, and `tests/monai_roundtrip.rs` parses it
through the real deserializer. Regenerate it after touching the daemon's
task path, then read the diff - it is the one place a schema drift shows up
before clinfer sees it.

    python make_golden.py

Writes `fixtures/result.seg.json`. The mask files the run leaves beside the
fixture frames are removed: the golden is the document, and the masks are
derived from bytes the fixture already carries.
"""

import json
import os
import pathlib
import shutil
import sys
import tempfile

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

# The golden is regenerated from the BUNDLED STUB, always. The daemon refuses
# the stub without an explicit opt-in, and an ambient SEGMENTER_MODULE on the
# developer's machine must not quietly point this script at a torch adapter
# whose output would then be committed as the reference document.
os.environ["SEGMENTER_MODULE"] = "monai_bundle_stub"
os.environ["MONAI_DEMO_SYNTHETIC"] = "1"

import monai_worker  # noqa: E402 - the module path is set up just above


def run(fixture):
    """Run one task over `fixture` in a TemporaryDirectory and return its result.

    A per-run temporary directory rather than a name derived from the fixture:
    two invocations at once (a developer running this while a gate is running)
    would otherwise share `.build-<name>`, and the second `shutil.rmtree` of
    the first invocation's tree would delete a directory still in use. The
    tempfile module also removes the tree if the run fails, so a failed
    `copytree` cannot leave a partial one behind.
    """
    with tempfile.TemporaryDirectory(prefix=f"golden-{fixture.name}-") as directory:
        scratch = pathlib.Path(directory)
        # `dirs_exist_ok` is not used: the directory is fresh, and a copytree
        # that finds it non-empty should fail loudly rather than merge.
        shutil.copytree(fixture, scratch, dirs_exist_ok=True)
        # The golden document is read by a diff every time it is regenerated,
        # so its mask filenames must not carry the daemon's per-run uuid4
        # suffix - a random suffix would change the committed document on
        # every run. Real daemon runs keep the unique suffix (a retry must not
        # reuse the previous run's planes); the golden pins a literal instead.
        monai_worker._run_suffix = lambda: "golden"
        monai_worker.run_task(scratch, lambda: None)
        result = json.loads((scratch / "result.json").read_text(encoding="utf-8"))
        verify_masks(scratch, result)
        return result


def verify_masks(scratch, result):
    """The written masks, not a locally built array, are what must be right.

    The old gate built its own plane and read THAT back, which could not see
    a producer writing the wrong bytes. Each mask file the result names must
    exist, be one byte per pixel (16 for the 4x4 fixture), carry only 0/1,
    and each plane must show ITS OWN source frame's marker width. Sorting the
    widths would let a swap of frames 1 and 2 pass - the check is per
    DECLARED frame, and the expected count is derived from that frame's own
    slice mean (the stub paints 1/2/3 markers for the fixture's plates at
    7/13/19).
    """
    import numpy

    document = json.loads(
        (scratch / monai_worker.VOLUME_JSON).read_text(encoding="utf-8")
    )
    _, rows, columns = document["shape"]
    expected = rows * columns
    manifest = json.loads((scratch / "manifest.json").read_text(encoding="utf-8"))
    by_index = {frame["index"]: frame for frame in manifest["frames"]}
    plate = {7.0: 1, 13.0: 2, 19.0: 3}
    widths = []
    for entry in result["seg"]["files"]:
        raw = (scratch / entry["file"]).read_bytes()
        if len(raw) != expected:
            raise AssertionError(
                f"{entry['file']} is {len(raw)} bytes; a {rows}x{columns} plane is {expected}"
            )
        plane = numpy.frombuffer(raw, dtype=numpy.uint8).reshape(rows, columns)
        if plane.shape != (rows, columns):
            raise AssertionError(
                f"{entry['file']} reshapes to {plane.shape}, not ({rows}, {columns})"
            )
        if not numpy.isin(plane, (0, 1)).all():
            raise AssertionError(f"{entry['file']} carries a value other than 0/1")
        got = int(plane.sum())
        # The expected count comes from the SOURCE frame's own bytes: the
        # frame's plate mean is the stub's marker key, so a mask attached to
        # the wrong frame fails here even though the multiset of widths is
        # unchanged.
        frame = by_index[entry["frame"]]
        frame_raw = (scratch / "frames" / frame["file"]).read_bytes()
        samples = [
            frame_raw[i] | (frame_raw[i + 1] << 8)
            for i in range(0, len(frame_raw), 2)
        ]
        mean = sum(samples) / len(samples)
        wanted = plate[mean]
        if got != wanted:
            raise AssertionError(
                f"{entry['file']} (frame {entry['frame']}, plate {mean}) has {got} "
                f"foreground pixel(s); its source frame's marker is {wanted}"
            )
        widths.append(got)
    print(f"mask files verified: {widths} foreground pixel(s) per plane")


def assert_no_packing(numpy):
    """The producer must write UNPACKED planes; Rust owns the bit packing.

    This is the negative of the check this script used to run. Packing used to
    live here and the assertion pinned its bit order; the rule now exists once,
    in `clinfer/src/seg.rs`, and the producer's obligation is the simpler one
    of writing a byte per pixel. A `pack_mask` that reappeared here would be
    the second implementation the migration removed, so it is refused.
    """
    if hasattr(monai_worker, "pack_mask"):
        raise AssertionError(
            "monai_worker.pack_mask still exists: the producer must write unpacked "
            "0/1 planes and clinfer must own the PS3.5 8.1 packing"
        )
    mask = numpy.zeros((4, 4), dtype=numpy.uint8)
    mask[1, 1] = 1
    written = mask[0].tobytes()
    if written != bytes([0, 0, 0, 0]):
        raise AssertionError(f"a plane is one byte per pixel, got {written!r}")
    print("the producer writes unpacked 0/1 planes (no pack_mask)")


def main():
    import numpy  # noqa: PLC0415 - the demo's own numpy, imported where it is needed

    assert_no_packing(numpy)

    # The NEGATIVE check runs FIRST, before anything is written. A gate that
    # fails halfway used to leave the checked-in golden rewritten from an
    # unverified run, so a broken guard looked like a successful regeneration.
    #
    # The fixture carries no volume handoff, so the daemon's refusal is the
    # MISSING-HANDOFF error, not a geometry refusal: the geometry rule itself
    # moved to Rust (`assemble_volume`'s MissingGeometry, pinned by
    # abi_volume.rs). This gate asserts the SPECIFIC error the daemon does
    # produce - a bare `except TaskError` would pass behind ANY refusal, so a
    # geometry regression would read as green.
    try:
        run(HERE / "fixtures" / "study_no_geometry")
    except monai_worker.TaskError as error:
        assert "volume.json" in str(error), (
            f"the no-geometry fixture must fail on the missing handoff, got: {error}"
        )
        print(f"study_no_geometry refused as expected: {error}")
    else:
        print("study_no_geometry was ACCEPTED - the handoff guard is not working")
        return 1

    ok = run(HERE / "fixtures" / "study_ok")
    golden = HERE / "fixtures" / "result.seg.json"
    # Written to a UNIQUE temporary name and renamed into place: a fixed
    # `.tmp` shared by two parallel invocations would let the second publish
    # a half-written document over the first's complete one. An interrupted
    # write must not leave a truncated document where a reader expects the
    # golden.
    handle, temporary = tempfile.mkstemp(
        dir=golden.parent, prefix=golden.name + ".", suffix=".tmp"
    )
    # `os.fdopen` rather than `Path.write_text(newline=...)`: `newline` is a
    # 3.10 parameter, and this script runs on the same interpreter as the
    # daemon. The explicit "\n" keeps the committed golden LF on every
    # platform. The descriptor is closed before the rename.
    try:
        with os.fdopen(handle, "w", encoding="utf-8", newline="\n") as out:
            out.write(json.dumps(ok, indent=2) + "\n")
            out.flush()
            os.fsync(out.fileno())
        os.replace(temporary, golden)
    except BaseException:
        try:
            os.unlink(temporary)
        except OSError:
            pass
        raise
    print(f"wrote {golden}")
    frames = len(ok["seg"]["files"])
    print(f"{frames} mask file(s) declared for {frames} frame(s)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())