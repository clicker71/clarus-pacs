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
import pathlib
import shutil
import sys

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import monai_worker  # noqa: E402 - the module path is set up just above


def run(fixture):
    """Run one task over `fixture` in a scratch copy and return its result."""
    scratch = HERE / "fixtures" / f".build-{fixture.name}"
    if scratch.exists():
        shutil.rmtree(scratch)
    shutil.copytree(fixture, scratch)
    try:
        monai_worker.run_task(scratch, lambda: None)
        return json.loads((scratch / "result.json").read_text(encoding="utf-8"))
    finally:
        shutil.rmtree(scratch)


def main():
    ok = run(HERE / "fixtures" / "study_ok")
    golden = HERE / "fixtures" / "result.seg.json"
    golden.write_text(json.dumps(ok, indent=2) + "\n", encoding="utf-8", newline="\n")
    print(f"wrote {golden}")
    frames = len(ok["seg"]["files"])
    print(f"{frames} mask file(s) declared for {frames} frame(s)")

    # The geometry fixture is the fail-fast half: the same task must refuse
    # it. A daemon that produced a result here would have invented spacing.
    try:
        run(HERE / "fixtures" / "study_no_geometry")
    except monai_worker.TaskError as error:
        print(f"study_no_geometry refused as expected: {error}")
    else:
        print("study_no_geometry was ACCEPTED - the geometry guard is not working")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
