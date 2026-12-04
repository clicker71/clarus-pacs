// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! JPEG XL codec (ISO/IEC 18181) via `jxl-oxide`.
//!
//! Transfer Syntaxes (decode-only):
//! - 1.2.840.10008.1.2.4.110 (JPEG XL Lossless, Modular)
//! - 1.2.840.10008.1.2.4.111 (JPEG XL JPEG Recompression)
//! - 1.2.840.10008.1.2.4.112 (JPEG XL, VarDCT)
//!
//! Decode-only: no JPEG XL encoder exists in this build, so none of the three
//! is ever announced as an encode target (`decode_only` keeps them out of
//! transferCapabilities). jxl-oxide renders VarDCT, Modular and
//! JPEG-recompression codestreams through the one [`JxlImage`] entry point, so
//! the decode path below is shared verbatim and only the advertised UID
//! differs - exactly the HTJ2K/J2K split in `jpeg2000_native.rs`.
//!
//! BitsAllocated=1 (bit-packed) is not supported; such instances are refused at
//! decode. The DICOM side has no bit-packed output to put the result in:
//! [`DecodedPixels`] validates BitsAllocated 8 or 16 because every consumer -
//! the transcode pipeline, the render path and the SEG builder - reads whole
//! bytes.

#![forbid(unsafe_code)]

use std::borrow::Cow;

use jxl_oxide::{AllocTracker, JpegReconstructionStatus, JxlImage};

use super::{CodecError, DecodedPixels, DicomCodec, DicomMeta, ts_uid};

/// Budget for the buffers `JxlImage::builder().read()` opens while parsing the
/// codestream header, in bytes (256 MiB).
///
/// The header declares the image size, and jxl-oxide allocates the frame
/// grids from it - so without a bound, a 65535 x 65535 codestream makes the
/// parse allocate 4 GiB before the Rows/Columns check (which needs a parsed
/// header) can refuse it. 256 MiB covers a full 16-bit RGB 4096 x 4096 frame
/// (100 MiB of samples plus decode scratch) and refuses anything that could
/// only be a lie about the geometry: DICOM's own Rows/Columns are u16, so the
/// output is bounded separately and only this transient needs a number.
const JXL_READ_ALLOC_LIMIT_BYTES: usize = 256 * 1024 * 1024;

/// Budget for the DECODED output of one instance, in bytes (1 GiB).
///
/// The per-frame reserve is `rows * columns * samples * 2`, and Rows/Columns
/// are u16: a conformant 65535 x 65535 8-bit RGB study declares ~12 GiB of
/// output, which is far past anything this pipeline can hand to a consumer and
/// past what the decode is willing to allocate. The budget is checked from the
/// VERIFIED geometry (after the codestream dimensions agree with the metadata),
/// so it bounds real geometry rather than a metadata lie - the lie itself is
/// refused by `verify_codestream_dims`. 1 GiB holds a 16-bit RGB 8192 x 8192
/// study, well past any clinical single frame.
const JXL_OUTPUT_LIMIT_BYTES: usize = 1024 * 1024 * 1024;

/// Budget for ONE compressed fragment, in bytes (64 MiB).
///
/// The auxiliary metadata boxes are stripped by `strip_jxl_aux_boxes` before
/// `read()` is ever called, so the brotli expansion they could carry never
/// reaches jxl-oxide's untracked `DecompressorWriter<Vec<u8>>` (`aux_box.rs`).
/// This cap is the second line of defence: it bounds what one fragment may
/// claim to be, so no input this server accepts can hide an expansion the
/// process cannot survive. A real JPEG XL frame of clinical size is far under
/// it (a 4096 x 4096 16-bit RGB frame compresses to a few MB).
const JXL_MAX_FRAGMENT_BYTES: usize = 64 * 1024 * 1024;

/// Budget for the DECLARED size of a JPEG XL JPEG-reconstruction (`jbrd`)
/// payload, in bytes (256 MiB).
///
/// The reconstruction data is the original JPEG bitstream. jxl-oxide's
/// `jxl-jbr` decompresses the `jbrd` data section through a
/// `DecompressorWriter<Vec<u8>>` with NO output cap and compares the result
/// against the header's declared size only AFTER the decompression has run
/// (`jxl-jbr` lib.rs `finalize`), and the `AllocTracker` does not cover that
/// vector (it only bounds allocations made through `AllocTracker::alloc`,
/// while the brotli output is a plain `Vec`). A conformant stream decompresses
/// to exactly its declared size, so bounding the DECLARED size before `read()`
/// bounds the expansion. The declared size is the sum of the 16-bit
/// APP/COM/inter-marker segment lengths plus `tail_data_length`, so the marker
/// count of the `jbrd` header bounds the whole reconstruction
/// (`jxl_jbrd_declared_size_exceeds`). 256 MiB matches
/// `JXL_READ_ALLOC_LIMIT_BYTES` and is far past any clinical original JPEG.
const JXL_JBRD_LIMIT_BYTES: usize = 256 * 1024 * 1024;

/// Upper bound on `tail_data_length`: the largest value of
/// `read_u32(0, 1 + U(8), 257 + U(16), 65793 + U(22))` is the 22-bit arm.
const JXL_JBRD_TAIL_MAX_BYTES: usize = 65793 + ((1 << 22) - 1);

/// Maximum contribution of one reconstruction-data segment: every APP/COM/
/// inter-marker length is a 16-bit field (the largest, `read_bits(16) + 1`,
/// is 2^16).
const JXL_JBRD_SEGMENT_MAX_BYTES: usize = 1 << 16;

