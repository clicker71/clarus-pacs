# A resident processor: thin client, MONAI daemon, one segmentation

This directory is a **configuration shape**, not a new feature. clinfer runs
one program per study (`../README.md` 2); here that program is a 20-line
client that forwards the work directory to a daemon already holding the model
in memory. clinfer does not know the daemon exists, and nothing in `src/`
changed to make this work.

The model is MONAI's `spleen_ct_segmentation` bundle. Nothing here is
clinical: it is the smallest real 3-D model that proves the shape.

## 1. Why a daemon at all

A one-shot processor pays its import and weight load on every study. For a
MONAI Bundle that is tens of seconds on a cold page cache. A resident worker
pays it once and then answers in the time the inference takes.

The price of that is a second process clinfer does not supervise, which is
why most of the rules below are about what happens when the two disagree
about whether a study is still wanted.

## 2. What clinfer sees

Nothing new. `<interpreter> worker_client.py <workdir>` is an ordinary
processor invocation, so:

| clinfer rule | applies to |
|---|---|
| `timeout_secs` (default 300, `../README.md` 10) | the CLIENT, end to end, daemon wait included |
| timeout or shutdown -> process-tree kill | the client; the daemon is a separate tree and must notice by itself |
| exit 0 **and** a schema-valid `result.json` | the client's exit, then the daemon's file |
| non-zero exit -> `external processor failed (exit N)` | any non-zero client exit, including a daemon refusal |
| cleared environment (`../README.md` 2) | the client's: it has no environment to read, so the socket address is a file |

That last row shapes the code: `PATH`, `PYTHONUNBUFFERED` and
`PYTHONIOENCODING` are the whole environment clinfer gives a child, so the
daemon address comes from `worker.conf` beside `worker_client.py` and never
from a variable. The daemon itself is started by the operator with its own
environment, where `SEGMENTER_MODULE`, `MONAI_BUNDLE_ROOT`,
`MONAI_BUNDLE_NAME` and `MONAI_DEVICE` live.

## 3. The socket contract

One connection, one task, then the daemon closes it.

```
client -> daemon   WORKDIR <absolute workdir>\n
client -> daemon   KEEPALIVE\n            every HEARTBEAT_SECS, no data
daemon -> client   OK\n                   result.json is in place
daemon -> client   ERROR <reason>\n       one line; the client prints it to stderr
```

- **Line framing.** A line is bytes up to `\n`; there is no length prefix
  because every message is one short text line and the client never sends
  more than one at a time.
- **`OK` means the file is complete.** The daemon writes `result.json` to a
  temporary name in the work directory and renames it, then replies
  (`../README.md` 6). The client never writes `result.json`: a client that
  could would be a second producer with a different idea of the schema.
- **Exit status.** `OK` is the only path to 0. `ERROR`, a dropped
  connection, or a connect failure is a non-zero exit, and clinfer cancels
  the cycle with `external processor failed (exit N)`. The reason text on
  stderr is for the operator; the cancellation reason is clinfer's own fixed
  phrase.
- **Address.** Unix: `monai_worker.sock` beside `monai_worker.py`, mode 0600,
  so the owner's file permissions are the access control. Windows: loopback
  TCP, `127.0.0.1:8757` by default, overridable in `worker.conf`. `"port": 0`
  in that file asks the OS for a free port; the daemon publishes the number it
  got in `monai_worker.port`, which the client reads.
- **Keepalive.** The client sends one every 2 s while it waits. The daemon
  gives up on a task after 5 s of silence and at a failed send. `recv` alone
  would not do: on a half-open connection it reports the peer as alive until
  the OS gives up on the socket, and clinfer kills only the client's process
  tree (`../README.md` 8).

## 4. One task at a time

The daemon accepts one connection at a time (backlog 1) and serves it to
completion. Two studies never share the device: an inference is the whole
task from the model's point of view, and overlapping two of them is how a
booth gets an out-of-memory cancel in the middle of a patient.

A queue beyond one is refused by construction rather than by a limit: a
client that arrives while the daemon is busy waits in the kernel's backlog,
and clinfer's own `timeout_secs` decides when waiting has gone on too long.

## 5. Geometry, and what the daemon refuses

`manifest.json` carries per-frame `pixel_spacing`, `position` and
`orientation` only when the source instance declared them (`../README.md`
3.1.1). A 3-D bundle needs all three, so the daemon:

- stops when any frame lacks one of them, naming the frame and the attribute;
- stops when the frames do not share one orientation (gantry tilt, or a
  second series landing in one work directory);
