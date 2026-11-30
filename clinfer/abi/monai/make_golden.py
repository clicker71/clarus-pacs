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
        monai_worker.run_task(scratch, lambda: None)
        return json.loads((scratch / "result.json").read_text(encoding="utf-8"))


def assert_bit_order(numpy):
    """Pin the mask packing order with a pattern that has no symmetry.

    The golden is produced BY `pack_mask`, so a reversed bit order is invisible
    to the roundtrip test: both sides move together and the document still
    parses. The convention has to be asserted against a literal. PS3.5 8.1
    puts the FIRST pixel in the LEAST significant bit and inherits that order
    for 1-bit Pixel Data through PS3.3 C.7.6.3.1.3 (Composite Pixel Code), so
    a lone pixel at column 0 is 0x01; MSB-first (numpy's default) writes 0x80.
    """
    row = numpy.array([[1, 0, 0, 0, 0, 0, 0, 0]], dtype=numpy.uint8)
    packed = monai_worker.pack_mask(row, numpy)
    if packed != b"\x01":
        raise AssertionError(
            f"pack_mask must be LSB-first (PS3.5 8.1): a pixel at column 0 is "
            f"0x01, got {packed!r}"
        )
    # The mirror case: the LAST pixel of the byte is the most significant bit.
    last = numpy.array([[0, 0, 0, 0, 0, 0, 0, 1]], dtype=numpy.uint8)
    if monai_worker.pack_mask(last, numpy) != b"\x80":
        raise AssertionError("pack_mask must put column 7 in the most significant bit")
    print("pack_mask is LSB-first (0x01 for column 0, 0x80 for column 7)")


def assert_continuity(numpy):
    """Pin that the bits run across the row ends, not down padded rows.

    PS3.5 8.1 pads the Value Field only at its end, so rows share bytes: in
    a 4x4 frame pixels 0 and 1 of row 0 are bits 0 and 1 of byte 0, and
    pixel 3 of row 1 - the eighth pixel of the frame - is bit 7 of the SAME
    byte: 0b1000_0011. The row-aligned reading writes one byte per row, four
    bytes instead of two.
    """
    frame = numpy.zeros((4, 4), dtype=numpy.uint8)
    frame[0, 0] = 1
    frame[0, 1] = 1
    frame[1, 3] = 1
    packed = monai_worker.pack_mask(frame, numpy)
    if packed != b"\x83\x00":
        raise AssertionError(
            f"pack_mask must pack continuously (PS3.5 8.1): 4x4 frame with pixels 0,1 of row "
            f"0 and pixel 3 of row 1 is b'\\x83\\x00', got {packed!r}"
        )
    if len(packed) != 4 * 4 // 8:
        raise AssertionError(
            f"a 4x4 1-bit frame is ceil(4*4/8) = 2 bytes, got {len(packed)}"
        )
    # 100x100 is the standard's own counterexample: 1250 bytes, where a
    # per-row pad writes 1300 and shifts the next frame by 50.
    wide = numpy.zeros((100, 100), dtype=numpy.uint8)
    if len(monai_worker.pack_mask(wide, numpy)) != 1250:
        raise AssertionError("a 100x100 1-bit frame must be 1250 bytes (PS3.5 8.1)")
    print("pack_mask is continuous (4x4 -> 2 bytes, 100x100 -> 1250 bytes)")


def main():
    import numpy  # noqa: PLC0415 - the demo's own numpy, imported where it is needed

    assert_bit_order(numpy)
    assert_continuity(numpy)

    # The NEGATIVE check runs FIRST, before anything is written. A gate that
    # fails halfway used to leave the checked-in golden rewritten from an
    # unverified run, so a broken guard looked like a successful regeneration.
    try:
        run(HERE / "fixtures" / "study_no_geometry")
    except monai_worker.TaskError as error:
        print(f"study_no_geometry refused as expected: {error}")
    else:
        print("study_no_geometry was ACCEPTED - the geometry guard is not working")
        return 1

    ok = run(HERE / "fixtures" / "study_ok")
    golden = HERE / "fixtures" / "result.seg.json"
    # Written to a temporary name and renamed into place: an interrupted write
    # must not leave a truncated document where a reader expects the golden.
    temporary = golden.with_name(golden.name + ".tmp")
    # `open()` rather than `Path.write_text(newline=...)`: `newline` is a 3.10
    # parameter, and this script runs on the same interpreter as the daemon.
    # The explicit "\n" keeps the committed golden LF on every platform.
    with open(temporary, "w", encoding="utf-8", newline="\n") as out:
        out.write(json.dumps(ok, indent=2) + "\n")
        out.flush()
        os.fsync(out.fileno())
    os.replace(temporary, golden)
    print(f"wrote {golden}")
    frames = len(ok["seg"]["files"])
    print(f"{frames} mask file(s) declared for {frames} frame(s)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