/// The container box types the strip pass drops before `read()`.
///
/// `brob` (ISO/IEC 18181-2 Brotli-compressed box) is the box type whose
/// payload feeds jxl-oxide's brotli decompressor: `AuxBoxList::handle_event`
/// (`aux_box.rs`) calls `ensure_brotli()` - a `DecompressorWriter<Vec<u8>>`
/// with a 4096-byte buffer and NO output cap - for every `AuxBoxStart` whose
/// `brotli_compressed` flag is set, and that flag is set only for the inner
/// type of a `brob` box (`container/parse.rs`). Stripping `brob` therefore
/// removes the unbounded expansion vector regardless of the inner type.
///
/// `brob` is the one box type whose payload is brotli-compressed by
/// construction (ISO/IEC 18181-2): its inner type is whatever the four bytes
/// after its header name, and jxl-oxide decompresses that payload through an
/// untracked `DecompressorWriter<Vec<u8>>` (`AuxBoxReader::ensure_brotli`,
/// `aux_box.rs`). Stripping it removes the unbounded expansion vector.
///
/// Raw `Exif` and `xml ` boxes are deliberately NOT in this list: their bytes
/// are stored raw (no decompression) and are bounded by the fragment cap, and
/// JPEG XL JPEG Recompression (.111) reconstruction data can REFERENCE them -
/// `jpeg_reconstruction_status()` answers `Invalid` when a required Exif/XMP
/// box is absent, so stripping a raw metadata box refused a conformant .111
/// image whose original JPEG carried Exif/XMP.
fn is_jxl_aux_box_type(ty: [u8; 4]) -> bool {
    ty == *b"brob"
}

/// Strip the brotli-compressed boxes from a JPEG XL container.
///
/// `brob` is the only box whose payload jxl-oxide decompresses during `read()`
/// with no output bound, so a container whose `brob` box expands far past the
/// compressed input would exhaust memory before the geometry checks run.
/// Dropping it leaves the codestream (`jxlc`/`jxlp`), the JPEG reconstruction
/// data (`jbrd`), the raw Exif/XMP boxes, `ftyp` and every unknown box
/// untouched.
///
/// A bare codestream (signature `ff 0a`) has no boxes and is returned as-is.
fn strip_jxl_aux_boxes(fragment: &[u8]) -> Cow<'_, [u8]> {
    // ISO/IEC 18181-2 container signature: a 12-byte "JXL " signature box.
    const CONTAINER_SIG: [u8; 12] = *b"\x00\x00\x00\x0cJXL \x0d\x0a\x87\x0a";
    if fragment.len() < CONTAINER_SIG.len() || fragment[..CONTAINER_SIG.len()] != CONTAINER_SIG {
        return Cow::Borrowed(fragment);
    }

    let mut kept: Option<Vec<u8>> = None;
    let mut pos = CONTAINER_SIG.len();
    while pos + 8 <= fragment.len() {
        let header = &fragment[pos..];
        // Box header: 4-byte big-endian length, then 4-byte type.
        let len32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let ty = [header[4], header[5], header[6], header[7]];
        let (header_len, payload_len): (usize, u64) = match len32 {
            // length 0: the box runs to the end of the container.
            0 => (8, (fragment.len() - pos - 8) as u64),
            // length 1: the next 8 bytes hold a 64-bit big-endian length.
            1 => {
                if pos + 16 > fragment.len() {
                    break;
                }
                let len64 = u64::from_be_bytes([
                    header[8], header[9], header[10], header[11], header[12], header[13],
                    header[14], header[15],
                ]);
                if len64 < 16 {
                    break;
                }
                (16, len64 - 16)
            }
            // 2..=7 is smaller than the header itself: malformed, keep the
            // rest verbatim and let `read()` refuse it.
            n if n < 8 => break,
            n => (8, u64::from(n - 8)),
        };
        // A declared size past the fragment is a truncated box: the walk stops
        // at EOF and keeps (or drops) the bytes that are actually present. The
        // length stays u64 until it is bounded by the fragment length, so the
        // cast to usize cannot truncate a 64-bit length on a 32-bit host.
        let declared = header_len as u64 + payload_len;
        let remaining = (fragment.len() - pos) as u64;
        let end = pos + usize::try_from(declared.min(remaining)).unwrap_or(fragment.len());

        if is_jxl_aux_box_type(ty) {
            // First stripped box: materialise everything kept so far. The aux
            // box itself (pos..end) is dropped by copying nothing.
            kept.get_or_insert_with(|| {
                let mut v = Vec::with_capacity(fragment.len());
                v.extend_from_slice(&fragment[..pos]);
                v
            });
        } else if let Some(kept) = kept.as_mut() {
            kept.extend_from_slice(&fragment[pos..end]);
        }
        pos = end;
        if pos >= fragment.len() {
            break;
        }
    }

    match kept {
        Some(mut kept) => {
            // A trailing partial box header is kept verbatim.
            if pos < fragment.len() {
                kept.extend_from_slice(&fragment[pos..]);
            }
            Cow::Owned(kept)
        }
        None => Cow::Borrowed(fragment),
    }
}