- orders the slices by position projected on the volume normal, because the
  manifest's order is series order and then instance order, which is not z
  order;
- measures the slice step and stops if the steps are not uniform - resampling
  a stack whose steps differ would invent slices;
- builds the affine from the row and column direction cosines scaled by their
  spacing, the slice normal scaled by the measured step, and the first sorted
  slice's position (the RAS layout MONAI expects: DICOM LPS converted by
  `diag(-1,-1,1,1) @ affine`);
- refuses a slice that sits off the line fitted through the stack, measuring
  the PERPENDICULAR part of the offset only - the along-axis part is the
  slice's own rank times the step, and a source that rounded z would otherwise
  read as a sideways shift. The step-uniformity check above is the axial gate.

A refusal is an `ERROR` reply, which is a non-zero client exit, which is a
cancelled workitem. That is the intended outcome: a mask built on an invented
spacing looks like a result and is not one.

## 6. Preparing the bundle (before the rule goes live)

The first run of a one-shot processor fetches the bundle, and on a cold
machine that fetch alone exceeds `timeout_secs` - the same caveat the
TotalSegmentator demo carries (`../README.md` 12.2). Do it once, by hand:

```
python -m monai.bundle download --name spleen_ct_segmentation \
    --bundle_dir ~/.monai/bundles
```

then check that `~/.monai/bundles/spleen_ct_segmentation/configs/inference.json`
exists and that the weights are beside it. Keep a copy for offline machines.

Start the daemon as the same OS user that runs clinfer, before the first
workitem arrives:

```
SEGMENTER_MODULE=my_bundle_adapter python monai_worker.py
```

`SEGMENTER_MODULE` defaults to `monai_bundle_stub`, which returns a region of
the volume's own shape and needs neither torch nor weights. It is what the
fixtures use and what the demo runs out of the box; a site replaces it with a
module exposing the same `Segmenter.shared().segment(volume, affine)` shape in
which the bundle's network is loaded once.

## 7. Licence: demo-only, no weights shipped

