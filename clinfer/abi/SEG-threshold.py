#!/usr/bin/env python3
"""Threshold masker: the reference segmentation producer.

Pixels above a threshold become one binary mask per frame, one UNPACKED byte
per pixel. This is the smallest possible segmentation processor and it is
deliberately not a model: no weights, no GPU, no learned parameters. Its
job is to prove the runtime is model-agnostic - a filter and a network
reach the same `seg` schema key with no transport difference.

The mask file is one byte per pixel, value 0 or 1 - NOT bit-packed. clinfer
owns the PS3.5 8.1 packing: the bit order inside a byte, the run across row
ends and the end-of-field padding are decided once, by the side that also
writes the DICOM object, so a producer no longer carries a second copy of
that rule.

Run by hand from the work directory, which is also how clinfer runs it:

    python SEG-threshold.py /path/to/workdir

See ../abi/README.md for the contract.
"""

import json
import pathlib
import sys

import numpy as np
import params

# The binarization threshold, in the frame's own units. A site tunes this in
# its own copy: it is a display-neutral number, not a clinical one. The
# requester may override it through the workitem's parameters.
THRESHOLD = 128

# The segment this producer declares. Both the category and the type are
# required by the ABI, and the standard's own vocabulary is used rather
# than a site-invented one. M-01000 is "Morphologically Altered Structure"
# in the SRT coding scheme (PS3.16).
CATEGORY = {
    "code": "M-01000",
    "scheme": "SRT",
    "meaning": "Morphologically Altered Structure",
}
TYPE = {
    "code": "M-01000",
    "scheme": "SRT",
    "meaning": "Morphologically Altered Structure",
}
# Recommended display colour in the DICOM CIELab encoding (PS3.3 C.10.7.1.1,
# L* x 655.35, a*/b* shifted by 0x8080 and scaled by 257). This is the encoding
# a SEG reader decodes - the plain RGB triple [255,0,0] would decode as nearly
# black. Same conversion the chest producer uses.
COLOR = [round(53.24 * 655.35), round(80.09 * 257 + 0x8080), round(67.20 * 257 + 0x8080)]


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


def process_batch(workdir):
    workdir = pathlib.Path(workdir)
    manifest = json.loads((workdir / "manifest.json").read_text())

    threshold = params.number(manifest, "THRESHOLD", THRESHOLD)

    files = []
    for index, frame in enumerate(manifest["frames"]):
        raw = (workdir / "frames" / frame["file"]).read_bytes()

        # The dtype is the frame's own bit depth, declared in the manifest.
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

        # One mask, one UNPACKED byte per pixel, value 0 or 1. clinfer packs
        # the plane into the PS3.5 8.1 bit stream, so this producer writes
        # rows*cols bytes and nothing else.
        mask = (image > threshold).astype(np.uint8)

        # The mask is a new file, never the frame itself: a derived object
        # may not overwrite the input the run was given.
        name = f"mask-{index:04d}.raw"
        (workdir / name).write_bytes(mask.tobytes())
        files.append({"file": name, "frame": index + 1})

    return {
        "protocol": {"name": "clinfer-abi", "version": 2},
        "producer": {
            "script": "SEG-threshold.py",
            "script_version": "1.0.0",
            "model": "threshold",
            "model_version": f"t{THRESHOLD}",
        },
        "seg": {
            "segments": [
                {
                    "label": "THRESHOLD",
                    "category": CATEGORY,
                    "type": TYPE,
                    "color": COLOR,
                }
            ],
            "files": files,
        },
    }


def main(workdir):
    result = process_batch(workdir)
    workdir = pathlib.Path(workdir)
    # Written under a temporary name and renamed into place: a reader then
    # sees either no result.json or a complete one.
    tmp = workdir / "result.json.tmp"
    tmp.write_text(json.dumps(result, indent=2))
    tmp.rename(workdir / "result.json")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <workdir>", file=sys.stderr)
        raise SystemExit(2)
    main(sys.argv[1])