/// Whether a container's `jbrd` box declares a reconstruction larger than
/// [`JXL_JBRD_LIMIT_BYTES`].
///
/// jxl-oxide decompresses the `jbrd` data section with no output cap, so a
/// small container that declares a huge reconstruction would exhaust memory
/// inside `read()` before any geometry or budget check can run. The declared
/// size is bounded by `marker_count * JXL_JBRD_SEGMENT_MAX_BYTES +
/// JXL_JBRD_TAIL_MAX_BYTES`, where `marker_count` is the number of 6-bit
/// entries in the header's marker list, so the header is walked only far
/// enough to count those entries.
///
/// A bare codestream (no container signature) has no `jbrd` box and answers
/// `false`; a malformed container answers `false` and lets `read()` produce
/// its own error.
fn jxl_jbrd_declared_size_exceeds(fragment: &[u8]) -> bool {
    const CONTAINER_SIG: [u8; 12] = *b"\x00\x00\x00\x0cJXL \x0d\x0a\x87\x0a";
    if fragment.len() < CONTAINER_SIG.len() || fragment[..CONTAINER_SIG.len()] != CONTAINER_SIG {
        return false;
    }

    let mut pos = CONTAINER_SIG.len();
    while pos + 8 <= fragment.len() {
        let header = &fragment[pos..];
        let len32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let ty = [header[4], header[5], header[6], header[7]];
        let (header_len, payload_len): (usize, u64) = match len32 {
            // length 0: the box runs to the end of the container.
            0 => (8, (fragment.len() - pos - 8) as u64),
            // length 1: the next 8 bytes hold a 64-bit big-endian length.
            1 => {
                if pos + 16 > fragment.len() {
                    return false;
                }
                let len64 = u64::from_be_bytes([
                    header[8], header[9], header[10], header[11], header[12], header[13],
                    header[14], header[15],
                ]);
                if len64 < 16 {
                    return false;
                }
                (16, len64 - 16)
            }
            n if n < 8 => return false,
            n => (8, u64::from(n - 8)),
        };
        // The length stays u64 until it is bounded by the fragment length, so
        // the cast to usize cannot truncate a 64-bit length on a 32-bit host.
        let declared = header_len as u64 + payload_len;
        let remaining = (fragment.len() - pos) as u64;
        let end = pos + usize::try_from(declared.min(remaining)).unwrap_or(fragment.len());

        if ty == *b"jbrd" {
            let payload = &fragment[pos + header_len..end];
            if jbrd_marker_count_exceeds_budget(payload) {
                return true;
            }
        }
        pos = end;
        if pos >= fragment.len() {
            break;
        }
    }
    false
}

/// Whether a `jbrd` payload's marker list already implies a reconstruction
/// over budget.
///
/// The header opens with `is_gray` (one bit) and then a list of 6-bit marker
/// codes until `EOI` (0xD9, code 0x19). Each marker names a segment of the
/// original JPEG whose data length is a 16-bit field, so `marker_count` times
/// 2^16 plus the tail bound is an upper bound on the declared reconstruction
/// size. Counting stops as soon as the bound crosses the budget, so the walk
/// is O(1) in the payload size and never touches the brotli data itself.
fn jbrd_marker_count_exceeds_budget(payload: &[u8]) -> bool {
    let mut bit = 1usize; // skip is_gray
    let mut markers = 0usize;
    while let Some(code) = read_jbrd_bits(payload, &mut bit, 6) {
        markers += 1;
        if jbrd_segments_exceed_budget(markers) {
            return true;
        }
        // 0x19 = 0xD9 - 0xC0: the EOI terminator of the marker list.
        if code == 0x19 {
            return false;
        }
    }
    // Truncated marker list (no EOI): report the partial count; `read()` then
    // refuses the malformed header itself.
    jbrd_segments_exceed_budget(markers)
}

/// `marker_count` segments, each at most 2^16 bytes, plus the tail bound.
fn jbrd_segments_exceed_budget(marker_count: usize) -> bool {
    marker_count.saturating_mul(JXL_JBRD_SEGMENT_MAX_BYTES)
        > JXL_JBRD_LIMIT_BYTES.saturating_sub(JXL_JBRD_TAIL_MAX_BYTES)
}

/// Read `n` bits LSB-first, matching `jxl_bitstream::Bitstream::read_bits`
/// (the first bit of the first byte is bit 0 of the result).
fn read_jbrd_bits(payload: &[u8], bit: &mut usize, n: usize) -> Option<u32> {
    if *bit + n > payload.len() * 8 {
        return None;
    }
    let mut value = 0u32;
    for i in 0..n {
        value |= (((payload[*bit / 8] >> (*bit % 8)) & 1) as u32) << i;
        *bit += 1;
    }
    Some(value)
}