`spleen_ct_segmentation` is a MONAI Model Zoo bundle distributed under the
**Apache License 2.0** (the licence stated in the bundle's own model card).
The training data behind it is not redistributed here, and the bundle's own
model card is the authority on anything beyond the licence.

**No weights are shipped here and none are redistributed.** The site
downloads the bundle into its own directory as an operator-trusted artifact,
exactly as `SEG-DX-chest.py` and `RTSTRUCT-CT-totalseg.py` treat theirs
(`../README.md` 12.1, 12.2). This directory contains Python that calls a
bundle, and a stub that calls nothing.

The trust model is unchanged: a processor is operator-trusted configuration
in the same domain as the LLM key (`../README.md` 1). A daemon makes that
literal - it outlives every workitem, listens on a loopback port, and reads
whatever work directory a client names. The daemon validates what it is
given for that reason: the path is absolute, exists, and holds a readable
`manifest.json` before anything else is read.

## 8. The clinical vocabulary, and where it came from

Both codes in `result.json` are DICOM/SNOMED facts, not names invented here.
`src/seg.rs` copies them into the Segment Sequence as written.

| Key | Value | Anchor |
|---|---|---|
| `category` | `T-D0005` / SRT / "Anatomical Structure" | CID 7150 "Segmentation Property Category", UID 1.2.840.10008.6.1.496; `standard/ps3.3/segmentation-segment-property-category.json`, verified 2026-10-26. An organ's category is `T-D0005`, not `T-D0050`: `T-D0050` is "Tissue" |
| `type` | `T-C3000` / SRT / "Spleen" | CID 4030 "CT, MR and PET Anatomy Imaged", UID 1.2.840.10008.6.1.307, one of the context groups CID 7192 "Anatomical Structure Segmentation Property Type" (UID 1.2.840.10008.6.1.1191) includes. The Spleen row reads `SNOMED-RT ID T-C3000`, UMLS `C0037993`, `SNOMED CT 78961009`; recorded in `standard/ps3.3/segmentation-segment-property-type.json` |

Both rows were read from dicom.nema.org on 2026-11-29 (PS3.16 2026e:
`sect_CID_7150.html`, `sect_CID_7151.html`, `sect_CID_4030.html`) and are
recorded in `standard/` as the table says. `scheme` is `SRT` because that is
the column CID 4030 carries the `T-C3000` value in; the SNOMED CT concept
`78961009` for the same anatomy is recorded beside it, so a site that wants
the concept scheme does not have to look it up again.

`color` is the Recommended Display CIELab Value in the encoding PS3.3
C.10.7.1.1 defines - L* scaled by 655.35, a*/b* shifted by 0x8080 and scaled
by 257 - computed for plain red. A plain RGB triple in this key is refused by
nothing and shows as almost black: a reader decodes the CIELab encoding.

## 9. The fixture and the gate

```
fixtures/study_ok/            manifest.json + frames/000{0,1,2}.raw, 4x4 uint16, 3 slices
fixtures/study_no_geometry/   the same without pixel_spacing/position/orientation
fixtures/result.seg.json      the daemon's output for study_ok
```

`study_ok` lists its frames in an order that is not z order (frame 1 is the
middle slice), so the sort is exercised rather than assumed. The golden is
regenerated by `python make_golden.py`, which also asserts that
`study_no_geometry` is refused.

`clinfer/tests/monai_roundtrip.rs` parses the golden through the real
`schema::parse` and runs the demo for real when this machine's interpreter
can import `numpy`: the daemon as a subprocess, the client pointed at a copy
of each fixture. Each gate is falsifiable on its own:

| Gate | What it pins | How it goes red |
|---|---|---|
| G1 | the golden parses; one `SPLEEN` segment, `T-D0005`/`T-C3000`, frames `1..=3` | an unknown key added to the same document is rejected, and the error names it |
| G2 | `OK` + valid result -> client exit 0; no daemon -> non-zero | the unreachable case is its own test |
| G3 | missing geometry -> `ERROR` -> non-zero, no `result.json` | replacing the guard with a 1 mm default made the test fail with exit 0 (checked by hand) |
| G4 | the client's keepalive stays at most half the daemon's silence limit | the two constants are compared, so a drift is a red test rather than a task that hangs |

## 10. Files

| File | What it is |
|---|---|
| `worker_client.py` | the thin client clinfer runs; `argv[1]` is the work directory |
| `monai_worker.py` | the daemon: geometry, volume, mask packing, `result.json`, the socket |
| `monai_bundle_stub.py` | the dependency-free stand-in for the bundle |
| `build_fixtures.py` | writes the two fixture studies |
| `make_golden.py` | runs the daemon's task path over `study_ok` and writes the golden |
| `worker.conf` | optional; the socket address. Absent means the documented default |

## 11. What this demo does not do

- No `rtstruct` block. `RTSTRUCT-CT-totalseg.py` already covers that path,
  and its pixel-coordinate contract is the one thing a hand-written contour
  most often gets wrong (`../README.md` 12.2).
- No orientation change and no resampling to a common grid across series: a
  stack that needs either is refused, not reinterpreted.
- No queue, no concurrency, no health endpoint. A daemon that has something
  to say says it on stderr, where clinfer already forwards it.
- No first-class clinfer `attach` mode. It stays the "resident mode" that
  `../README.md` 11 records as a later step; this demo is what that step will
  be measured against.

## 12. Two boundaries the code does not hide

### 12.1 The Windows TCP listener has no caller authentication

On Unix the daemon binds a filesystem socket with mode 0600, so the
kernel's own file permissions decide who may connect. The Windows
transport is a plain TCP listener on `127.0.0.1`, and **any local process
may connect to it** - there is no token, no peering check, no credential.
A client that reaches the port can submit a work directory path, and the
daemon will read it and write masks beside it.

That is acceptable only because the boundary is the machine: the default
bind is loopback, the daemon runs as the same user as the client, and this
is a demo rather than a shared service. It is NOT safe to bind `0.0.0.0`,
to run the daemon as a more privileged user than its clients, or to place
it on a host where untrusted local processes run. Authentication is
deliberately out of scope for this round; a deployment that needs it needs
a different transport.

### 12.2 A heartbeat can only cancel BETWEEN inferences

`worker_client.py` sends keepalives and the daemon's `checkpoint()` raises
`TaskError` when the client has gone silent. That check runs at the phase
boundaries the daemon controls: before reading a request, while waiting
for the next line, and around the work directory it was given.

It does **not** interrupt a model that is already running. A MONAI
inference call is opaque and blocking - the daemon hands the volume to
`Segmenter.segment` and waits for the array back - so a client killed
halfway through a 90-second inference leaves the daemon to finish it. The
result is written to the work directory the dead client named and then
discarded on the next `checkpoint()`; the cost is the wasted compute, not
a lost answer, and the work directory keeps its `result.json` either way
(`a_failed_run_keeps_its_workdir_for_forensics`).

Cancelling mid-inference would need either a thread with a cancellation
flag the bundle honours, or a subprocess per task that can be killed -
both are a redesign of the single-threaded serve loop, and neither is
worth it before anything has asked for one.