/// Decode an encapsulated DICOM object whose fragments are JPEG XL codestreams.
///
/// PS3.5 A.4.12: "For JPEG XL encoding, each Frame shall be encoded separately
/// as a single Fragment." A multi-frame image therefore arrives as one
/// Fragment per frame, each Fragment a complete single-frame JPEG XL
/// codestream, so the frame count equals the fragment count. (JPEG 2000 is
/// the opposite: it MAY split one frame across fragments, which is why that
/// codec joins fragments - joining them here would fuse independent
/// codestreams.)
fn decode_jxl_codestream(dicom_bytes: &[u8], uid: &str) -> Result<DecodedPixels, CodecError> {
    let meta = super::meta::parse_jpegls_meta(dicom_bytes)?;
    let fragments =
        super::jpegls::extract_encapsulated_fragments(dicom_bytes, JXL_MAX_FRAGMENT_BYTES)?;
    let frames = meta.frames.max(1) as usize;

    // PS3.5 A.4.12: one Fragment per Frame. The fragment count IS the frame
    // count; a mismatch means the value contradicts its own NumberOfFrames.
    if fragments.len() != frames {
        return Err(CodecError::NonConformantCodestream(format!(
            "JXL: {} fragment(s) for NumberOfFrames {}: PS3.5 A.4.12 requires one fragment per frame",
            fragments.len(),
            frames
        )));
    }

    let spp = meta.samples_per_pixel as usize;
    let rows = meta.rows as usize;
    let columns = meta.columns as usize;
    // PS3.5 8.2.15-1: Pixel Representation (0028,0103) 1 means the samples are
    // two's complement. Only the 16-bit container can carry a signed range, so
    // a signed 8-bit request is refused rather than silently written unsigned.
    let signed = meta.pixel_representation == 1;
    if signed && spp != 1 {
        return Err(CodecError::NonConformantCodestream(
            "JXL: signed samples with SamplesPerPixel > 1 are not supported by this \
             decoder's sample writers"
                .into(),
        ));
    }
    // D3: a signed 8-bit monochrome codestream would be handed to the unsigned
    // 8-bit writer (`frame_bps == 1` branch below), which drops the sign with
    // no error. There is no signed 8-bit writer and adding one is out of scope,
    // so the case is refused here - at the metadata check, before the writer
    // branch - instead of being decoded unsigned.
    // PS3.5 8.2.15-1 permits Pixel Representation 1 with Bits Allocated 8 for
    // monochrome .110/.112, so this is NOT a conformance fault - the DECODER
    // has no signed 8-bit writer and cannot represent the sign. Classified as
    // a decode limitation, not a refusal of the file.
    if signed && meta.bits_allocated <= 8 {
        return Err(CodecError::DecodeFailed(
            "JXL: signed 8-bit samples (Pixel Representation 1, Bits Allocated 8) are valid \
             DICOM but unsupported by this decoder's unsigned 8-bit writer (PS3.5 8.2.15-1)"
                .into(),
        ));
    }
    let pixels = rows
        .checked_mul(columns)
        .ok_or_else(|| CodecError::DecodeFailed("JXL dimensions overflow".into()))?;

    let mut bps: Option<usize> = None;
    let mut precision: Option<u32> = None;
    // DecodedPixels is planar, whole-image, frame-major: all frames of plane
    // R, then all frames of plane G... Each Fragment decodes into one frame's
    // planes, appended here in frame order (the jpegls layout).
    //
    // Created EMPTY on purpose. Rows/Columns are u16, so a metadata lie
    // (65535 x 65535) asks for ~4 GiB per plane in one `with_capacity` call -
    // and that call would run BEFORE the codestream dimensions are checked, so
    // no later refusal could undo it. The reserve happens once the first
    // codestream has been verified against the metadata (see below), which is
    // the allocate-after-validate rule `rle.rs` applies to its output buffer.
    let mut planes: Vec<Vec<u8>> = (0..spp).map(|_| Vec::new()).collect();

    for (frame, fragment) in fragments.iter().enumerate() {
        // The fragment cap (`JXL_MAX_FRAGMENT_BYTES`) was already applied by
        // `extract_encapsulated_fragments` BEFORE each payload was copied, so a
        // fragment that reaches this loop is within budget. The auxiliary
        // metadata boxes are stripped before `read()` so their brotli
        // expansion never reaches jxl-oxide's untracked decompressor.
        // The header parse allocates for whatever size the codestream declares,
        // so the budget is applied to the BUILDER: `read` checks its allocation
        // tracker on every buffer it opens and fails once the cap is spent. The
        // output size itself is already bounded by the Rows/Columns check; only
        // this transient needs a bound of its own.
        // The reconstruction data (`jbrd`) is bounded BEFORE `read()`: the
        // header declares the reconstruction size, and jxl-oxide decompresses
        // it with no output cap, so a small container that declares a huge
        // reconstruction would exhaust memory before the geometry checks run.
        if jxl_jbrd_declared_size_exceeds(fragment) {
            return Err(CodecError::ResourceLimit(format!(
                "JXL: the JPEG-reconstruction (`jbrd`) box declares more than \
                 {JXL_JBRD_LIMIT_BYTES} bytes of reconstruction data"
            )));
        }
        let stripped = strip_jxl_aux_boxes(fragment);
        let image = JxlImage::builder()
            .alloc_tracker(AllocTracker::with_limit(JXL_READ_ALLOC_LIMIT_BYTES))
            .read(stripped.as_ref())
            .map_err(|e| CodecError::DecodeFailed(format!("jxl parse: {e}")))?;

        // PS3.5 A.4.12: "each Frame shall be encoded separately as a single
        // Fragment". A fragment therefore holds EXACTLY ONE displayed frame.
        // jxl-oxide happily parses an animation and renders only the first
        // keyframe, so a fragment carrying two keyframes used to pass and have
        // its second image silently dropped - the frame count still matched
        // because the count is the FRAGMENT count. Requiring completion plus
        // exactly one displayed keyframe makes that refusal explicit.
        //
        // Keyframes, not frames: a codestream may contain internal reference
        // frames that are never displayed, and those are legal, so counting
        // `num_loaded_frames` would reject conformant streams.
        if !image.is_loading_done() {
            return Err(CodecError::NonConformantCodestream(format!(
                "JXL frame {frame}: the codestream is incomplete (is_loading_done is false); \
                 PS3.5 A.4.12 requires one complete encoded frame per fragment"
            )));
        }
        let keyframes = image.num_loaded_keyframes();
        if keyframes != 1 {
            return Err(CodecError::NonConformantCodestream(format!(
                "JXL frame {frame}: the fragment holds {keyframes} displayed keyframe(s); \
                 PS3.5 A.4.12 requires one separately encoded frame per fragment, so the \
                 remaining frames would be silently dropped"
            )));
        }

        // PS3.5 8.2.15: the .111 syntax (JPEG XL JPEG Recompression) carries
        // JPEG reconstruction data so the ORIGINAL JPEG bytes are recoverable.
        // Rendering pixels works without it, so a .111 object whose
        // reconstruction data is absent or invalid used to decode silently as
        // though it were .112 - the UID promises the data exists, so an object
        // that cannot deliver it is non-conformant. The pixel decode itself is
        // unchanged; only the UID's contract is enforced.
        if uid == ts_uid::JXL_JPEG_RECOMPRESSION {
            let status = image.jpeg_reconstruction_status();
            if status != JpegReconstructionStatus::Available {
                return Err(CodecError::NonConformantCodestream(format!(
                    "JXL frame {frame}: JPEG Recompression (.111) codestream has JPEG \
                     reconstruction status {status:?}; PS3.5 8.2.15 requires recoverable \
                     JPEG data"
                )));
            }
        }

        // .110 is JPEG XL LOSSLESS (standard card
        // jpeg-xl-frame-per-fragment-A.4.12.json). jxl-oxide renders a VarDCT
        // codestream under .110 without complaint, so the UID's contract has
        // to be enforced here: a VarDCT frame is refused rather than decoded
        // and labelled lossless. `Encoding::Modular` is the best proxy the
        // jxl-oxide 0.12 API exposes (`FrameHeader` has `encoding` but no
        // lossless/distance flag), so a lossy-Modular frame is not caught - a
        // known, documented limitation of this proxy.
        if uid == ts_uid::JXL_LOSSLESS {
            let encoding = image
                .frame_header(0)
                .ok_or_else(|| CodecError::DecodeFailed("JXL frame 0 has no frame header".into()))?
                .encoding;
            if encoding != jxl_oxide::frame::Encoding::Modular {
                return Err(CodecError::NonConformantCodestream(format!(
                    "JXL frame {frame}: the codestream is {encoding:?}, but .110 is JPEG XL \
                     Lossless (a VarDCT codestream is lossy)"
                )));
            }
        }

        // PS3.5 8.2.15: the Pixel Data attributes (Rows, Columns) "shall
        // contain Values that are consistent with the characteristics of the
        // compressed data stream". Checking the codestream's own size against
        // the (u16) DICOM metadata BEFORE rendering makes the u16 dimensions
        // authoritative, so the values returned below cannot be a truncated
        // reading of a larger codestream.
        super::verify_codestream_dims(image.width(), image.height(), meta.columns, meta.rows)?;

        // The codestream's own colour bit depth decides the container width,
        // the same rule the JPEG 2000 codec applies: DICOM BitsAllocated
        // (0028,0100) is the CONTAINER width - PS3.5 7.1 - so a 10-bit
        // codestream decodes into 16-bit samples and must be reported as 16,
        // not 10.
        let bits = image.image_header().metadata.bit_depth.bits_per_sample();
        // A floating-point codestream has no DICOM representation: the integer
        // path below normalises to a full-scale range and the writer would
        // scale and clamp values whose contract is a float exponent and
        // mantissa. Refusing is the only honest answer until a float DICOM
        // container exists.
        if matches!(
            image.image_header().metadata.bit_depth,
            jxl_oxide::image::BitDepth::FloatSample { .. }
        ) {
            return Err(CodecError::NonConformantCodestream(format!(
                "JXL frame {frame} carries floating-point samples ({bits} bits/sample): \
                 DICOM has no float pixel container"
            )));
        }
        let frame_bps = (bits.max(8) as usize).div_ceil(8);
        if frame_bps > 2 {
            return Err(CodecError::DecodeFailed(format!(
                "Unsupported JXL bit depth: {bits} bits/sample"
            )));
        }

        // The dimensions are now known to agree with the DICOM metadata, so the
        // per-frame output size is bounded by the u16 Rows/Columns and the
        // reserve is safe to make. Checked against an explicit budget anyway:
        // the reserve is `pixels * spp * frame_bps` for EVERY frame, so a
        // legitimate 65535x65535 8-bit RGB study would still be 12 GiB of
        // output, and an allocation that large is a refusal rather than a
        // decode. The width is the WRITER's sample width - one byte at 8-bit
        // precision, two at 9-16-bit - not a flat two: charging every 8-bit
        // sample two bytes over-counted an 8-bit instance by 2x.
        let frame_bytes = pixels
            .checked_mul(spp)
            .and_then(|n| n.checked_mul(frame_bps))
            .ok_or_else(|| CodecError::DecodeFailed("JXL output size overflow".into()))?;
        let total_bytes = frame_bytes
            .checked_mul(frames)
            .ok_or_else(|| CodecError::DecodeFailed("JXL output size overflow".into()))?;
        if total_bytes > JXL_OUTPUT_LIMIT_BYTES {
            // ResourceLimit, not NonConformantCodestream: a 513 x 1024 x 1024
            // study is a perfectly conformant DICOM object, and calling it
            // non-conformant tells the operator to re-encode a file that is not
            // broken. The caller answers a resource limit with 413 and a
            // conformance refusal with 406, so the class decides the status.
            return Err(CodecError::ResourceLimit(format!(
                "JXL: {columns}x{rows}x{spp} x {frames} frame(s) needs {total_bytes} bytes, \
                 above the {JXL_OUTPUT_LIMIT_BYTES}-byte decode budget"
            )));
        }
        if planes[0].capacity() < pixels {
            for plane in &mut planes {
                plane.reserve_exact(pixels);
            }
        }
        // PS3.5 8.1.1: one BitsStored for the whole image, so every frame must
        // carry the SAME precision. Comparing container widths is not that
        // check - 10-bit and 12-bit samples both live in two bytes.
        match precision {
            None => precision = Some(bits),
            Some(first) if first != bits => {
                // A frame that changes the precision cannot be described by a
                // single BitsStored / HighBit pair (PS3.5 8.1.1).
                return Err(CodecError::NonConformantCodestream(format!(
                    "JXL frame {frame} precision {bits} bits differs from the first frame's {first}"
                )));
            }
            Some(_) => {}
        }
        bps.get_or_insert(frame_bps);

        // PS3.5 8.1.1 / 8.2.15: Bits Stored (0028,0101) is the number of bits
        // that carry the sample, and the codestream precision "shall be
        // consistent with" it. Comparing frames to each other (above) says
        // nothing about the DICOM attribute: a 12-bit codestream laboured
        // under BitsStored=10 decodes fine here and is then written out with
        // HighBit=9, which silently reinterprets the top two bits as padding.
        // A source that declares MORE precision than the codestream carries is
        // a different fault - the sample would be up-shifted into a container
        // whose padding bits the source claimed held data - so the two
        // directions are both refused, and only when the attribute is PRESENT.
        if let Some(stored) = super::bits_stored_of(dicom_bytes)
            && stored as u32 != bits
        {
            return Err(CodecError::NonConformantCodestream(format!(
                "JXL codestream is {bits} bits/sample but BitsStored is {stored}: \
                 PS3.5 8.2.15 requires the stream to be consistent with the attribute"
            )));
        }

        let render = image
            .render_frame(0)
            .map_err(|e| CodecError::DecodeFailed(format!("jxl render: {e}")))?;
        // stream_no_alpha drops a stored alpha channel (DICOM has no alpha) but
        // keeps the black channel of a CMYK codestream, which the channel-count
        // check below then refuses.
        let mut stream = render.stream_no_alpha();
        let channels = stream.channels() as usize;

        // Conformance gate: every codestream channel must be described by
        // Samples per Pixel (0028,0002). A mismatch has no legal DICOM
        // representation (PS3.3 C.7.6.3.1.1/C.7.6.3.1.2, PS3.5 8.2.15), so any
        // channel selection would be arbitrary -> refuse, never guess a plane.
        if channels != spp {
            return Err(CodecError::NonConformantCodestream(format!(
                "JXL codestream has {channels} channels but SamplesPerPixel={spp}: non-conformant DICOM"
            )));
        }

        let samples = pixels
            .checked_mul(channels)
            .ok_or_else(|| CodecError::DecodeFailed("JXL sample count overflow".into()))?;

        // DecodedPixels is planar (RRR...GGG...BBB...). jxl-oxide streams
        // interleaved (RGBRGB...), so colour is de-interleaved; monochrome is a
        // single plane and passes through unchanged.
        if frame_bps == 1 {
            let mut interleaved = vec![0u8; samples];
            let written = stream.write_to_buffer::<u8>(&mut interleaved);
            if written != samples {
                return Err(CodecError::DecodeFailed(format!(
                    "JXL stream short: {written} of {samples} samples"
                )));
            }
            // jxl-oxide scales a sub-8-bit source to the FULL 8-bit range,
            // exactly as the u16 writer does: a 4-bit 15 comes back as 255.
            // DICOM stores the sample in a byte with BitsStored<8 (PS3.5
            // 8.1.1), so the value inside the container is what the source
            // held - downshift by 8 - bits. Lossless preserves the original
            // bits (PS3.5 8.2.15), so this is the inverse of the upscale.
            if (1..8).contains(&bits) {
                let shift = 8 - bits;
                for v in &mut interleaved {
                    *v >>= shift;
                }
            }
            super::jpeg_baseline::interleaved_to_planar_into(
                &interleaved,
                columns,
                rows,
                channels,
                1,
                &mut planes,
            )?;
        } else if signed {
            // A signed monochrome codestream cannot go through the integer
            // writers: `write_to_buffer::<u16>` maps [0,1] onto 0..=65535 and
            // clamps negatives to 0, so a -1 would decode as 0 and every
            // negative sample would be lost. PS3.5 8.2.15-1 permits signed
            // monochrome samples (Pixel Representation 1), so the value has to
            // survive as a two's-complement 16-bit integer: read the samples as
            // f32 in [-1,1] and scale into [-32768, 32767] before writing the
            // bytes. The f32 path is the only writer jxl-oxide offers for a
            // range that is not [0,1].
            let mut interleaved = vec![0f32; samples];
            let written = stream.write_to_buffer::<f32>(&mut interleaved);
            if written != samples {
                return Err(CodecError::DecodeFailed(format!(
                    "JXL stream short: {written} of {samples} samples"
                )));
            }
            let mut frame = Vec::with_capacity(samples * 2);
            for value in &interleaved {
                // jxl-oxide normalises an integer sample of precision `bits` as
                // `sample / (2^bits - 1)` (`BitDepth::parse_integer_sample`,
                // jxl-image lib.rs:457-461); the divisor is the UNSIGNED
                // full-scale, so the same expression serves a signed source.
                // Scaling by 32767 therefore round-trips only a 16-bit sample:
                // every shallower depth came back shrunk by
                // (2^bits-1)/32767, silently.
                let full_scale = ((1u32 << bits.min(16)) - 1) as f32;
                let scaled = value * full_scale;
                // NaN cannot be ordered, so it is refused rather than clamped
                // (f32::clamp would panic on it).
                if !scaled.is_finite() {
                    return Err(CodecError::DecodeFailed(format!(
                        "JXL: non-finite signed sample {value}"
                    )));
                }
                // A sample outside the declared precision has no reading; the
                // clamp keeps it from wrapping into a plausible-looking value.
                let clamped = scaled.round().clamp(-32768.0, 32767.0);
                let signed_value = clamped as i16;
                frame.extend_from_slice(&signed_value.to_le_bytes());
            }
            super::jpeg_baseline::interleaved_to_planar_into(
                &frame,
                columns,
                rows,
                channels,
                2,
                &mut planes,
            )?;
        } else {
            let mut interleaved = vec![0u16; samples];
            let written = stream.write_to_buffer::<u16>(&mut interleaved);
            if written != samples {
                return Err(CodecError::DecodeFailed(format!(
                    "JXL stream short: {written} of {samples} samples"
                )));
            }
            // jxl-oxide write_to_buffer::<u16> scales integer samples to the
            // FULL u16 range: parse_integer_sample normalises a 12-bit sample
            // to [0,1] and the u16 writer then multiplies by 65535, so the
            // original 4095 comes back as 65535. DICOM stores the sample in a
            // 16-bit container with BitsStored=12 (PS3.5 8.1.1), so the low 12
            // bits must carry the original value: downshift by 16 - bits.
            // Lossless must preserve the original bits (PS3.5 8.2.15).
            if (9..16).contains(&bits) {
                let shift = 16 - bits;
                for v in &mut interleaved {
                    *v >>= shift;
                }
            }
            let mut frame = Vec::with_capacity(samples * 2);
            for value in &interleaved {
                frame.extend_from_slice(&value.to_le_bytes());
            }
            super::jpeg_baseline::interleaved_to_planar_into(
                &frame,
                columns,
                rows,
                channels,
                2,
                &mut planes,
            )?;
        }
    }

    let bps = bps.ok_or_else(|| CodecError::DecodeFailed("JXL: no frame decoded".into()))?;
    let data: Vec<u8> = planes.into_iter().flatten().collect();
    // PS3.3 C.7.6.3.1.1: the interpretation is decided by the shared PS3.5 8.2.15
    // table, not by a branch here. The samples above are what jxl-oxide
    // RENDERED, and rendering performs the codestream's colour conversion (XYB
    // for VarDCT, the JPEG RECONSTRUCTION transform for .111, the declared
    // colour encoding otherwise), so a colour codestream whose source says XYB,
    // YBR_RCT or (for .111) YBR_FULL_422 legitimately yields display RGB.
    //
    // The table carries what no branch on the interpretation alone can express:
    // .111 is the narrow row (MONOCHROME2 only, no YBR_RCT) while .110 and .112
    // list MONOCHROME1 as well, and NO JPEG XL UID permits PALETTE COLOR or
    // plain YBR_FULL. A one-channel codestream declared colour still fails, but
    // as the contradiction it is rather than as a JEI rule.
    // The interpretation comes from the SHARED metadata parse, not from a
    // second independent read: `meta.photometric_interpretation` already
    // defaults an ABSENT attribute to MONOCHROME2, preserves MONOCHROME1 and
    // rejects a present-but-empty value, so re-reading it here and defaulting a
    // failed second read to MONOCHROME2 would silently turn a MONOCHROME1
    // source into MONOCHROME2.
    let photometric_interpretation: String = super::photometric::resolve_pi(
        super::photometric::CodecFamily::Jxl,
        uid,
        &meta.photometric_interpretation,
        meta.samples_per_pixel,
    )?
    .to_string();
    Ok(DecodedPixels {
        data,
        rows: meta.rows,
        columns: meta.columns,
        samples_per_pixel: meta.samples_per_pixel,
        bits_allocated: (bps * 8) as u8,
        photometric_interpretation,
    })
}

/// JPEG XL Lossless (1.2.840.10008.1.2.4.110) - decode-only.
pub struct JxlLosslessCodec;

impl DicomCodec for JxlLosslessCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::JXL_LOSSLESS
    }

    fn name(&self) -> &'static str {
        "JPEG XL Lossless (jxl-oxide)"
    }

    fn decode_only(&self) -> bool {
        true
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        decode_jxl_codestream(dicom_bytes, ts_uid::JXL_LOSSLESS)
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::UnsupportedTransferSyntax(
            ts_uid::JXL_LOSSLESS.to_string(),
        ))
    }
}

/// JPEG XL JPEG Recompression (1.2.840.10008.1.2.4.111) - decode-only.
///
/// The codestream carries a VarDCT frame plus JPEG reconstruction data; the
/// pixel decode is the same `JxlImage` render path as the other two (the
/// reconstruction data is only needed to recover the ORIGINAL JPEG bytes,
/// which this archive never does).
pub struct JxlJpegRecompressionCodec;

impl DicomCodec for JxlJpegRecompressionCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::JXL_JPEG_RECOMPRESSION
    }

    fn name(&self) -> &'static str {
        "JPEG XL JPEG Recompression (jxl-oxide)"
    }

    fn decode_only(&self) -> bool {
        true
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        decode_jxl_codestream(dicom_bytes, ts_uid::JXL_JPEG_RECOMPRESSION)
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::UnsupportedTransferSyntax(
            ts_uid::JXL_JPEG_RECOMPRESSION.to_string(),
        ))
    }
}

/// JPEG XL (1.2.840.10008.1.2.4.112, VarDCT) - decode-only.
pub struct JxlCodec;

impl DicomCodec for JxlCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::JXL
    }

    fn name(&self) -> &'static str {
        "JPEG XL (jxl-oxide)"
    }

    fn decode_only(&self) -> bool {
        true
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        decode_jxl_codestream(dicom_bytes, ts_uid::JXL)
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::UnsupportedTransferSyntax(
            ts_uid::JXL.to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::strip_jxl_aux_boxes;

    const CONTAINER_SIG: [u8; 12] = *b"\x00\x00\x00\x0cJXL \x0d\x0a\x87\x0a";

    /// Build one JXL container box: 4-byte BE length, 4-byte type, payload.
    fn jxl_box(ty: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut b = Vec::with_capacity(8 + payload.len());
        b.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        b.extend_from_slice(ty);
        b.extend_from_slice(payload);
        b
    }

    /// A `brob` box must be dropped (its payload feeds jxl-oxide's untracked
    /// brotli decompressor), while the signature, the raw `Exif`/`xml ` boxes,
    /// `jxlc` and `jbrd` survive byte-for-byte. Raw metadata is kept so a .111
    /// codestream whose reconstruction data references it stays valid.
    #[test]
    fn strip_jxl_aux_boxes_drops_brob_and_keeps_the_rest() {
        let codestream = [0xffu8, 0x0a, 0x11, 0x22, 0x33, 0x44];
        let mut container = Vec::new();
        container.extend_from_slice(&CONTAINER_SIG);
        container.extend_from_slice(&jxl_box(b"Exif", b"exif payload"));
        container.extend_from_slice(&jxl_box(b"xml ", b"xmp payload"));
        container.extend_from_slice(&jxl_box(b"brob", b"Exif\x00\x00brotli bytes"));
        container.extend_from_slice(&jxl_box(b"jxlc", &codestream));
        container.extend_from_slice(&jxl_box(b"jbrd", b"jbrd data"));

        let stripped = strip_jxl_aux_boxes(&container);

        let mut expected = Vec::new();
        expected.extend_from_slice(&CONTAINER_SIG);
        expected.extend_from_slice(&jxl_box(b"Exif", b"exif payload"));
        expected.extend_from_slice(&jxl_box(b"xml ", b"xmp payload"));
        expected.extend_from_slice(&jxl_box(b"jxlc", &codestream));
        expected.extend_from_slice(&jxl_box(b"jbrd", b"jbrd data"));
        assert_eq!(stripped.as_ref(), expected.as_slice());
    }

    /// A bare codestream (signature `ff 0a`) has no boxes and must be returned
    /// unchanged, not reinterpreted as a container.
    #[test]
    fn strip_jxl_aux_boxes_returns_a_bare_codestream_unchanged() {
        let bare = [0xffu8, 0x0a, 0x01, 0x02, 0x03];
        let stripped = strip_jxl_aux_boxes(&bare);
        assert_eq!(stripped.as_ref(), &bare[..]);
    }

    /// The 64-bit length form (32-bit length == 1) must be walked, and a
    /// `brob` box in that form dropped like the short form. A raw 64-bit Exif
    /// box is kept (it is not brotli-compressed).
    #[test]
    fn strip_jxl_aux_boxes_handles_the_64_bit_length_form() {
        let brob_payload = b"Exif\x00\x00brotli bytes";
        let mut container = Vec::new();
        container.extend_from_slice(&CONTAINER_SIG);
        // A 64-bit-length `brob` box wrapping an Exif payload.
        container.extend_from_slice(&1u32.to_be_bytes());
        container.extend_from_slice(b"brob");
        container.extend_from_slice(&((16 + brob_payload.len()) as u64).to_be_bytes());
        container.extend_from_slice(brob_payload);
        // A raw 64-bit-length Exif box, which must be kept.
        let exif_payload = b"long exif";
        container.extend_from_slice(&1u32.to_be_bytes());
        container.extend_from_slice(b"Exif");
        container.extend_from_slice(&((16 + exif_payload.len()) as u64).to_be_bytes());
        container.extend_from_slice(exif_payload);
        container.extend_from_slice(&jxl_box(b"jxlc", &[0xff, 0x0a, 0x01]));

        let stripped = strip_jxl_aux_boxes(&container);

        let mut expected = Vec::new();
        expected.extend_from_slice(&CONTAINER_SIG);
        expected.extend_from_slice(&1u32.to_be_bytes());
        expected.extend_from_slice(b"Exif");
        expected.extend_from_slice(&((16 + exif_payload.len()) as u64).to_be_bytes());
        expected.extend_from_slice(exif_payload);
        expected.extend_from_slice(&jxl_box(b"jxlc", &[0xff, 0x0a, 0x01]));
        assert_eq!(stripped.as_ref(), expected.as_slice());
    }
}
