// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! Pure-Rust JPEG2000 codec via `j2k` crate.
//!
//! Replaces the legacy `openjpeg-sys` FFI codec. No C dependencies,
//! no unsafe blocks, no `jpeg2000_shim.c` or `build.rs` needed.
//!
//! Transfer Syntaxes:
//! - 1.2.840.10008.1.2.4.90 (JPEG 2000 Lossless, 5/3 reversible)
//! - 1.2.840.10008.1.2.4.91 (JPEG 2000 Lossy, 9/7 irreversible)
//! - 1.2.840.10008.1.2.4.201 (HTJ2K Lossless) - decode-only
//! - 1.2.840.10008.1.2.4.202 (HTJ2K Lossless RPCL) - decode-only
//! - 1.2.840.10008.1.2.4.203 (HTJ2K Lossy) - decode-only
//!
//! HTJ2K (ISO/IEC 15444-15) is a block-coder variant of the same codestream
//! syntax: `j2k` classifies the CAP marker and decodes either block coder
//! through the one `J2kDecoder` entry point, so the decode path below is
//! shared verbatim and only the advertised UID differs.

#![forbid(unsafe_code)]

use j2k::{EncodedJ2k, EncodedLossyJ2k, J2kDecoder};
use j2k::{J2kLosslessEncodeOptions, J2kLosslessSamples, J2kLossyEncodeOptions, J2kLossySamples};

#[cfg(test)]
use super::TAG_PIXEL_DATA;
use super::{CodecError, DecodedPixels, DicomCodec, DicomMeta, ts_uid};

// -- Shared helpers --------------------------------------------------------

/// Extract the JPEG2000 codestream from a DICOM Encapsulated PixelData element.
///
/// Test-only since the decode path joined fragments per frame (the JPEG 2000
/// split-frame case is now handled by the JPEG Baseline `group_fragments_by_frame`);
/// the truncation tests below still pin the header walk this shares with
/// `find_tag_position`.
#[cfg(test)]
pub(crate) fn extract_codestream(data: &[u8]) -> Result<Vec<u8>, CodecError> {
    let pix_pos = find_tag_position(data, TAG_PIXEL_DATA)
        .ok_or_else(|| CodecError::DecodeFailed("PixelData (7FE0,0010) not found".into()))?;

    // PS3.5 6.2 Table 6.2-1 via `vr_widths`: the width class decides the
    // header shape. The hand-written list here omitted SV and UV, so such an
    // element before Pixel Data took the short branch and the walk resumed
    // inside its header.
    let value = super::vr_widths::explicit_value(data, pix_pos + 4, false)
        .ok_or_else(|| CodecError::DecodeFailed("Truncated at PixelData header".into()))?;
    let mut pos = value.start;
    if value.len != super::vr_widths::UNDEFINED_LENGTH {
        return Err(CodecError::DecodeFailed(format!(
            "Expected undefined length, got 0x{:08X}",
            value.len
        )));
    }

    // BOT Item (FFFE,E000, len=0)
    if pos + 8 > data.len() {
        return Err(CodecError::DecodeFailed("Truncated at BOT".into()));
    }
    let tag = (
        u16::from_le_bytes([data[pos], data[pos + 1]]),
        u16::from_le_bytes([data[pos + 2], data[pos + 3]]),
    );
    pos += 4;
    if tag != (0xFFFE, 0xE000) {
        return Err(CodecError::DecodeFailed(format!(
            "Expected BOT, got {tag:?}"
        )));
    }
    let bot_len =
        u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
    pos += 4;
    if bot_len > 0 {
        pos = pos.saturating_add(bot_len);
    }

    // PS3.5 A.4: "Whether more than one Fragment per Frame is permitted or not
    // is defined per Transfer Syntax." JPEG 2000 permits it, and a Part 1
    // codestream may be split at any byte boundary - so the whole Item stream
    // of the frame has to be joined before the decoder sees it. Returning only
    // the first fragment handed `J2kDecoder` a truncated codestream.
    //
    // Only the requested frame is joined. For a single-frame image every
    // fragment belongs to it (the empty Basic Offset Table above carries no
    // boundaries); with more frames the fragment-to-frame mapping is what
    // identifies a frame, and concatenating across it is the error this
    // decoder's caller is responsible for ruling out.
    let mut codestream = Vec::new();
    loop {
        if pos + 8 > data.len() {
            return Err(CodecError::DecodeFailed("Truncated at fragment".into()));
        }
        let ftag = (
            u16::from_le_bytes([data[pos], data[pos + 1]]),
            u16::from_le_bytes([data[pos + 2], data[pos + 3]]),
        );
        if ftag == (0xFFFE, 0xE0DD) {
            // PS3.5 A.4: the Sequence Delimitation Item closes the value.
            break;
        }
        if ftag != (0xFFFE, 0xE000) {
            return Err(CodecError::DecodeFailed(format!(
                "Expected fragment Item, got {ftag:?}"
            )));
        }
        pos += 4;
        let flen =
            u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if flen == super::vr_widths::UNDEFINED_LENGTH {
            return Err(CodecError::DecodeFailed(
                "Undefined-length fragment Item".into(),
            ));
        }
        if pos + flen > data.len() {
            return Err(CodecError::DecodeFailed(
                "Fragment extends past data".into(),
            ));
        }
        codestream.extend_from_slice(&data[pos..pos + flen]);
        pos += flen;
    }
    if codestream.is_empty() {
        return Err(CodecError::DecodeFailed(
            "Encapsulated PixelData holds no fragment".into(),
        ));
    }
    Ok(codestream)
}

/// Find tag position in DICOM byte slice (Explicit VR LE assumed for search).
///
/// The walk is flat and top-level, but it must still get PAST elements it is
/// not looking for, and two spellings of an element carry no length to step
/// over: an undefined-length sequence (PS3.5 7.5.1) leaves its end to a
/// delimiter, and the delimiter tags themselves are not attributes at all.
/// A walk that adds `12 + 0xFFFFFFFF` for the sentinel leaves the buffer and
/// finds nothing, which reads as "PixelData not found" for a file whose
/// PixelData is a few hundred bytes further on.
#[cfg(test)]
pub(crate) fn find_tag_position(data: &[u8], (target_g, target_e): (u16, u16)) -> Option<usize> {
    let mut pos = if data.len() >= 132 && &data[128..132] == b"DICM" {
        132
    } else {
        0
    };
    // PS3.5 7.1: the attributes this function serves (Pixel Data, Samples per
    // Pixel, Rows, Columns) are TOP-LEVEL. An instance can also carry them
    // inside a sequence - the Icon Image Sequence (0088,0200) of PS3.3
    // C.7.6.1.1.5 holds a complete thumbnail - and a walk that enters the item
    // stream returns the icon's attributes as if they described the image. A
    // native icon then fails the undefined-length check further down, turning
    // a decodable file into a decode error.
    //
    // PS3.5 7.5: an Item closes at (FFFE,E00D) and a Sequence at
    // (FFFE,E0DD). The kind of every open level is tracked so a mismatched
    // delimiter is refused instead of decrementing the wrong level - a bare
    // `saturating_sub` counter let one delimiter close the other kind and then
    // report a nested attribute as top level.
    #[derive(Clone, Copy, PartialEq)]
    enum OpenKind {
        Item,
        Sequence,
    }
    let mut open_kinds: Vec<OpenKind> = Vec::new();
    let mut depth: usize = 0;
    while pos + 4 <= data.len() {
        let g = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let e = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
        // PS3.5 7.5: (FFFE,E000), (FFFE,E00D) and (FFFE,E0DD) carry NO VR,
        // so the four bytes after the tag are a length and not a VR plus a
        // length.
        if g == 0xFFFE {
            if pos + 8 > data.len() {
                return None;
            }
            let item_len =
                u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                    as usize;
            match (e, item_len) {
                (0xE000, super::vr_widths::UNDEFINED_LENGTH) => {
                    depth += 1;
                    open_kinds.push(OpenKind::Item);
                    pos += 8;
                }
                (0xE000, _) => pos = pos.saturating_add(8).saturating_add(item_len),
                // PS3.5 7.5.1: a sequence closes on (FFFE,E0DD) and an item on
                // (FFFE,E00D), and each undefined-length item or sequence opens
                // exactly one level above. Each delimiter closes the level of
                // ITS kind, or a mismatched one is refused.
                (0xE00D | 0xE0DD, _) => {
                    let expected = if e == 0xE00D {
                        OpenKind::Item
                    } else {
                        OpenKind::Sequence
                    };
                    match open_kinds.pop() {
                        Some(kind) if kind == expected => depth -= 1,
                        _ => return None,
                    }
                    pos += 8;
                }
                _ => pos += 8,
            }
            continue;
        }
        if depth == 0 && g == target_g && e == target_e {
            return Some(pos);
        }
        // PS3.5 7.1.2 with 6.2 Table 6.2-1: the width class, from the one
        // table that states it. A 32-bit length is the only form that carries
        // the undefined sentinel, and the sentinel is not a length to step
        // over - the walk enters the item stream instead.
        let Some(value) = super::vr_widths::explicit_value(data, pos + 4, false) else {
            break;
        };
        let header_len = 4 + value.header_len;
        if value.len == super::vr_widths::UNDEFINED_LENGTH {
            pos = pos.saturating_add(header_len);
            depth += 1;
            open_kinds.push(OpenKind::Sequence);
        } else {
            pos = pos.saturating_add(header_len).saturating_add(value.len);
            if !value.len.is_multiple_of(2) {
                pos = pos.saturating_add(1);
            }
        }
    }
    None
}

// -- Encode helpers --------------------------------------------------------

/// The significant bit depth the j2k encoders must be told, validated against
/// the container.
///
/// `J2kLosslessSamples::new` / `J2kLossySamples::new` take the SIGNIFICANT
/// width (`bit_depth`), not the container width: `raw_pixel_bytes_per_sample`
/// (j2k encode/samples.rs) sizes each sample from it. Feeding BitsAllocated
/// wrote a 16-bit codestream for a 12-bit source, and the round-trip then
/// disagreed with the declared BitsStored. DICOM's BitsStored (0028,0101) is
/// exactly that quantity (PS3.5 8.1.1), so it is what the encoders receive -
/// validated, because this is a public encoder and `meta.bits_stored` is
/// caller-supplied.
fn encoder_bit_depth(pixels: &DecodedPixels, meta: &DicomMeta) -> Result<u8, CodecError> {
    let bits_stored = meta.bits_stored;
    if bits_stored == 0 || bits_stored > pixels.bits_allocated {
        return Err(CodecError::EncodeFailed(format!(
            "J2K: BitsStored {bits_stored} is outside 1..=BitsAllocated {} (PS3.5 8.1.1)",
            pixels.bits_allocated
        )));
    }
    // `encoder_samples` repacks BitsStored=8 in a 16-bit container to one byte
    // per sample, so the significant width must round to the same byte count as
    // the buffer that is actually handed to j2k. Anything else is a stride the
    // encoder would read back at the wrong length.
    let buffer_bps = if pixels.bits_allocated == 16 && bits_stored <= 8 {
        1
    } else {
        pixels.bits_allocated.div_ceil(8)
    };
    if bits_stored.div_ceil(8) != buffer_bps {
        return Err(CodecError::EncodeFailed(format!(
            "J2K: BitsStored {bits_stored} does not fill the {}-bit container byte width",
            pixels.bits_allocated
        )));
    }
    Ok(bits_stored)
}

fn encode_lossless(pixels: &DecodedPixels, meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
    let interleaved = encoder_samples(pixels, meta)?;
    let samples = J2kLosslessSamples::new(
        &interleaved,
        pixels.columns as u32,
        pixels.rows as u32,
        pixels.samples_per_pixel as u16,
        encoder_bit_depth(pixels, meta)?,
        // DICOM PixelRepresentation (0028,0103): 1 = signed two's
        // complement. Encoding PR=1 samples as unsigned shifts the
        // values (corpus-proven: 506/626 signed files failed the
        // roundtrip until this became PR-aware).
        meta.pixel_representation == 1,
    )
    .map_err(|e| CodecError::EncodeFailed(format!("j2k: {e}")))?;

    let options = J2kLosslessEncodeOptions::default();
    let encoded: EncodedJ2k = j2k::encode_j2k_lossless(samples, &options)
        .map_err(|e| CodecError::EncodeFailed(format!("j2k encode: {e}")))?;
    Ok(encoded.codestream)
}

fn encode_lossy(pixels: &DecodedPixels, meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
    let interleaved = encoder_samples(pixels, meta)?;
    let samples = J2kLossySamples::new(
        &interleaved,
        pixels.columns as u32,
        pixels.rows as u32,
        pixels.samples_per_pixel as u16,
        encoder_bit_depth(pixels, meta)?,
        // Same PixelRepresentation rule as the lossless path above.
        meta.pixel_representation == 1,
    )
    .map_err(|e| CodecError::EncodeFailed(format!("j2k: {e}")))?;

    let options = J2kLossyEncodeOptions::default();
    let encoded: EncodedLossyJ2k = j2k::encode_j2k_lossy(samples, &options)
        .map_err(|e| CodecError::EncodeFailed(format!("j2k encode: {e}")))?;
    Ok(encoded.codestream)
}

/// The sample bytes the JPEG 2000 encoders take, in the layout they expect.
///
/// `DecodedPixels.data` is PLANAR (plane R for every pixel, then G, then B),
/// which is the decode contract every consumer of this crate shares, while
/// `J2kLosslessSamples::new` / `J2kLossySamples::new` read INTERLEAVED samples
/// (R,G,B per pixel) when spp==3. Handing the planar buffer straight to the
/// encoder fed successive red samples as one pixel's R,G,B: the output had the
/// right channel count and the wrong channel order, so a J2K -> J2K colour
/// transcode came back striped or grey and the codestream was still valid.
/// Monochrome is one plane and needs no conversion.
fn encoder_samples(pixels: &DecodedPixels, meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
    let components = pixels.samples_per_pixel as usize;
    let pixels_per_frame = pixels.rows as usize * pixels.columns as usize;
    let bytes_per_sample = (pixels.bits_allocated as usize).div_ceil(8);
    let frame_bytes = pixels_per_frame
        .checked_mul(components)
        .and_then(|n| n.checked_mul(bytes_per_sample))
        .ok_or_else(|| CodecError::EncodeFailed("J2K: frame size overflow".into()))?;
    // The DECLARED frame count is checked as well as the buffer length. A caller
    // that passes a single frame's bytes with NumberOfFrames=2 produced an
    // instance whose attribute says two frames and whose Pixel Data holds one,
    // which reads as a truncated file - and the length check below cannot see it
    // because the buffer is exactly one frame. A per-frame transcode passes
    // meta.frames = 1.
    if meta.frames > 1 {
        return Err(CodecError::EncodeFailed(format!(
            "J2K: the encoder writes a single frame, but NumberOfFrames is {}: transcode \
             frame by frame",
            meta.frames
        )));
    }
    // This encoder emits ONE codestream, and `encode_pixeldata` wraps exactly
    // that one codestream, so a multi-frame buffer cannot be expressed here.
    // Silently encoding the first frame and reporting success would produce an
    // instance whose NumberOfFrames says N and whose Pixel Data holds one -
    // a file that reads as truncated. A per-frame transcode belongs in the
    // pipeline that owns the frame loop.
    if pixels.data.len() > frame_bytes {
        return Err(CodecError::EncodeFailed(format!(
            "J2K: the encoder writes a single frame, but the buffer holds {} bytes \
             ({frame_bytes} per frame): transcode frame by frame",
            pixels.data.len()
        )));
    }
    // BitsStored=8 in a 16-bit container stores each value in the LOW byte of a
    // 2-byte sample (PS3.5 8.1.1), while j2k's encoder takes one byte per
    // sample at an 8-bit significant width. Feeding the 2-byte buffer straight
    // in desynchronised the stride; repacking preserves each value in the byte
    // width the encoder expects. 12-in-16 is unchanged (still two bytes).
    let repack_to_8 = bytes_per_sample == 2 && meta.bits_stored <= 8;
    if components <= 1 {
        if repack_to_8 {
            return Ok(repack_16to8(&pixels.data));
        }
        return Ok(pixels.data.clone());
    }
    let mut interleaved = Vec::new();
    super::jpeg_baseline::planar_to_interleaved_into(
        &pixels.data,
        components,
        pixels.columns as usize,
        pixels.rows as usize,
        bytes_per_sample,
        &mut interleaved,
    )?;
    if repack_to_8 {
        return Ok(repack_16to8(&interleaved));
    }
    Ok(interleaved)
}

/// Down-pack a 16-bit-container sample buffer to one byte per sample.
///
/// The value lives in the LOW byte of each little-endian 16-bit sample
/// (PS3.5 8.1.1: BitsStored=8 means the high byte is padding), so the repack
/// keeps every low byte in place. Used for both the monochrome clone and the
/// interleaved colour buffer, so the width rule lives in one function.
fn repack_16to8(buffer: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(buffer.len() / 2);
    for chunk in buffer.chunks_exact(2) {
        out.push(chunk[0]);
    }
    out
}

// -- Codec structs ---------------------------------------------------------

/// JPEG 2000 EOC (T.800 A.9.2) and SOD (start of data).
const J2K_MARKER_EOC: u8 = 0xD9;
const J2K_MARKER_SOD: u8 = 0x93;
/// SOT (start of tile-part, T.800 A.4.2).
const J2K_MARKER_SOT: u8 = 0x90;
/// SOC (start of codestream). SOC, EOC and SOD are standalone.
const J2K_MARKER_SOC: u8 = 0x4F;

/// Ceiling on the decoded output of one J2K instance, in bytes (1 GiB).
///
/// The same ceiling the JPEG Baseline and JPEG XL codecs apply, so all three
/// refuse the same sizes. A frame count is as able to exceed it as a single
/// huge frame, which is why the budget is aggregate rather than per frame.
const J2K_DECODE_BUDGET_BYTES: usize = 1024 * 1024 * 1024;

/// Group encapsulated fragments into one codestream per frame, with J2K's own
/// marker grammar.
///
/// PS3.5 A.4: "Whether more than one Fragment per Frame is permitted or not is
/// defined per Transfer Syntax." JPEG 2000 permits it, so a frame may span
/// Items and the boundaries have to come from the bytes when the Basic Offset
/// Table is empty.
///
/// This is NOT the JPEG scanner. JPEG 2000's COM is FF64 (T.800 A.9.2), its
/// tile-part data follows SOT rather than a JPEG segment chain, and its
/// header segments start with SOC/SIZ/COD/QCD rather than SOI/APPn. Reusing
/// the JPEG scanner treated a J2K COM payload containing 0xFFD9 as an EOC and
/// refused a conformant two-frame instance.
fn group_j2k_fragments(
    fragments: Vec<Vec<u8>>,
    bot: Vec<u32>,
    frames: usize,
) -> Result<Vec<Vec<u8>>, CodecError> {
    if bot.len() >= 2 && bot.len() == frames {
        // A usable table names every frame boundary directly; the JPEG
        // grouping is offset arithmetic and has no marker grammar in it, so it
        // is correct for both formats.
        return super::jpeg_baseline::group_fragments_by_frame(fragments, bot, frames);
    }
    if frames <= 1 && bot.len() < 2 {
        return Ok(vec![fragments.into_iter().flatten().collect()]);
    }
    split_j2k_at_codestream_endings(fragments, frames)
}

/// Split a J2K Item stream into `frames` codestreams at their EOC markers.
///
/// Only two things can hold a bare 0xFFD9 in a JPEG 2000 codestream: the COM
/// payload (FF64, length-delimited, T.800 A.9.2) and nothing else - the
/// packet data after SOD is arithmetic-coded and bit-stuffed (A.4.4), and the
/// header segments are length-delimited, so their payloads are skipped by
/// length here too.
fn split_j2k_at_codestream_endings(
    fragments: Vec<Vec<u8>>,
    frames: usize,
) -> Result<Vec<Vec<u8>>, CodecError> {
    /// What the scanner expects next.
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        /// Scanning codestream bytes for 0xFF.
        Code,
        /// Saw 0xFF; the next byte is a marker code.
        AfterMarker,
        /// Waiting for the HIGH byte of a header-segment length.
        LengthHigh,
        /// Waiting for the LOW byte of a header-segment length.
        LengthLow(u8),
        /// Owing `n` payload bytes of the current header segment.
        Payload(usize),
        /// Inside tile-part data (after SOD): arithmetic-coded and bit-stuffed,
        /// so only an EOC ends the codestream here.
        TileData,
        /// Saw 0xFF inside tile data; the next byte decides EOC vs packet byte.
        TileAfterFF,
    }

    let byte_bound = fragments.iter().map(Vec::len).sum::<usize>() / 2;
    let mut out: Vec<Vec<u8>> = Vec::with_capacity(frames.min(byte_bound).min(1024));
    let mut current: Vec<u8> = Vec::new();
    let mut state = State::Code;
    // PS3.5 A.4 pads an Item's Value to an even length; one zero byte after a
    // completed codestream belongs to no codestream.
    let mut skip_pad = false;

    for fragment in fragments {
        // PS3.5 A.4.4: "the last Fragment of a Frame shall contain the end of
        // the codestream". A Fragment is therefore not shared between frames:
        // once a codestream closes, the REST of that Item may only be the pad
        // byte. Without this rule two complete codestreams inside ONE Item
        // produced two outputs and satisfied the frame count, although a reader
        // that trusts the Item table would hand that Item to one frame and never
        // see the second codestream. A frame legitimately spanning SEVERAL Items
        // is unaffected: the guard resets at each Item.
        let mut closed_in_this_fragment = false;
        for &byte in &fragment {
            if skip_pad {
                skip_pad = false;
                if byte == 0x00 {
                    continue;
                }
            }
            if closed_in_this_fragment {
                return Err(CodecError::NonConformantCodestream(
                    "J2K: a codestream ends before its Fragment does; PS3.5 A.4.4 requires the \
                     last Fragment of a Frame to end with the codestream, so one Item cannot \
                     carry two frames"
                        .into(),
                ));
            }
            state = match state {
                State::Payload(remaining) => {
                    current.push(byte);
                    if remaining <= 1 {
                        #[cfg(test)]
                        eprintln!("payload done -> Code at {:02X}", byte);
                        // A header segment's payload is back in the marker
                        // chain; after SOD the caller has already set
                        // TileData, so this only ever returns to Code.
                        State::Code
                    } else {
                        State::Payload(remaining - 1)
                    }
                }
                State::LengthHigh => {
                    current.push(byte);
                    State::LengthLow(byte)
                }
                State::LengthLow(high) => {
                    current.push(byte);
                    let length = (u16::from(high) << 8) | u16::from(byte);
                    if length < 2 {
                        return Err(CodecError::DecodeFailed(format!(
                            "J2K: marker segment declares length {length}, which cannot \
                             cover its own length field"
                        )));
                    }
                    let owed = usize::from(length - 2);
                    if owed == 0 {
                        State::Code
                    } else {
                        State::Payload(owed)
                    }
                }
                State::TileData => {
                    // T.800 A.4.4: the packet data after SOD is arithmetic-coded
                    // and bit-stuffed, so a 0xFF in it never starts a marker
                    // except for the EOC. Routing a stray pair back into the
                    // header grammar desynchronised the scan - a tile-part
                    // ending "00 02 FF 7F FF D9" had its FF 7F read as a marker
                    // with a length field.
                    if byte == 0xFF {
                        State::TileAfterFF
                    } else {
                        current.push(byte);
                        State::TileData
                    }
                }
                State::TileAfterFF => {
                    if byte == J2K_MARKER_EOC {
                        current.push(0xFF);
                        current.push(byte);
                        out.push(std::mem::take(&mut current));
                        skip_pad = true;
                        closed_in_this_fragment = true;
                        State::Code
                    } else if byte == 0xFF {
                        // FF FF inside packet data: keep one and stay ready.
                        current.push(0xFF);
                        State::TileAfterFF
                    } else if byte == J2K_MARKER_SOT {
                        // T.800 A.4.2: a multi-tile-part codestream follows its
                        // tile-part data with another SOT, whose header segments
                        // (a COM inside them) may legally contain 0xFFD9. Reading
                        // the SOT as packet data let such a 0xFFD9 end the frame
                        // inside the NEXT tile-part's header. Consume the SOT
                        // segment by its declared length and resume the header
                        // grammar until the next SOD.
                        current.push(0xFF);
                        current.push(byte);
                        State::LengthHigh
                    } else {
                        // Not an EOC or SOT, so both bytes are packet data.
                        current.push(0xFF);
                        current.push(byte);
                        State::TileData
                    }
                }
                State::AfterMarker => {
                    current.push(0xFF);
                    if byte == 0xFF {
                        // Not a marker code; keep both bytes.
                        State::AfterMarker
                    } else {
                        current.push(byte);
                        match byte {
                            J2K_MARKER_EOC => {
                                out.push(std::mem::take(&mut current));
                                skip_pad = true;
                                // Same A.4.4 guard as the TileAfterFF path: the
                                // rest of this Item may only be the pad byte, so
                                // a second codestream cannot be emitted from it.
                                closed_in_this_fragment = true;
                                State::Code
                            }
                            // T.800 A.9.2: SOC and SOD are standalone markers;
                            // every other marker is followed by a 2-byte length.
                            J2K_MARKER_SOC => State::Code,
                            J2K_MARKER_SOD => State::TileData,
                            // SOT opens a tile-part; its 10-byte segment is
                            // consumed as a header segment and whatever follows
                            // is scanned as markers until SOD. SOT itself needs
                            // no special state: the segment length carries it.
                            _ => State::LengthHigh,
                        }
                    }
                }
                State::Code => {
                    if byte == 0xFF {
                        State::AfterMarker
                    } else {
                        current.push(byte);
                        State::Code
                    }
                }
            };
        }
    }

    if state == State::AfterMarker {
        current.push(0xFF);
    }
    if !current.is_empty() {
        return Err(CodecError::DecodeFailed(format!(
            "{} byte(s) after the last codestream end marker with {} frame(s) declared and \
             {} found",
            current.len(),
            frames,
            out.len()
        )));
    }
    if out.len() != frames {
        return Err(CodecError::DecodeFailed(format!(
            "J2K: {} codestream end marker(s) in the item stream for NumberOfFrames {}: the \
             boundaries cannot be resolved, so the frame count is refused rather than guessed",
            out.len(),
            frames
        )));
    }
    Ok(out)
}

/// Whether the codestream's COD marker declares a multi-component transform
/// (RCT or ICT).
///
/// j2k 0.10 reads the transform from COD (`tile.mct = cod.mct`) and applies
/// its inverse during decode (`direct_plan.rs`), so a transformed codestream
/// yields RGB samples whatever the DICOM PhotometricInterpretation says.
/// `j2k_core::types::Colorspace` carries the Rct/Ict variants but the crate
/// does not re-export the type, so the derived Debug form is the nameable
/// signal: a 3-component codestream with no transform reports `Rgb`, a
/// reversible one `Rct` and an irreversible one `Ict` (j2k parse/mod.rs
/// `infer_colorspace`).
fn codestream_applies_mct(colorspace: &impl core::fmt::Debug) -> bool {
    matches!(format!("{colorspace:?}").as_str(), "Rct" | "Ict")
}

/// Decode an encapsulated DICOM object whose fragments are a JPEG 2000 or
/// HTJ2K codestream. Both share the codestream syntax (ISO/IEC 15444-1 vs
/// -15 differ only in the block coder named by the CAP marker), so one path
/// serves the .90/.91 and .201/.202/.203 transfer syntaxes.
///
/// `uid` is the transfer syntax the instance was stored under, which the codec
/// that called this method knows. It is needed because PS3.5 splits the legal
/// interpretations per UID: YBR_ICT is .91/.203 only and PALETTE COLOR is the
/// lossless UIDs only, so the decision cannot be made from the codestream.
fn decode_j2k_codestream(dicom_bytes: &[u8], uid: &str) -> Result<DecodedPixels, CodecError> {
    // JPEG 2000 accepts a 1-bit codestream (PS3.5 Table 8.2.4-1), which the
    // shared reader's JPEG-LS width rule rejected as unsupported metadata.
    let meta =
        super::meta::parse_meta_with_policy(dicom_bytes, super::meta::BitWidthPolicy::Jpeg2000)?;
    let fragments = super::jpegls::extract_encapsulated_fragments(dicom_bytes, usize::MAX)?;
    let frames = meta.frames.max(1) as usize;

    // Aggregate output budget, checked BEFORE any codestream is decoded. The
    // per-frame dimensions are verified inside the loop, but a frame count is
    // just as able to exceed the budget as a single huge frame: 10,000 matching
    // 512 x 512 16-bit frames retain about 2.44 GiB across the per-plane
    // buffers, and every one of those frames is individually legal. The bound
    // is the widest this decoder can produce (two bytes per sample, three
    // samples per pixel) times the declared frame count.
    let widest_frame = (meta.rows as usize)
        .saturating_mul(meta.columns as usize)
        .saturating_mul(meta.samples_per_pixel as usize)
        .saturating_mul(2);
    let aggregate = widest_frame.saturating_mul(frames);
    if aggregate > J2K_DECODE_BUDGET_BYTES {
        // ResourceLimit, not NonConformantCodestream: these frames are legal.
        return Err(CodecError::ResourceLimit(format!(
            "J2K: {frames} frame(s) of {}x{}x{} need up to {aggregate} bytes of decoded \
             output, above the {J2K_DECODE_BUDGET_BYTES}-byte decode budget",
            meta.columns, meta.rows, meta.samples_per_pixel
        )));
    }

    // PS3.5 A.4: "Whether more than one Fragment per Frame is permitted or not
    // is defined per Transfer Syntax." JPEG 2000 permits it, so fragments must
    // be grouped PER FRAME before decoding - joining across a frame boundary
    // fuses two independent codestreams. The Basic Offset Table is what
    // distinguishes a split frame from a frame boundary (the JPEG Baseline
    // codec's grouping).
    let bot = super::jpegls::extract_basic_offset_table(dicom_bytes);
    let codestreams = group_j2k_fragments(fragments, bot, frames)?;
    if codestreams.len() != frames {
        return Err(CodecError::DecodeFailed(format!(
            "J2K: {} codestream(s) for NumberOfFrames {}",
            codestreams.len(),
            frames
        )));
    }

    let spp = meta.samples_per_pixel as usize;
    let mut bps: Option<usize> = None;
    let mut bits: Option<u8> = None;
    let mut mct: Option<bool> = None;
    // One plane per component. Monochrome writes its single plane directly;
    // colour collects a plane per channel per frame and assembles below, so
    // the buffer is frame-major per plane: all frames of R, then G, then B.
    let mut frame_planes: Vec<Vec<u8>> = (0..spp).map(|_| Vec::new()).collect();
    let mut out: Vec<u8> = Vec::new();

    for (frame, codestream) in codestreams.iter().enumerate() {
        // j2k 0.10 allocation order, checked because the budget above runs on
        // the DECLARED geometry and this constructor is the first thing that
        // touches the codestream itself: `J2kDecoder::new` parses the main and
        // tile-part headers only (j2k-0.10.0/src/j2c/tile/tile_part.rs:79 builds
        // the tile from the COD marker) and allocates no sample buffer; the
        // tile grids and code-block buffers are opened by `decode_into`
        // (j2k-0.10.0/src/j2c/decode/direct_plan.rs), which runs AFTER the
        // dimension, component, precision and stride checks below. The
        // per-frame `vec![0u8; frame_len]` immediately before that call is
        // sized from the VERIFIED codestream geometry, so no allocation here is
        // driven by an unvalidated header.
        let mut decoder = J2kDecoder::new(codestream)
            .map_err(|e| CodecError::DecodeFailed(format!("j2k parse: {e}")))?;
        let info = decoder.info().clone();

        // PS3.5 8.2.4: the codestream's own dimensions must agree with the
        // DICOM Rows/Columns. A mismatch has no conformant interpretation and,
        // left unchecked, the (u16) metadata would be a silently truncated
        // reading of a larger codestream. Checked here, before the frame-sized
        // buffer below is sized from the codestream.
        super::verify_codestream_dims(
            info.dimensions.0,
            info.dimensions.1,
            meta.columns,
            meta.rows,
        )?;

        // Conformance gate: a DICOM object must
        // describe every codestream component via Samples per Pixel (0028,0002).
        // A codestream whose component count differs from SPP has no legal
        // DICOM representation (PS3.3 C.7.6.3.1.1/C.7.6.3.1.2, PS3.5 A.4.4),
        // so any component selection would be arbitrary -> refuse (406), never
        // fall back to a guessed plane.
        let components = info.components as usize;
        if components != spp {
            return Err(CodecError::NonConformantCodestream(format!(
                "J2K codestream has {components} components but SamplesPerPixel={spp}: non-conformant DICOM"
            )));
        }
        // PS3.5 8.2.4: a codestream may carry a multi-component transform
        // (RCT/ICT) in COD, and j2k applies its inverse during decode - so a
        // YBR_FULL object whose codestream still declares a transform yields
        // RGB bytes and must be labelled RGB. Tracked per frame for the label
        // at the end; every frame must agree, as with precision.
        let frame_mct = codestream_applies_mct(&info.colorspace);
        match mct {
            None => mct = Some(frame_mct),
            Some(m) if m != frame_mct => {
                return Err(CodecError::NonConformantCodestream(format!(
                    "J2K frame {frame} changes the multi-component transform; one value for \
                     the whole image is required (PS3.5 8.1.1)"
                )));
            }
            Some(_) => {}
        }
        // PS3.5 8.1.1: one BitsStored for the whole image, so every frame must
        // carry the SAME precision. The container width (`frame_bps`) is not
        // that quantity: 10-bit and 12-bit codestreams both need two bytes, so
        // comparing byte widths accepted a stack whose frames held different
        // bit depths.
        let precision = info.bit_depth;
        match bits {
            None => bits = Some(precision),
            Some(b) if b != precision => {
                // A frame that changes the precision cannot be described by a
                // single BitsStored / HighBit pair (PS3.5 8.1.1).
                return Err(CodecError::NonConformantCodestream(format!(
                    "J2K frame {frame} precision {precision} bits differs from the first frame's {b}"
                )));
            }
            Some(_) => {}
        }
        let frame_bps = (precision.max(8) as usize).div_ceil(8);
        // PS3.5 Table 8.2.4-1 permits BitsAllocated=1, but this decoder asks the
        // engine for Gray8/Rgb8 and therefore PRODUCES eight bits per sample.
        // Reporting the source's 1 while returning 8-bit bytes would describe a
        // bit-packed image that the buffer is not, and every consumer would then
        // read eight pixels per byte. The honest answer is to refuse the case
        // until a packed writer exists - the alternative is metadata that
        // contradicts the data.
        if precision == 1 {
            return Err(CodecError::NonConformantCodestream(
                "J2K: 1-bit codestream; this decoder produces 8-bit samples and refuses to \
                 advertise BitsAllocated=1 for them (PS3.5 Table 8.2.4-1 permits the source)"
                    .into(),
            ));
        }
        // PS3.5 8.1.1: BitsStored (0028,0101) is one value for the whole image,
        // so a frame whose codestream precision disagrees with the DECLARED
        // attribute is a file that contradicts itself. Comparing frames to each
        // other (below) only catches a stack that changes precision midway: a
        // frame agreeing with the first frame but disagreeing with 0028,0101
        // passed, and was then written out with a HighBit derived from the
        // attribute rather than from the data.
        //
        // Only a DECLARED value counts. `parse_meta_with_policy` defaults an
        // absent BitsStored to BitsAllocated, and comparing against that default
        // would reject every 12-bit source whose file simply omits the attribute.
        if meta.bits_stored_from_source && meta.bits_stored != precision {
            return Err(CodecError::NonConformantCodestream(format!(
                "J2K frame {frame} precision {precision} bits disagrees with the declared \
                 BitsStored {} (PS3.5 8.1.1)",
                meta.bits_stored
            )));
        }
        bps.get_or_insert(frame_bps);

        let fmt = match (components, frame_bps) {
            (1, 1) => j2k::PixelFormat::Gray8,
            (3, 1) => j2k::PixelFormat::Rgb8,
            (1, 2) => j2k::PixelFormat::Gray16,
            (3, 2) => j2k::PixelFormat::Rgb16,
            _ => {
                return Err(CodecError::DecodeFailed(format!(
                    "Unsupported J2K format: {components} components, {frame_bps} bytes/sample"
                )));
            }
        };

        // Dimensions were checked equal to the u16 metadata above, so these
        // conversions cannot truncate; they exist to size the buffer without
        // an unchecked `as`.
        let w = usize::try_from(info.dimensions.0)
            .map_err(|_| CodecError::DecodeFailed("J2K width overflow".into()))?;
        let h = usize::try_from(info.dimensions.1)
            .map_err(|_| CodecError::DecodeFailed("J2K height overflow".into()))?;
        let stride = w
            .checked_mul(fmt.bytes_per_pixel())
            .ok_or_else(|| CodecError::DecodeFailed("J2K stride overflow".into()))?;
        let frame_len = h
            .checked_mul(stride)
            .ok_or_else(|| CodecError::DecodeFailed("J2K frame size overflow".into()))?;
        // `decode_into` writes one frame in the j2k engine's own layout, which
        // is INTERLEAVED per pixel; DecodedPixels is planar. Monochrome has one
        // component, so interleaved and planar are the same bytes; colour is
        // decoded into a frame-sized temporary and split below.
        if components == 1 {
            let start = out.len();
            out.resize(start + frame_len, 0);
            decoder
                .decode_into(&mut out[start..], stride, fmt)
                .map_err(|e| CodecError::DecodeFailed(format!("j2k decode: {e}")))?;
            continue;
        }
        let mut frame = vec![0u8; frame_len];
        decoder
            .decode_into(&mut frame, stride, fmt)
            .map_err(|e| CodecError::DecodeFailed(format!("j2k decode: {e}")))?;
        super::jpeg_baseline::interleaved_to_planar_into(
            &frame,
            w,
            h,
            components,
            frame_bps,
            &mut frame_planes,
        )?;
    }

    let bps = bps.ok_or_else(|| CodecError::DecodeFailed("J2K: no frame decoded".into()))?;
    let data: Vec<u8> = if spp == 1 {
        out
    } else {
        // The colour ASSEMBLY is a second full output: the per-channel planes
        // hold one copy and this buffer holds another while the planes are
        // still live, so the peak is about twice the final size. The admission
        // budget above charges two bytes per sample, which is the FINAL output
        // at the widest container - it therefore admits up to 1 GiB of output
        // and permits roughly 1.5 GiB of peak memory for a colour instance. That
        // is the documented trade: the budget caps final output, not peak, and
        // the assembly copy is bounded by the same frame count and geometry.
        // `flatten` reuses the plane allocations' capacity where it can, so this
        // is one allocation rather than a quadratic growth, but it is still a
        // second residence of the data.
        frame_planes.into_iter().flatten().collect()
    };
    Ok(DecodedPixels {
        data,
        rows: meta.rows,
        columns: meta.columns,
        samples_per_pixel: meta.samples_per_pixel,
        // PS3.5 7.1: BitsAllocated is the CONTAINER width - the sample is
        // stored in the next whole number of bytes - while Bits Stored is the
        // meaningful width. A 12-bit codestream decodes into 16-bit samples,
        // so reporting 12 made the buffer look one byte per sample and every
        // size check rejected a perfectly valid image.
        bits_allocated: (bps * 8) as u8,
        // PS3.3 C.7.6.3.1.1: the colour interpretation is fixed by the
        // component count, but the grayscale one is NOT - a MONOCHROME1
        // source keeps its polarity through the decode. Reporting it as
        // MONOCHROME2 did not invert the samples, so the returned value
        // contradicted both the file and the bytes.
        photometric_interpretation: {
            // PS3.5 8.2.4-1 / 8.2.14-1: the accepted interpretation and the
            // label the samples deserve are decided by the shared table, not by
            // a branch here. The table knows that YBR_RCT/YBR_ICT are undone by
            // the codestream's own inverse MCT (so the samples ARE RGB) while
            // YBR_FULL declares no transform and stays Y,Cb,Cr; it also knows
            // YBR_ICT is .91/.203 only and PALETTE COLOR is the lossless UIDs
            // only, which no branch keyed on the interpretation alone can say.
            // The label comes from the shared metadata parser, not a second
            // Explicit-VR walk: the parser already resolved it (defaulting an
            // absent attribute to MONOCHROME2), and a walk here drifted apart
            // from it - reading an undefined-length UN as absent.
            let declared = meta.photometric_interpretation.as_str();
            let resolved = super::photometric::resolve_pi(
                super::photometric::CodecFamily::Jpeg2000,
                uid,
                declared,
                meta.samples_per_pixel,
            )?;
            // PS3.5 8.2.4-1: YBR_RCT / YBR_ICT name a codestream that applies a
            // multi-component transform; the samples are RGB only because the
            // decoder UNDID it. The table therefore resolves such a label to
            // RGB, so the contradiction has to be tested on the DECLARED label:
            // one that declares a transform while the codestream carries none
            // (mct == false) yields raw Y,Cb,Cr, and neither the resolved RGB
            // nor the declared label is the truth. Refuse rather than guess.
            if mct == Some(false) && (declared == "YBR_RCT" || declared == "YBR_ICT") {
                return Err(CodecError::NonConformantCodestream(format!(
                    "J2K: {declared} declares a multi-component transform but the codestream \
                     carries none (COD has no RCT/ICT)"
                )));
            }
            // The codestream's own COD marker decides whether the samples came
            // back RGB: j2k applies the inverse RCT/ICT during decode, so a
            // YBR_FULL object whose codestream still declares a transform is
            // RGB in the buffer and must not stay labelled YBR_FULL.
            if mct == Some(true) && resolved == "YBR_FULL" {
                "RGB".to_string()
            } else {
                resolved.to_string()
            }
        },
    })
}

/// Pure-Rust JPEG 2000 Lossless codec (5/3 reversible wavelet).
pub struct Jpeg2000NativeLosslessCodec;

impl DicomCodec for Jpeg2000NativeLosslessCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::JPEG2000_LOSSLESS
    }

    fn name(&self) -> &'static str {
        "JPEG 2000 Lossless (j2k-native)"
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        decode_j2k_codestream(dicom_bytes, ts_uid::JPEG2000_LOSSLESS)
    }

    fn encode(&self, pixels: &DecodedPixels, meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        encode_lossless(pixels, meta)
    }

    fn encode_pixeldata(
        &self,
        pixels: &DecodedPixels,
        meta: &DicomMeta,
    ) -> Result<Vec<u8>, CodecError> {
        let compressed = self.encode(pixels, meta)?;
        Ok(crate::codec::build_encapsulated_pixeldata(&compressed))
    }
}

/// Pure-Rust JPEG 2000 Lossy codec (9/7 irreversible wavelet).
///
/// No quality knob: j2k 0.10 exposes PSNR/rate targets, not a 0..1
/// quality scale, so the dead `quality` field was removed (KISS) -
/// `J2kLossyEncodeOptions::default()` drives the encoder.
pub struct Jpeg2000NativeLossyCodec;

impl DicomCodec for Jpeg2000NativeLossyCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::JPEG2000_LOSSY
    }

    fn name(&self) -> &'static str {
        "JPEG 2000 Lossy (j2k-native)"
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        // Decode path is the same for lossy and lossless - j2k auto-detects
        // the wavelet and the MCT from COD. The UID is passed as the LOSSY one
        // because PS3.5 8.2.4-1 permits YBR_ICT there and not under .90.
        decode_j2k_codestream(dicom_bytes, ts_uid::JPEG2000_LOSSY)
    }

    fn encode(&self, pixels: &DecodedPixels, meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        encode_lossy(pixels, meta)
    }

    fn encode_pixeldata(
        &self,
        pixels: &DecodedPixels,
        meta: &DicomMeta,
    ) -> Result<Vec<u8>, CodecError> {
        let compressed = self.encode(pixels, meta)?;
        Ok(crate::codec::build_encapsulated_pixeldata(&compressed))
    }
}

/// HTJ2K Lossless (1.2.840.10008.1.2.4.201) - decode-only.
///
/// Decode-only because this build ships no HT block encoder: the scalar
/// j2k encoder emits cleanup-pass-only codestreams that no reader treats as
/// lossless HT. Announcing it for encode would promise a transfer syntax the
/// binary cannot deliver (`decode_only` keeps it out of transferCapabilities).
pub struct Htj2kLosslessCodec;

impl DicomCodec for Htj2kLosslessCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::HTJ2K_LOSSLESS
    }

    fn name(&self) -> &'static str {
        "HTJ2K Lossless (j2k-native)"
    }

    fn decode_only(&self) -> bool {
        true
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        decode_j2k_codestream(dicom_bytes, ts_uid::HTJ2K_LOSSLESS)
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::UnsupportedTransferSyntax(
            ts_uid::HTJ2K_LOSSLESS.to_string(),
        ))
    }
}

/// HTJ2K Lossless with RPCL options (1.2.840.10008.1.2.4.202) - decode-only.
///
/// The RPCL progression order is a codestream property the decoder reads from
/// the COD marker, so the decode path is identical to the plain lossless form.
pub struct Htj2kLosslessRpclCodec;

impl DicomCodec for Htj2kLosslessRpclCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::HTJ2K_LOSSLESS_RPCL
    }

    fn name(&self) -> &'static str {
        "HTJ2K Lossless RPCL (j2k-native)"
    }

    fn decode_only(&self) -> bool {
        true
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        decode_j2k_codestream(dicom_bytes, ts_uid::HTJ2K_LOSSLESS_RPCL)
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::UnsupportedTransferSyntax(
            ts_uid::HTJ2K_LOSSLESS_RPCL.to_string(),
        ))
    }
}

/// HTJ2K Lossy (1.2.840.10008.1.2.4.203) - decode-only.
///
/// Same decode path as the lossless variants: the irreversible 9/7 transform
/// is a codestream property, not a decoder choice.
pub struct Htj2kLossyCodec;

impl DicomCodec for Htj2kLossyCodec {
    fn transfer_syntax_uid(&self) -> &'static str {
        ts_uid::HTJ2K_LOSSY
    }

    fn name(&self) -> &'static str {
        "HTJ2K Lossy (j2k-native)"
    }

    fn decode_only(&self) -> bool {
        true
    }

    fn decode(&self, dicom_bytes: &[u8]) -> Result<DecodedPixels, CodecError> {
        decode_j2k_codestream(dicom_bytes, ts_uid::HTJ2K_LOSSY)
    }

    fn encode(&self, _pixels: &DecodedPixels, _meta: &DicomMeta) -> Result<Vec<u8>, CodecError> {
        Err(CodecError::UnsupportedTransferSyntax(
            ts_uid::HTJ2K_LOSSY.to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal explicit-VR DICOM: preamble + (0028,0002) US + (0028,0004) CS +
    /// Rows + Columns + encapsulated Pixel Data built from a raw J2K
    /// codestream. Rows/Columns are read from the codestream itself, so every
    /// call site stays a one-liner and the decode dims gate sees a match.
    fn wrap_j2k(pi: &str, spp: u16, codestream: &[u8]) -> Vec<u8> {
        let info = J2kDecoder::new(codestream)
            .expect("a valid test codestream")
            .info()
            .clone();
        let rows = u16::try_from(info.dimensions.1).expect("test geometry fits u16");
        let cols = u16::try_from(info.dimensions.0).expect("test geometry fits u16");
        let pixeldata = crate::codec::build_encapsulated_pixeldata(codestream);
        wrap_j2k_frames(pi, spp, rows, cols, 1, &pixeldata)
    }

    /// The same wrapper with explicit Rows/Columns/NumberOfFrames and a
    /// caller-built encapsulated Pixel Data value (for multi-frame and
    /// deliberately-mismatched dims fixtures).
    fn wrap_j2k_frames(
        pi: &str,
        spp: u16,
        rows: u16,
        cols: u16,
        frames: u32,
        pixeldata: &[u8],
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&[0u8; 128]);
        buf.extend_from_slice(b"DICM");
        // PS3.5 6.2: every element's VR comes from the data dictionary, never
        // from a literal beside the tag - (0028,0008) is IS, not US.
        crate::codec::append_explicit_le_element(&mut buf, (0x0028, 0x0002), &spp.to_le_bytes());
        crate::codec::append_explicit_le_element(&mut buf, (0x0028, 0x0004), pi.as_bytes());
        crate::codec::append_explicit_le_element(&mut buf, (0x0028, 0x0010), &rows.to_le_bytes());
        crate::codec::append_explicit_le_element(&mut buf, (0x0028, 0x0011), &cols.to_le_bytes());
        crate::codec::append_explicit_le_element(
            &mut buf,
            (0x0028, 0x0008),
            frames.to_string().as_bytes(),
        );
        // (7FE0,0010) OB - encapsulated pixel data (caller-built)
        buf.extend_from_slice(pixeldata);
        buf
    }

    /// [`wrap_j2k`] with BitsAllocated / BitsStored written BEFORE the Pixel
    /// Data, where PS3.5 A.4.4 puts them. Appending the pair after the
    /// encapsulated value worked only because the metadata walker tolerates an
    /// out-of-order stream; a reader that stops at Pixel Data (the last
    /// element) would read them as absent and default BitsStored to
    /// BitsAllocated, silently undoing the very precision the test asserts.
    fn wrap_j2k_with_bits(
        pi: &str,
        spp: u16,
        codestream: &[u8],
        bits_allocated: u16,
        bits_stored: u16,
    ) -> Vec<u8> {
        let info = J2kDecoder::new(codestream)
            .expect("a valid test codestream")
            .info()
            .clone();
        let rows = u16::try_from(info.dimensions.1).expect("test geometry fits u16");
        let cols = u16::try_from(info.dimensions.0).expect("test geometry fits u16");
        let mut buf = Vec::new();
        buf.extend_from_slice(&[0u8; 128]);
        buf.extend_from_slice(b"DICM");
        crate::codec::append_explicit_le_element(&mut buf, (0x0028, 0x0002), &spp.to_le_bytes());
        crate::codec::append_explicit_le_element(&mut buf, (0x0028, 0x0004), pi.as_bytes());
        crate::codec::append_explicit_le_element(&mut buf, (0x0028, 0x0010), &rows.to_le_bytes());
        crate::codec::append_explicit_le_element(&mut buf, (0x0028, 0x0011), &cols.to_le_bytes());
        crate::codec::append_explicit_le_element(&mut buf, (0x0028, 0x0008), b"1");
        crate::codec::append_explicit_le_element(
            &mut buf,
            (0x0028, 0x0100),
            &bits_allocated.to_le_bytes(),
        );
        crate::codec::append_explicit_le_element(
            &mut buf,
            (0x0028, 0x0101),
            &bits_stored.to_le_bytes(),
        );
        // (7FE0,0010) OB - encapsulated pixel data, LAST (PS3.5 A.4.4).
        buf.extend_from_slice(&crate::codec::build_encapsulated_pixeldata(codestream));
        buf
    }

    fn encode_j2k(data: &[u8], w: u32, h: u32, comps: u16, bits: u8, signed: bool) -> Vec<u8> {
        let samples =
            J2kLosslessSamples::new(data, w, h, comps, bits, signed).expect("j2k samples");
        let encoded = j2k::encode_j2k_lossless(samples, &J2kLosslessEncodeOptions::default())
            .expect("j2k encode");
        encoded.codestream
    }

    /// Encode WITHOUT a multiple-component transform.
    ///
    /// `J2kLosslessEncodeOptions::default()` sets `ReversibleTransform::Rct53`
    /// (j2k-0.10.0/src/encode/contracts.rs:194), so the encoder itself applies
    /// an RCT and the decode hands back RGB. A YBR_FULL DICOM object declares no
    /// transform, so exercising that path needs the encoder told the same thing -
    /// otherwise the fixture tests the RCT path while claiming to test the
    /// no-transform one.
    fn encode_j2k_no_mct(data: &[u8], w: u32, h: u32, comps: u16, bits: u8) -> Vec<u8> {
        let samples = J2kLosslessSamples::new(data, w, h, comps, bits, false).expect("j2k samples");
        let mut options = J2kLosslessEncodeOptions::default();
        options.reversible_transform = j2k::ReversibleTransform::None53;
        let encoded = j2k::encode_j2k_lossless(samples, &options).expect("j2k encode");
        encoded.codestream
    }

    /// PS3.5 Table 8.2.4-1 permits YBR_FULL for JPEG 2000 BOTH as Lossless
    /// (.90) and as Lossy (.91), and Table 8.2.14-1 extends that to all three
    /// HTJ2K UIDs - the earlier reading that YBR_FULL was lossless-only was
    /// wrong.
    ///
    /// The j2k engine declares no multiple-component transform for such a
    /// codestream, so it returns Y, Cb and Cr UNCHANGED: the fixture's
    /// Y=100, Cb=Cr=128 comes back as the planes [100,128,128]. Two things
    /// therefore follow, and this test pins both:
    ///
    /// - the samples must be exposed as YBR_FULL, not silently relabelled RGB
    ///   (relabelling puts Cb in green and Cr in blue - a colour shift with no
    ///   error anywhere);
    /// - the planes must pass through untouched, because converting them is the
    ///   transcode pipeline's job (`color_space::convert_color_space`), which
    ///   also owns the 8-bit-only restriction.
    #[test]
    fn a_ybr_full_codestream_is_preserved_as_ybr_full_for_both_j2k_uids() {
        let (w, h) = (4u32, 4u32);
        let plane = (w * h) as usize;
        let mut ybr = Vec::with_capacity(plane * 3);
        for _ in 0..plane {
            ybr.push(100u8); // Y
            ybr.push(128u8); // Cb
            ybr.push(128u8); // Cr
        }
        let codestream = encode_j2k_no_mct(&ybr, w, h, 3, 8);
        let dicom = wrap_j2k("YBR_FULL", 3, &codestream);

        for codec in [
            &Jpeg2000NativeLosslessCodec as &dyn DicomCodec,
            &Jpeg2000NativeLossyCodec as &dyn DicomCodec,
            &Htj2kLosslessCodec as &dyn DicomCodec,
            &Htj2kLosslessRpclCodec as &dyn DicomCodec,
            &Htj2kLossyCodec as &dyn DicomCodec,
        ] {
            let px = codec
                .decode(&dicom)
                .unwrap_or_else(|e| panic!("{} must accept YBR_FULL: {e}", codec.name()));
            assert_eq!(
                px.photometric_interpretation,
                "YBR_FULL",
                "{} must report YBR_FULL, not relabel the planes RGB",
                codec.name()
            );
            assert_eq!(
                px.data,
                // DecodedPixels is PLANAR (all Y, then all Cb, then all Cr) while
                // the fixture above is interleaved, so the expected value is the
                // same three constants regrouped rather than zipped per pixel.
                [vec![100u8; plane], vec![128u8; plane], vec![128u8; plane]].concat(),
                "{} must pass the Y, Cb, Cr planes through untouched",
                codec.name()
            );
        }
    }

    /// B1: a YBR_FULL object whose codestream actually applies RCT/ICT yields
    /// RGB after j2k's inverse transform, so it must be labelled RGB - not
    /// YBR_FULL, which would put Cb in green and Cr in blue.
    #[test]
    fn a_ybr_full_codestream_with_a_transform_is_labelled_rgb() {
        let (w, h) = (4u32, 4u32);
        let plane = (w * h) as usize;
        let mut rgb = Vec::with_capacity(plane * 3);
        for _ in 0..plane {
            rgb.push(10u8);
            rgb.push(100u8);
            rgb.push(200u8);
        }
        // `encode_j2k` uses the default Rct53 transform, so the codestream
        // carries an RCT while the DICOM header says YBR_FULL (no transform).
        let codestream = encode_j2k(&rgb, w, h, 3, 8, false);
        let dicom = wrap_j2k("YBR_FULL", 3, &codestream);
        let px = Jpeg2000NativeLosslessCodec
            .decode(&dicom)
            .expect("YBR_FULL with a transform decodes to RGB");
        assert_eq!(px.photometric_interpretation, "RGB");
        assert_eq!(px.samples_per_pixel, 3);
    }

    /// PS3.5 8.2.4-1: YBR_RCT / YBR_ICT NAME a codestream that applies a
    /// multi-component transform. A no-transform codestream under such a label
    /// contradicts itself: the buffer holds raw Y,Cb,Cr and neither RGB nor the
    /// declared label is the truth - so the decoder refuses rather than guess.
    #[test]
    fn a_ybr_rct_label_without_a_transform_is_refused() {
        let (w, h) = (4u32, 4u32);
        let plane = (w * h) as usize;
        let mut ybr = Vec::with_capacity(plane * 3);
        for _ in 0..plane {
            ybr.push(100u8);
            ybr.push(128u8);
            ybr.push(128u8);
        }
        // `encode_j2k_no_mct` writes COD with no RCT/ICT, so the codestream
        // carries no transform while the header declares YBR_RCT (one did).
        let codestream = encode_j2k_no_mct(&ybr, w, h, 3, 8);
        let dicom = wrap_j2k("YBR_RCT", 3, &codestream);
        let err = Jpeg2000NativeLosslessCodec
            .decode(&dicom)
            .expect_err("YBR_RCT without a transform must be refused");
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "got {err:?}"
        );
        assert!(
            err.to_string().contains("YBR_RCT"),
            "the refusal names the interpretation: {err}"
        );
    }

    /// A5: the encoder takes BitsStored as the significant width, not
    /// BitsAllocated. A 12-bit source in a 16-bit container must encode a
    /// 12-bit codestream whose decode round-trips - encoding at 16 significant
    /// bits wrote a codestream that then disagreed with BitsStored=12.
    #[test]
    fn the_encoder_uses_bits_stored_as_the_significant_width() {
        let (w, h) = (4u32, 4u32);
        let vals: Vec<u16> = vec![
            0, 1, 2, 3, 100, 1000, 2048, 4095, 8, 9, 10, 11, 12, 13, 14, 15,
        ];
        let data: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        let pixels = DecodedPixels {
            data,
            rows: h as u16,
            columns: w as u16,
            samples_per_pixel: 1,
            bits_allocated: 16,
            photometric_interpretation: "MONOCHROME2".into(),
        };
        let meta = DicomMeta {
            rows: h as u16,
            columns: w as u16,
            samples_per_pixel: 1,
            bits_allocated: 16,
            bits_stored: 12,
            bits_stored_from_source: true,
            photometric_interpretation: "MONOCHROME2".into(),
            planar_configuration: None,
            pixel_representation: 0,
            frames: 1,
        };
        let codestream = encode_lossless(&pixels, &meta).expect("encode");
        // Assert the ENCODER header precision directly: the codestream the
        // encoder wrote must carry 12 significant bits, not the 16-bit
        // container width. The round-trip below then decodes it under
        // BitsStored=12, which PS3.5 8.1.1 requires to agree.
        assert_eq!(
            J2kDecoder::new(&codestream)
                .expect("a valid codestream")
                .info()
                .bit_depth,
            12,
            "the encoder header must carry BitsStored, not BitsAllocated"
        );
        let dicom = wrap_j2k_with_bits("MONOCHROME2", 1, &codestream, 16, 12);
        let back = Jpeg2000NativeLosslessCodec
            .decode(&dicom)
            .expect("a 12-bit codestream under BitsStored=12 decodes");
        assert_eq!(back.bits_allocated, 16, "container width");
        assert_eq!(back.data, pixels.data, "12-bit values round-trip");

        // 16/16 still round-trips too.
        let meta16 = DicomMeta {
            bits_stored: 16,
            ..meta.clone()
        };
        let codestream = encode_lossless(&pixels, &meta16).expect("encode");
        assert_eq!(
            J2kDecoder::new(&codestream)
                .expect("a valid codestream")
                .info()
                .bit_depth,
            16,
            "a 16-bit source encodes a 16-bit header"
        );
        let dicom = wrap_j2k_with_bits("MONOCHROME2", 1, &codestream, 16, 16);
        let back = Jpeg2000NativeLosslessCodec
            .decode(&dicom)
            .expect("a 16-bit codestream under BitsStored=16 decodes");
        assert_eq!(back.data, pixels.data, "16-bit values round-trip");
    }

    /// T3: the decoder takes PhotometricInterpretation from the shared metadata
    /// parser, not from a second Explicit-VR walk. A MONOCHROME1 source whose
    /// PhotometricInterpretation is stored as an undefined-length UN (value in
    /// the Item stream, which the old walk read as absent and defaulted to
    /// MONOCHROME2) must still decode as MONOCHROME1 - inverting it would flip
    /// the display polarity for every consumer that trusted the returned value.
    #[test]
    fn a_monochrome1_source_with_a_un_stored_pi_decodes_as_monochrome1() {
        let (w, h) = (4u32, 4u32);
        let data: Vec<u8> = (0..(w * h)).map(|i| i as u8).collect();
        let codestream = encode_j2k(&data, w, h, 1, 8, false);
        let pixeldata = crate::codec::build_encapsulated_pixeldata(&codestream);
        let info = J2kDecoder::new(&codestream)
            .expect("a valid test codestream")
            .info()
            .clone();
        let rows = u16::try_from(info.dimensions.1).expect("test geometry fits u16");
        let cols = u16::try_from(info.dimensions.0).expect("test geometry fits u16");

        let mut dicom = Vec::new();
        dicom.extend_from_slice(&[0u8; 128]);
        dicom.extend_from_slice(b"DICM");
        crate::codec::append_explicit_le_element(&mut dicom, (0x0028, 0x0002), &1u16.to_le_bytes());
        // (0028,0004) UN undefined length: the value is a Sequence of Items.
        dicom.extend_from_slice(&0x0028u16.to_le_bytes());
        dicom.extend_from_slice(&0x0004u16.to_le_bytes());
        dicom.extend_from_slice(b"UN");
        dicom.extend_from_slice(&[0u8, 0u8]); // reserved
        dicom.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        dicom.extend_from_slice(&0xFFFEu16.to_le_bytes());
        dicom.extend_from_slice(&0xE000u16.to_le_bytes());
        dicom.extend_from_slice(&12u32.to_le_bytes());
        dicom.extend_from_slice(b"MONOCHROME1 ");
        dicom.extend_from_slice(&0xFFFEu16.to_le_bytes());
        dicom.extend_from_slice(&0xE0DDu16.to_le_bytes());
        dicom.extend_from_slice(&0u32.to_le_bytes());
        crate::codec::append_explicit_le_element(&mut dicom, (0x0028, 0x0010), &rows.to_le_bytes());
        crate::codec::append_explicit_le_element(&mut dicom, (0x0028, 0x0011), &cols.to_le_bytes());
        dicom.extend_from_slice(&pixeldata);

        let px = Jpeg2000NativeLosslessCodec
            .decode(&dicom)
            .expect("a MONOCHROME1 source decodes");
        assert_eq!(
            px.photometric_interpretation, "MONOCHROME1",
            "the polarity must survive the decode"
        );
    }

    /// PS3.5 Table 8.2.4-1 lists YBR_ICT for the LOSSY UIDs only (.91 / .203).
    /// Accepting it under .90 would present inverse-ICT samples that the
    /// encoder was never allowed to produce, so the per-UID distinction has to
    /// be enforced rather than keyed on the interpretation alone.
    #[test]
    fn ybr_ict_is_accepted_for_the_lossy_uid_and_refused_for_the_lossless_one() {
        let (w, h) = (4u32, 4u32);
        let plane = (w * h) as usize;
        let mut rgb = Vec::with_capacity(plane * 3);
        for _ in 0..plane {
            rgb.push(10u8);
            rgb.push(100u8);
            rgb.push(200u8);
        }
        let codestream = encode_j2k(&rgb, w, h, 3, 8, false);
        let dicom = wrap_j2k("YBR_ICT", 3, &codestream);
        assert!(
            Jpeg2000NativeLossyCodec.decode(&dicom).is_ok(),
            ".91 permits YBR_ICT"
        );
        let err = Jpeg2000NativeLosslessCodec
            .decode(&dicom)
            .expect_err(".90 must refuse YBR_ICT");
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "got {err:?}"
        );
        assert!(
            err.to_string().contains("YBR_ICT"),
            "the refusal names the interpretation: {err}"
        );
    }

    /// PS3.5 Table 8.2.4-1: PALETTE COLOR is listed for the LOSSLESS UIDs only,
    /// so the same codestream is legal under .90 and illegal under .91.
    #[test]
    fn palette_color_is_accepted_for_the_lossless_uid_and_refused_for_the_lossy_one() {
        let (w, h) = (4u32, 4u32);
        let plane = (w * h) as usize;
        let indices: Vec<u8> = (0..plane).map(|i| (i % 7) as u8).collect();
        let codestream = encode_j2k(&indices, w, h, 1, 8, false);
        let dicom = wrap_j2k("PALETTE COLOR", 1, &codestream);
        assert!(
            Jpeg2000NativeLosslessCodec.decode(&dicom).is_ok(),
            ".90 permits PALETTE COLOR"
        );
        let err = Jpeg2000NativeLossyCodec
            .decode(&dicom)
            .expect_err(".91 must refuse PALETTE COLOR");
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "got {err:?}"
        );
    }

    /// PS3.3 C.7.6.3.1.2: PALETTE COLOR samples are INDICES, and the colour
    /// comes from the Red/Green/Blue Palette Color Lookup Table. The decoder
    /// cannot apply the table (it reads pixel data, not the LUT), so it returns
    /// the indices LABELLED as PALETTE COLOR and the transcode pipeline's
    /// `apply_palette_color_lut` converts them. Labelling them MONOCHROME2 drew
    /// the index number as luminance; refusing them blocked every palettised
    /// image even though the consumer exists.
    #[test]
    fn a_palette_color_codestream_returns_indices_labelled_for_the_lut() {
        let (w, h) = (4u32, 4u32);
        let plane = (w * h) as usize;
        let indices: Vec<u8> = (0..plane).map(|i| (i % 7) as u8).collect();
        let codestream = encode_j2k(&indices, w, h, 1, 8, false);
        let dicom = wrap_j2k("PALETTE COLOR", 1, &codestream);
        let px = Jpeg2000NativeLosslessCodec
            .decode(&dicom)
            .expect("a palettised codestream decodes to its indices");
        assert_eq!(
            px.photometric_interpretation, "PALETTE COLOR",
            "the indices must be labelled PALETTE COLOR so the LUT consumer runs"
        );
        assert_eq!(px.samples_per_pixel, 1, "indices are one sample per pixel");
        assert_eq!(
            px.data, indices,
            "the decoded samples are the stored indices, unchanged"
        );
    }

    /// A plain RGB source still decodes: the new gate must not refuse the
    /// honest case. Without this, "refuse everything colour" would pass the
    /// two tests above.
    #[test]
    fn an_rgb_codestream_still_decodes_as_rgb() {
        let (w, h) = (4u32, 4u32);
        let plane = (w * h) as usize;
        let mut rgb = Vec::with_capacity(plane * 3);
        for i in 0..plane {
            rgb.push(10u8);
            rgb.push(100u8);
            rgb.push(200u8 + i as u8);
        }
        let codestream = encode_j2k(&rgb, w, h, 3, 8, false);
        let dicom = wrap_j2k("RGB", 3, &codestream);
        let px = Jpeg2000NativeLosslessCodec
            .decode(&dicom)
            .expect("a conformant RGB codestream decodes");
        assert_eq!(px.photometric_interpretation, "RGB");
        assert_eq!(px.data[0], 10);
        assert_eq!(px.data[plane], 100);
        assert_eq!(px.data[2 * plane], 200);
    }

    /// T1: the ENCODE boundary takes INTERLEAVED samples, `DecodedPixels` is
    /// planar. Feeding planar bytes straight in fed successive red samples as
    /// one pixel's R,G,B - a valid codestream with the wrong channel order.
    /// Distinct per-channel values make the swap observable.
    #[test]
    fn planar_decode_reencodes_to_the_same_interleaved_samples() {
        let (w, h) = (4u32, 4u32);
        let plane = (w * h) as usize;
        // Distinct constants per channel: any rotation or interleave mistake
        // moves 10/100/200 into the wrong plane.
        let mut planar = Vec::with_capacity(plane * 3);
        planar.extend(std::iter::repeat_n(10u8, plane)); // R
        planar.extend(std::iter::repeat_n(100u8, plane)); // G
        planar.extend(std::iter::repeat_n(200u8, plane)); // B
        let pixels = DecodedPixels {
            data: planar,
            rows: h as u16,
            columns: w as u16,
            samples_per_pixel: 3,
            bits_allocated: 8,
            photometric_interpretation: "RGB".into(),
        };
        let meta = DicomMeta {
            rows: h as u16,
            columns: w as u16,
            samples_per_pixel: 3,
            bits_allocated: 8,
            bits_stored: 8,
            bits_stored_from_source: true,
            photometric_interpretation: "RGB".into(),
            planar_configuration: Some(0),
            pixel_representation: 0,
            frames: 1,
        };
        let codestream = encode_lossless(&pixels, &meta).expect("encode");
        let dicom = wrap_j2k("RGB", 3, &codestream);
        let back = Jpeg2000NativeLosslessCodec.decode(&dicom).expect("decode");
        let n = (w * h) as usize;
        for plane_index in 0..3 {
            let expected = [10u8, 100, 200][plane_index];
            let actual = back.data[plane_index * n];
            assert_eq!(
                actual, expected,
                "plane {plane_index} came back {actual}, expected {expected}"
            );
        }
    }

    /// Every truncation of the PixelData header must return Ok or Err, never
    /// an index-out-of-bounds panic. The length reads after the VR/reserved
    /// bytes used to index the buffer without checking the slice end. A cut
    /// past the fragment is still a valid extraction, so Ok is acceptable per
    /// cut - the property under test is "no panic", plus that the full buffer
    /// decodes and some cut is an error (so the loop is not vacuous).
    ///
    /// The walk is exercised through BOTH readers: the test-only extractor and
    /// the production decoder. Testing only the extractor left the decode path
    /// (the one a request actually reaches) with no truncation coverage at all,
    /// so a panic there would have shipped.
    #[test]
    fn a_truncated_pixel_data_header_is_an_error_not_a_panic() {
        let codestream = encode_j2k(&[0u8; 4], 2, 2, 1, 8, false);
        let full = wrap_j2k("MONOCHROME2", 1, &codestream);
        assert!(
            extract_codestream(&full).is_ok(),
            "the full buffer extracts"
        );
        assert!(
            Jpeg2000NativeLosslessCodec.decode(&full).is_ok(),
            "the full buffer decodes"
        );

        let mut saw_err = false;
        let mut decode_ok = 0usize;
        for cut in 0..full.len() {
            let truncated = &full[..cut];
            match extract_codestream(truncated) {
                Ok(_) => {}
                Err(_) => saw_err = true,
            }
            // The production path must also survive every cut without a panic.
            if Jpeg2000NativeLosslessCodec.decode(truncated).is_ok() {
                decode_ok += 1;
            }
        }
        assert!(saw_err, "at least one truncation must be an error");
        assert!(
            decode_ok < full.len(),
            "some truncation must be refused by the production decoder too"
        );
    }

    /// A 5-component MONOCHROME codestream with SPP=1 has no legal DICOM
    /// representation (PS3.3 C.7.6.3.1.2) -> the codec refuses instead of
    /// guessing a plane (component 0 would be an arbitrary choice).
    #[test]
    fn decode_five_component_monochrome_refused() {
        let (w, h) = (8u32, 8u32);
        let comps = 5u16;
        let plane = (w * h) as usize;
        let data = vec![0u8; plane * comps as usize];
        let codestream = encode_j2k(&data, w, h, comps, 8, false);
        let dicom = wrap_j2k("MONOCHROME2", 1, &codestream);
        let err = Jpeg2000NativeLosslessCodec.decode(&dicom).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, CodecError::NonConformantCodestream(_)));
        assert!(msg.contains("5 components"));
        assert!(msg.contains("SamplesPerPixel=1"));
    }

    /// A color (RGB, SPP=3) header with a 5-component codestream is refused
    /// by the same mismatch gate (5 != 3).
    #[test]
    fn decode_five_component_color_refused() {
        let (w, h) = (4u32, 4u32);
        let comps = 5u16;
        let plane = (w * h) as usize;
        let data = vec![7u8; plane * comps as usize];
        let codestream = encode_j2k(&data, w, h, comps, 8, false);
        let dicom = wrap_j2k("RGB", 3, &codestream);
        let err = Jpeg2000NativeLosslessCodec.decode(&dicom).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, CodecError::NonConformantCodestream(_)));
        assert!(msg.contains("5 components"));
        assert!(msg.contains("SamplesPerPixel=3"));
    }

    /// Header-side mismatch: a 3-component codestream with SPP=1 is refused
    /// (3 != 1).
    #[test]
    fn decode_three_component_monochrome_refused() {
        let (w, h) = (4u32, 4u32);
        let data = vec![0u8; (w * h * 3) as usize];
        let codestream = encode_j2k(&data, w, h, 3, 8, false);
        let dicom = wrap_j2k("MONOCHROME2", 1, &codestream);
        let err = Jpeg2000NativeLosslessCodec.decode(&dicom).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, CodecError::NonConformantCodestream(_)));
        assert!(msg.contains("3 components"));
        assert!(msg.contains("SamplesPerPixel=1"));
    }

    /// Header-side mismatch: a 1-component codestream with SPP=3 is refused
    /// (1 != 3).
    #[test]
    fn decode_single_component_color_refused() {
        let (w, h) = (4u32, 4u32);
        let data = vec![1u8; (w * h) as usize];
        let codestream = encode_j2k(&data, w, h, 1, 8, false);
        let dicom = wrap_j2k("RGB", 3, &codestream);
        let err = Jpeg2000NativeLosslessCodec.decode(&dicom).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, CodecError::NonConformantCodestream(_)));
        assert!(msg.contains("1 components"));
        assert!(msg.contains("SamplesPerPixel=3"));
    }

    /// PS3.5 8.1.1: BitsStored (0028,0101) is one value for the whole image, so
    /// a codestream whose precision disagrees with the DECLARED attribute is a
    /// file that contradicts itself. Comparing each frame only to the FIRST
    /// frame let exactly this case through: every frame agreed with the others
    /// and none agreed with 0028,0101, so the output was written with a HighBit
    /// derived from the attribute rather than from the data.
    ///
    /// The same fixture labelled with a MATCHING BitsStored still decodes, so
    /// the gate is the disagreement and not "any BitsStored".
    #[test]
    fn a_frame_precision_disagreeing_with_declared_bits_stored_is_refused() {
        let (w, h) = (2u32, 2u32);
        let vals: Vec<u16> = vec![0, 4095, 2048, 17];
        let data: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        let codestream = encode_j2k(&data, w, h, 1, 12, false);

        // Declared BitsStored=10 against a 12-bit codestream. The pair is
        // written BEFORE the Pixel Data (PS3.5 A.4.4), so the walker reads it
        // in order rather than after the encapsulated value.
        let disagreeing = wrap_j2k_with_bits("MONOCHROME2", 1, &codestream, 16, 10);
        let err = Jpeg2000NativeLosslessCodec
            .decode(&disagreeing)
            .expect_err("a 12-bit codestream under BitsStored=10 must be refused");
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "got {err:?}"
        );
        assert!(
            err.to_string().contains("BitsStored"),
            "the refusal names the attribute: {err}"
        );

        // The same codestream with a CONSISTENT BitsStored decodes.
        let agreeing = wrap_j2k_with_bits("MONOCHROME2", 1, &codestream, 16, 12);
        Jpeg2000NativeLosslessCodec
            .decode(&agreeing)
            .expect("a 12-bit codestream under BitsStored=12 decodes");
    }

    /// PS3.5 Table 8.2.4-1 permits a 1-bit codestream, but this decoder asks the
    /// engine for Gray8/Rgb8 and therefore PRODUCES eight bits per sample.
    /// Reporting the source's 1 while returning 8-bit bytes would describe a
    /// bit-packed image that the buffer is not. The case is refused with a
    /// message that says which - it must never answer BitsAllocated=8 for a
    /// source that declares 1.
    #[test]
    fn a_one_bit_codestream_is_refused_not_advertised_as_eight_bit() {
        let (w, h) = (2u32, 2u32);
        // j2k 0.10 sizes a 1-bit sample as a whole byte (`J2kLosslessSamples`
        // rejects a buffer shorter than w*h), so each sample occupies one byte
        // carrying the single bit in its low position. The DICOM container for a
        // 1-bit image is bit-packed, which is exactly why this decoder cannot
        // report such a source truthfully.
        let data = vec![1u8, 0, 1, 1];
        let codestream = encode_j2k(&data, w, h, 1, 1, false);
        let dicom = wrap_j2k_with_bits("MONOCHROME2", 1, &codestream, 1, 1);
        // The decoder PRODUCES 8-bit samples, so a 1-bit source must be
        // REFUSED, never advertised as BitsAllocated=1 (or silently relabelled
        // 8). Accepting either outcome made the test pass for the wrong reason.
        let err = Jpeg2000NativeLosslessCodec
            .decode(&dicom)
            .expect_err("a 1-bit codestream must be refused, never advertised as 8-bit");
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "a 1-bit source must be refused as conformance, got {err:?}"
        );
        assert!(
            err.to_string().contains("1-bit"),
            "the refusal explains the width: {err}"
        );
    }

    /// PS3.5 7.1: BitsAllocated is the container width. A 12-bit codestream
    /// decodes into 16-bit samples, so the decoded buffer must report 16 and
    /// pass the size check - reporting 12 made a valid image look one byte per
    /// sample and every validation refused it.
    #[test]
    fn decode_12bit_monochrome_passes_validation() {
        let (w, h) = (2u32, 2u32);
        let vals: Vec<u16> = vec![0, 4095, 2048, 17]; // full 12-bit range
        let data: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        let codestream = encode_j2k(&data, w, h, 1, 12, false);
        let dicom = wrap_j2k("MONOCHROME2", 1, &codestream);

        let px = Jpeg2000NativeLosslessCodec
            .decode(&dicom)
            .expect("a 12-bit codestream is a valid DICOM image");
        assert_eq!(px.bits_allocated, 16, "container width, not 12");
        assert_eq!(px.data.len(), 4 * 2, "two bytes per sample");
        px.validate()
            .expect("the decoded buffer is self-consistent");
    }

    /// Signed single-component samples round-trip bit-exactly (the codec
    /// must not shift or re-map signed values; PixelRepresentation is the
    /// stored instance's business, not the decoder's).
    #[test]
    fn decode_signed_monochrome_is_bit_exact() {
        let vals: Vec<u16> = vec![0xFC18, 0xFC19, 0x0001, 0x7FFF]; // -1000, -999, 1, 32767
        let data: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        let codestream = encode_j2k(&data, 2, 2, 1, 16, true);
        let dicom = wrap_j2k("MONOCHROME2", 1, &codestream);
        let px = Jpeg2000NativeLosslessCodec.decode(&dicom).expect("decode");
        assert_eq!(px.samples_per_pixel, 1);
        assert_eq!(px.bits_allocated, 16);
        assert_eq!(px.data, data);
    }

    /// Multi-frame JPEG 2000: each frame is a separate codestream (PS3.5
    /// A.4.3). Two frames with DIFFERENT pixels must both decode; the
    /// pre-fix path joined every fragment into one codestream and decoded it
    /// once, so frame 1 was silently dropped.
    #[test]
    fn decode_two_frame_j2k_decodes_both_frames() {
        let (w, h) = (4u32, 4u32);
        let pixels = (w * h) as usize;
        // Frame 0: constant 11. Frame 1: constant 99. Different values so a
        // frame-0-only decode cannot pass.
        let frame_a = vec![11u8; pixels];
        let frame_b = vec![99u8; pixels];
        let cs_a = encode_j2k(&frame_a, w, h, 1, 8, false);
        let cs_b = encode_j2k(&frame_b, w, h, 1, 8, false);
        // PS3.5 A.4: one Basic Offset Table entry per frame. `bot_stride = 1`
        // marks every fragment as its own frame - the conformant
        // one-fragment-per-frame shape.
        let pixeldata = crate::codec::build_encapsulated_pixeldata_multi(&[cs_a, cs_b], 1)
            .expect("multi-fragment pixel data");
        let dicom = wrap_j2k_frames("MONOCHROME2", 1, h as u16, w as u16, 2, &pixeldata);
        let px = Jpeg2000NativeLosslessCodec
            .decode(&dicom)
            .expect("decode two frames");
        assert_eq!(px.rows, h as u16);
        assert_eq!(px.columns, w as u16);
        assert_eq!(px.samples_per_pixel, 1);
        assert_eq!(px.bits_allocated, 8);
        let mut expected = frame_a;
        expected.extend_from_slice(&frame_b);
        assert_eq!(px.data, expected, "both frames decoded, frame-major");
    }

    /// PS3.5 8.2.4: the codestream's own dimensions must agree with the DICOM
    /// Rows/Columns. A mismatch has no conformant interpretation and must be
    /// refused, not decoded with the metadata silently truncated to u16.
    #[test]
    fn decode_j2k_dims_mismatch_refused() {
        let (w, h) = (4u32, 4u32);
        let data = vec![0u8; (w * h) as usize];
        let codestream = encode_j2k(&data, w, h, 1, 8, false);
        let pixeldata = crate::codec::build_encapsulated_pixeldata(&codestream);
        // Declared Rows=8 against a 4x4 codestream: the value contradicts the
        // stream it wraps.
        let dicom = wrap_j2k_frames("MONOCHROME2", 1, 8, 4, 1, &pixeldata);
        let err = Jpeg2000NativeLosslessCodec.decode(&dicom).unwrap_err();
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "dims mismatch must be a conformance refusal, got {err:?}"
        );
    }

    /// HTJ2K lossy codestream: the CAP marker names the HT block coder, so a
    /// codestream the J2K wrapper parses must decode through the HTJ2K
    /// wrapper too. Lossy samples are approximate, so the assertion is on
    /// geometry and amplitude, not on exact bytes.
    #[test]
    fn htj2k_decode_returns_the_codestream_geometry() {
        let (w, h) = (8u32, 8u32);
        let data: Vec<u8> = (0..w * h).map(|i| (i * 7 % 256) as u8).collect();
        let samples = J2kLossySamples::new(&data, w, h, 1, 8, false).expect("j2k samples");
        let options = J2kLossyEncodeOptions::default()
            .with_block_coding_mode(j2k::J2kBlockCodingMode::HighThroughput);
        let encoded = j2k::encode_j2k_lossy(samples, &options).expect("HTJ2K encode");
        // The fixture must really be HT-coded, otherwise this test proves
        // nothing about the HT path: j2k classifies the CAP marker and names
        // the block coder it found.
        let view = j2k::J2kView::parse(&encoded.codestream).expect("parse");
        let syntax = view.support_info().expect("support info").transfer_syntax;
        assert!(
            matches!(
                syntax,
                j2k::CompressedTransferSyntax::HtJpeg2000Lossless
                    | j2k::CompressedTransferSyntax::HtJpeg2000Lossy
            ),
            "fixture is not HTJ2K: {syntax:?}"
        );
        let dicom = wrap_j2k("MONOCHROME2", 1, &encoded.codestream);
        let px = Htj2kLossyCodec.decode(&dicom).expect("HTJ2K decode");
        assert_eq!((px.rows, px.columns), (h as u16, w as u16));
        assert_eq!(px.samples_per_pixel, 1);
        assert_eq!(px.data.len(), (w * h) as usize);
    }

    /// HTJ2K is decode-only: announcing an encoder would put a transfer
    /// syntax in transferCapabilities that this build cannot produce.
    #[test]
    fn htj2k_codecs_are_decode_only_and_refuse_encode() {
        let px = DecodedPixels {
            data: vec![0u8; 4],
            rows: 2,
            columns: 2,
            samples_per_pixel: 1,
            bits_allocated: 8,
            photometric_interpretation: "MONOCHROME2".into(),
        };
        let meta = DicomMeta {
            rows: 2,
            columns: 2,
            samples_per_pixel: 1,
            bits_allocated: 8,
            bits_stored: 8,
            bits_stored_from_source: true,
            photometric_interpretation: "MONOCHROME2".into(),
            planar_configuration: None,
            pixel_representation: 0,
            frames: 1,
        };
        for codec in [
            &Htj2kLosslessCodec as &dyn DicomCodec,
            &Htj2kLosslessRpclCodec as &dyn DicomCodec,
            &Htj2kLossyCodec as &dyn DicomCodec,
        ] {
            assert!(codec.decode_only());
            assert!(codec.encode(&px, &meta).is_err());
        }
    }

    /// The three HTJ2K transfer syntaxes differ only in progression order and
    /// transform, both codestream properties: one decoder serves all three,
    /// and each must advertise its own UID (PS3.6 HTJ2KLossless /
    /// HTJ2KLosslessRPCL / HTJ2K).
    #[test]
    fn each_htj2k_codec_advertises_its_own_transfer_syntax() {
        assert_eq!(
            Htj2kLosslessCodec.transfer_syntax_uid(),
            "1.2.840.10008.1.2.4.201"
        );
        assert_eq!(
            Htj2kLosslessRpclCodec.transfer_syntax_uid(),
            "1.2.840.10008.1.2.4.202"
        );
        assert_eq!(
            Htj2kLossyCodec.transfer_syntax_uid(),
            "1.2.840.10008.1.2.4.203"
        );
    }

    /// Encode path must honor PixelRepresentation=1: signed 16-bit
    /// samples round-trip byte-exactly through the wrapper's own
    /// encode_lossless (fixed 27.08: the wrapper passed signed=false
    /// and shifted PR=1 values).
    #[test]
    fn encode_signed_16bit_roundtrips() {
        let vals: Vec<u16> = vec![0xFC18, 0xFC19, 0x0001, 0x7FFF]; // -1000, -999, 1, 32767
        let data: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        let pixels = DecodedPixels {
            data,
            rows: 2,
            columns: 2,
            samples_per_pixel: 1,
            bits_allocated: 16,
            photometric_interpretation: "MONOCHROME2".into(),
        };
        let meta = DicomMeta {
            rows: 2,
            columns: 2,
            samples_per_pixel: 1,
            bits_allocated: 16,
            bits_stored: 16,
            bits_stored_from_source: true,
            photometric_interpretation: "MONOCHROME2".into(),
            planar_configuration: None,
            pixel_representation: 1,
            frames: 1,
        };
        let cs = Jpeg2000NativeLosslessCodec
            .encode(&pixels, &meta)
            .expect("encode signed");
        let dicom = wrap_j2k("MONOCHROME2", 1, &cs);
        let px = Jpeg2000NativeLosslessCodec.decode(&dicom).expect("decode");
        assert_eq!(px.data, pixels.data);
    }

    /// Encode path with PixelRepresentation=0: unsigned 16-bit samples
    /// round-trip byte-exactly (guard against breaking the default).
    #[test]
    fn encode_unsigned_16bit_roundtrips() {
        let vals: Vec<u16> = vec![0x0001, 0x00FF, 0x7FFF, 0xFFFF];
        let data: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
        let pixels = DecodedPixels {
            data,
            rows: 2,
            columns: 2,
            samples_per_pixel: 1,
            bits_allocated: 16,
            photometric_interpretation: "MONOCHROME2".into(),
        };
        let meta = DicomMeta {
            rows: 2,
            columns: 2,
            samples_per_pixel: 1,
            bits_allocated: 16,
            bits_stored: 16,
            bits_stored_from_source: true,
            photometric_interpretation: "MONOCHROME2".into(),
            planar_configuration: None,
            pixel_representation: 0,
            frames: 1,
        };
        let cs = Jpeg2000NativeLosslessCodec
            .encode(&pixels, &meta)
            .expect("encode unsigned");
        let dicom = wrap_j2k("MONOCHROME2", 1, &cs);
        let px = Jpeg2000NativeLosslessCodec.decode(&dicom).expect("decode");
        assert_eq!(px.data, pixels.data);
    }

    /// An undefined-length sequence, one item, and both delimiters, inserted
    /// ahead of the PixelData element `wrap_j2k` builds.
    ///
    /// The derived encoder writes (0008,2112) exactly this way, so this is
    /// the shape of a file the engine produced itself: a J2K payload behind
    /// a sequence the walker has to step over rather than measure.
    fn with_undefined_length_sequence(dicom: Vec<u8>) -> Vec<u8> {
        let mut seq = Vec::new();
        seq.extend_from_slice(&0x0008u16.to_le_bytes());
        seq.extend_from_slice(&0x2112u16.to_le_bytes());
        seq.extend_from_slice(b"SQ");
        seq.extend_from_slice(&[0, 0]);
        seq.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // (FFFE,E000) item, undefined length of its own.
        seq.extend_from_slice(&0xFFFEu16.to_le_bytes());
        seq.extend_from_slice(&0xE000u16.to_le_bytes());
        seq.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // One UI element, so the item is not empty. 27 characters, so the
        // NUL pad brings it to 28 (PS3.5 6.2).
        seq.extend_from_slice(&0x0008u16.to_le_bytes());
        seq.extend_from_slice(&0x1150u16.to_le_bytes());
        seq.extend_from_slice(b"UI");
        seq.extend_from_slice(&28u16.to_le_bytes());
        seq.extend_from_slice(b"1.2.840.10008.5.1.4.1.1.1.1\0");
        // (FFFE,E00D) then (FFFE,E0DD).
        seq.extend_from_slice(&0xFFFEu16.to_le_bytes());
        seq.extend_from_slice(&0xE00Du16.to_le_bytes());
        seq.extend_from_slice(&0u32.to_le_bytes());
        seq.extend_from_slice(&0xFFFEu16.to_le_bytes());
        seq.extend_from_slice(&0xE0DDu16.to_le_bytes());
        seq.extend_from_slice(&0u32.to_le_bytes());
        // Splice it in after the (0028,0004) CS element, i.e. immediately
        // before the encapsulated PixelData.
        let pixel_at = dicom
            .windows(4)
            .rposition(|w| w == [0xE0, 0x7F, 0x10, 0x00])
            .expect("the fixture has a PixelData tag");
        let mut out = Vec::with_capacity(dicom.len() + seq.len());
        out.extend_from_slice(&dicom[..pixel_at]);
        out.extend_from_slice(&seq);
        out.extend_from_slice(&dicom[pixel_at..]);
        out
    }

    /// The walker must step over an undefined-length sequence, not measure it.
    ///
    /// `pos += 12 + 0xFFFFFFFF` leaves the buffer on the sentinel, and this
    /// function has no byte-scan fallback - so the whole decode fails with
    /// "PixelData (7FE0,0010) not found" for a file whose PixelData is a few
    /// hundred bytes further on. The codestream is compared to the same
    /// fixture WITHOUT the sequence, so the test proves the walker landed on
    /// the right element and not merely on some element.
    #[test]
    fn the_walker_steps_over_an_undefined_length_sequence() {
        let (w, h) = (8u32, 8u32);
        let data = vec![0u8; (w * h) as usize];
        let codestream = encode_j2k(&data, w, h, 1, 8, false);

        let plain = wrap_j2k("MONOCHROME2", 1, &codestream);
        let with_sequence = with_undefined_length_sequence(plain.clone());

        // The fixture is only interesting if it is longer than the plain one.
        assert!(with_sequence.len() > plain.len());

        let plain_pixels = Jpeg2000NativeLosslessCodec
            .decode(&plain)
            .expect("the control fixture decodes");
        let pixels = Jpeg2000NativeLosslessCodec
            .decode(&with_sequence)
            .expect("the sequence is stepped over, so the codestream is found");
        assert_eq!(
            pixels.data, plain_pixels.data,
            "the same codestream, so the same pixels"
        );
    }

    /// The delimiter branch: group FFFE carries no VR (PS3.5 7.5), and a
    /// walker that reads one is four bytes out at every item header - which
    /// the encapsulated PixelData is entirely made of.
    #[test]
    fn the_walker_consumes_an_item_header_without_reading_a_vr() {
        let (w, h) = (8u32, 8u32);
        let data = vec![0u8; (w * h) as usize];
        let codestream = encode_j2k(&data, w, h, 1, 8, false);
        let dicom = wrap_j2k("MONOCHROME2", 1, &codestream);

        // The BOT item follows PixelData, so the walker never needs to step
        // over it - but `extract_codestream` does, and it is the same header
        // shape. Assert the position the walker reports is the real one.
        let at = find_tag_position(&dicom, super::super::TAG_PIXEL_DATA)
            .expect("the walker finds PixelData");
        assert_eq!(&dicom[at + 4..at + 6], b"OB", "and lands on its VR");
    }

    /// A mismatched delimiter must refuse the walk, not unwind the wrong level.
    ///
    /// PS3.5 7.5: an Item closes at (FFFE,E00D) and a Sequence at
    /// (FFFE,E0DD). The stream here is an undefined-length Sequence holding one
    /// undefined Item, then an (FFFE,E0DD) where the Item's (FFFE,E00D)
    /// belongs. A bare `saturating_sub` counter reads that E0DD as closing the
    /// Item and the next E0DD as closing the Sequence, so the top-level
    /// PixelData placed after them is found; tracking the kind refuses the
    /// first E0DD because the level it would close is an Item.
    #[test]
    fn find_tag_position_refuses_a_mismatched_delimiter() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&[0u8; 128]);
        buf.extend_from_slice(b"DICM");
        // (5200,9230) SQ undefined length.
        buf.extend_from_slice(&0x5200u16.to_le_bytes());
        buf.extend_from_slice(&0x9230u16.to_le_bytes());
        buf.extend_from_slice(b"SQ");
        buf.extend_from_slice(&[0, 0]);
        buf.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // (FFFE,E000) undefined-length Item.
        buf.extend_from_slice(&0xFFFEu16.to_le_bytes());
        buf.extend_from_slice(&0xE000u16.to_le_bytes());
        buf.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        // (FFFE,E0DD) - a Sequence delimiter where the Item's E00D belongs.
        buf.extend_from_slice(&0xFFFEu16.to_le_bytes());
        buf.extend_from_slice(&0xE0DDu16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        // A second E0DD a bare counter would read as closing the Sequence.
        buf.extend_from_slice(&0xFFFEu16.to_le_bytes());
        buf.extend_from_slice(&0xE0DDu16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        // A top-level PixelData the bare counter would reach and report.
        buf.extend_from_slice(&0x7FE0u16.to_le_bytes());
        buf.extend_from_slice(&0x0010u16.to_le_bytes());
        buf.extend_from_slice(b"OB");
        buf.extend_from_slice(&[0, 0]);
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&[0u8; 4]);

        assert_eq!(
            find_tag_position(&buf, super::super::TAG_PIXEL_DATA),
            None,
            "an E0DD that would close an open Item must be refused, not skipped"
        );
    }

    /// A defined-length sequence whose single item holds its own
    /// (7FE0,0010): the walker must step over the item by its length instead
    /// of walking into it. PS3.5 7.5.1 lets an Item carry any dataset, and an
    /// Icon Image Sequence (PS3.3 C.7.6.1.1.5) is exactly a nested image.
    fn with_nested_pixel_data_item(dicom: Vec<u8>) -> Vec<u8> {
        let mut inner = Vec::new();
        // A nested PixelData header; the value need not be codestream since
        // the walker must never look at it.
        inner.extend_from_slice(&0x7FE0u16.to_le_bytes());
        inner.extend_from_slice(&0x0010u16.to_le_bytes());
        inner.extend_from_slice(b"OB");
        inner.extend_from_slice(&[0, 0]);
        inner.extend_from_slice(&0u32.to_le_bytes());
        // PS3.5 6.2: the item value is even, which an 8-byte header already is.
        let item_len = inner.len() as u32;

        // PS3.5 7.5.1: an UNDEFINED-length sequence has no usable declared
        // length, so the walker has to step INTO the item stream and parse the
        // Items to get past it. A defined-length sequence is skipped by its
        // length and the Item branch is never reached - which is why this test
        // used to stay green with that branch removed.
        let mut seq = Vec::new();
        seq.extend_from_slice(&0x0088u16.to_le_bytes());
        seq.extend_from_slice(&0x0200u16.to_le_bytes());
        seq.extend_from_slice(b"SQ");
        seq.extend_from_slice(&[0, 0]);
        seq.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        seq.extend_from_slice(&0xFFFEu16.to_le_bytes());
        seq.extend_from_slice(&0xE000u16.to_le_bytes());
        seq.extend_from_slice(&item_len.to_le_bytes());
        seq.extend_from_slice(&inner);
        // Sequence Delimitation Item closes the undefined-length value.
        seq.extend_from_slice(&0xFFFEu16.to_le_bytes());
        seq.extend_from_slice(&0xE0DDu16.to_le_bytes());
        seq.extend_from_slice(&0u32.to_le_bytes());

        let pixel_at = dicom
            .windows(4)
            .rposition(|w| w == [0xE0, 0x7F, 0x10, 0x00])
            .expect("the fixture has a PixelData tag");
        let mut out = Vec::with_capacity(dicom.len() + seq.len());
        out.extend_from_slice(&dicom[..pixel_at]);
        out.extend_from_slice(&seq);
        out.extend_from_slice(&dicom[pixel_at..]);
        out
    }

    /// A defined-length Item is stepped over by its length.
    ///
    /// Without the `depth` gate the walker enters the item and returns the
    /// nested (7FE0,0010). That nested element is the same tag with the same
    /// VR, so only the pixel comparison distinguishes the two positions.
    #[test]
    fn the_walker_steps_over_a_defined_length_item() {
        let (w, h) = (8u32, 8u32);
        let data = vec![0x11u8; (w * h) as usize];
        let codestream = encode_j2k(&data, w, h, 1, 8, false);

        let plain = wrap_j2k("MONOCHROME2", 1, &codestream);
        let nested = with_nested_pixel_data_item(plain.clone());
        assert!(nested.len() > plain.len());

        let plain_pixels = Jpeg2000NativeLosslessCodec
            .decode(&plain)
            .expect("the control fixture decodes");
        let pixels = Jpeg2000NativeLosslessCodec
            .decode(&nested)
            .expect("the nested PixelData is not the image");
        assert_eq!(pixels.data, plain_pixels.data);
    }

    /// A one-frame instance whose single codestream is spread over `parts`
    /// fragment Items, with the offset table empty. PS3.5 A.4 permits the
    /// split anywhere in the codestream and the empty table (a zero-length
    /// Basic Offset Table) says the split is not a frame boundary.
    fn wrap_j2k_split(pi: &str, codestream: &[u8], parts: usize) -> Vec<u8> {
        // One codestream means one frame: the declared count is what the
        // empty-BOT grouping is checked against.
        wrap_j2k_split_frames(pi, codestream, parts, 1)
    }

    /// The same fixture with an explicit NumberOfFrames, so the empty-BOT
    /// grouping is exercised against a count greater than one.
    fn wrap_j2k_split_frames(pi: &str, codestream: &[u8], parts: usize, frames: u32) -> Vec<u8> {
        // Rows/Columns must match the codestream for the decode dims gate to
        // pass; read them from the codestream itself.
        let info = J2kDecoder::new(codestream)
            .expect("a valid test codestream")
            .info()
            .clone();
        let rows = u16::try_from(info.dimensions.1).expect("test geometry fits u16");
        let cols = u16::try_from(info.dimensions.0).expect("test geometry fits u16");
        let mut buf = Vec::new();
        buf.extend_from_slice(&[0u8; 128]);
        buf.extend_from_slice(b"DICM");
        crate::codec::append_explicit_le_element(&mut buf, (0x0028, 0x0002), &1u16.to_le_bytes());
        crate::codec::append_explicit_le_element(&mut buf, (0x0028, 0x0004), pi.as_bytes());
        crate::codec::append_explicit_le_element(&mut buf, (0x0028, 0x0010), &rows.to_le_bytes());
        crate::codec::append_explicit_le_element(&mut buf, (0x0028, 0x0011), &cols.to_le_bytes());
        // (0028,0008) IS - NumberOfFrames. The empty-BOT path groups the
        // fragments against the DECLARED count, so a fixture without this
        // element only ever exercises the single-frame join.
        crate::codec::append_explicit_le_element(
            &mut buf,
            (0x0028, 0x0008),
            frames.to_string().as_bytes(),
        );

        // (7FE0,0010) OB, undefined length, empty BOT.
        buf.extend_from_slice(&0x7FE0u16.to_le_bytes());
        buf.extend_from_slice(&0x0010u16.to_le_bytes());
        buf.extend_from_slice(b"OB");
        buf.extend_from_slice(&[0, 0]);
        buf.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        buf.extend_from_slice(&0xFFFEu16.to_le_bytes());
        buf.extend_from_slice(&0xE000u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());

        // PS3.5 A.4: a fragment value is even-length, so the split points are
        // even offsets - padding a fragment instead would insert bytes into
        // the codestream. A JPEG 2000 codestream ends on the EOC marker and is
        // therefore even; assert it rather than hide an odd length behind a pad.
        assert!(codestream.len().is_multiple_of(2));
        let chunk = ((codestream.len() / parts.max(1)) & !1).max(2);
        let mut at = 0;
        while at < codestream.len() {
            let end = (at + chunk).min(codestream.len());
            buf.extend_from_slice(&0xFFFEu16.to_le_bytes());
            buf.extend_from_slice(&0xE000u16.to_le_bytes());
            buf.extend_from_slice(&((end - at) as u32).to_le_bytes());
            buf.extend_from_slice(&codestream[at..end]);
            at = end;
        }
        buf.extend_from_slice(&0xFFFEu16.to_le_bytes());
        buf.extend_from_slice(&0xE0DDu16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf
    }

    /// PS3.5 A.4: a JPEG 2000 frame may be split across several fragments, and
    /// the split may fall anywhere in the codestream. The decoder must join
    /// them; handing `J2kDecoder` the first fragment alone reports a
    /// truncated codestream for a conformant file.
    #[test]
    fn a_frame_split_across_fragments_decodes() {
        let (w, h) = (8u32, 8u32);
        let data: Vec<u8> = (0..(w * h) as usize).map(|i| (i * 7) as u8).collect();
        let codestream = encode_j2k(&data, w, h, 1, 8, false);

        let whole = wrap_j2k("MONOCHROME2", 1, &codestream);
        let split = wrap_j2k_split("MONOCHROME2", &codestream, 3);
        assert!(split.len() > whole.len(), "two extra Item headers");

        let unsplit_pixels = Jpeg2000NativeLosslessCodec.decode(&whole).expect("decode");
        let pixels = Jpeg2000NativeLosslessCodec
            .decode(&split)
            .expect("every fragment belongs to the one frame");
        assert_eq!(pixels.data, unsplit_pixels.data);
    }

    /// PS3.5 A.4.4: a Fragment is not shared between frames. With an empty BOT
    /// and NumberOfFrames=2, one Item carrying two complete codestreams used to
    /// yield two outputs and pass the frame count - although a reader that
    /// trusts the Item table hands that Item to ONE frame and never sees the
    /// second codestream.
    ///
    /// A frame legitimately spanning several Items must still decode, so the
    /// gate pins both halves.
    #[test]
    fn one_item_carrying_two_codestreams_is_refused_but_a_split_frame_is_not() {
        let (w, h) = (4u32, 4u32);
        let data: Vec<u8> = (0..(w * h) as usize).map(|i| (i * 11) as u8).collect();
        let codestream = encode_j2k(&data, w, h, 1, 8, false);

        // Two complete codestreams inside ONE Item, declared as two frames.
        let mut fused = codestream.clone();
        fused.extend_from_slice(&codestream);
        let dicom = wrap_j2k_split("MONOCHROME2", &fused, 1);
        // `wrap_j2k_split` declares one frame; force the declared count to two by
        // splitting the fused bytes into a single Item with two EOCs, which is
        // the shape under test.
        let dicom = {
            let mut buf = dicom;
            // Replace the IS NumberOfFrames value "1 " with "2 ".
            if let Some(pos) = buf.windows(2).position(|w| w == b"1 ") {
                buf[pos] = b'2';
            }
            buf
        };
        let err = Jpeg2000NativeLosslessCodec
            .decode(&dicom)
            .expect_err("one Item must not carry two frames");
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "got {err:?}"
        );
        assert!(
            err.to_string().contains("A.4.4"),
            "the refusal cites the encapsulation rule: {err}"
        );

        // The same codestream split across several Items is conformant.
        let split = wrap_j2k_split("MONOCHROME2", &codestream, 3);
        Jpeg2000NativeLosslessCodec
            .decode(&split)
            .expect("a frame spanning Items still decodes");
    }

    /// A declared frame count above one cannot be expressed by an encoder that
    /// writes one codestream: the output would say NumberOfFrames=2 and hold a
    /// single frame, which reads as a truncated file.
    #[test]
    fn encoding_two_declared_frames_from_one_buffer_is_refused() {
        let pixels = DecodedPixels {
            data: vec![7u8; 16],
            rows: 4,
            columns: 4,
            samples_per_pixel: 1,
            bits_allocated: 8,
            photometric_interpretation: "MONOCHROME2".into(),
        };
        let good = DicomMeta {
            rows: 4,
            columns: 4,
            samples_per_pixel: 1,
            bits_allocated: 8,
            bits_stored: 8,
            bits_stored_from_source: true,
            photometric_interpretation: "MONOCHROME2".into(),
            planar_configuration: None,
            pixel_representation: 0,
            frames: 1,
        };
        Jpeg2000NativeLosslessCodec
            .encode(&pixels, &good)
            .expect("a single declared frame encodes");

        let mut two = good;
        two.frames = 2;
        let err = Jpeg2000NativeLosslessCodec
            .encode(&pixels, &two)
            .expect_err("two declared frames from one buffer must be refused");
        assert!(matches!(err, CodecError::EncodeFailed(_)), "got {err:?}");
        assert!(
            err.to_string().contains("NumberOfFrames"),
            "the refusal names the attribute: {err}"
        );
    }

    /// PS3.3 C.7.6.3.1.1: MONOCHROME1 keeps its polarity through a lossless
    /// decode - the codestream is unchanged, so the interpretation is too.
    #[test]
    fn a_monochrome1_source_keeps_its_interpretation() {
        let (w, h) = (8u32, 8u32);
        let data = vec![0x22u8; (w * h) as usize];
        let codestream = encode_j2k(&data, w, h, 1, 8, false);
        let dicom = wrap_j2k("MONOCHROME1", 1, &codestream);

        let pixels = Jpeg2000NativeLosslessCodec.decode(&dicom).expect("decode");
        assert_eq!(pixels.photometric_interpretation, "MONOCHROME1");
    }

    /// DecodedPixels is PLANAR: R plane, then G plane, then B plane. The j2k
    /// engine writes one frame INTERLEAVED per pixel, so a colour frame
    /// appended as-is put RGBRGB... into a buffer every consumer reads as
    /// three whole-image planes. Distinct channel values make any reordering
    /// visible; monochrome is unaffected because one component IS a plane.
    #[test]
    fn decode_colour_j2k_yields_whole_image_planes() {
        let (w, h) = (3u32, 2u32);
        let pixels = (w * h) as usize;
        // Interleaved source, as the encoder takes it.
        let mut data = Vec::with_capacity(pixels * 3);
        for at in 0..pixels {
            data.extend_from_slice(&[
                10 + at as u8,  // R
                100 + at as u8, // G
                200 + at as u8, // B
            ]);
        }
        let codestream = encode_j2k(&data, w, h, 3, 8, false);
        let dicom = wrap_j2k("RGB", 3, &codestream);
        let decoded = Jpeg2000NativeLosslessCodec.decode(&dicom).expect("decode");
        assert_eq!(decoded.samples_per_pixel, 3);
        assert_eq!(decoded.data.len(), pixels * 3);
        let (r, rest) = decoded.data.split_at(pixels);
        let (g, b) = rest.split_at(pixels);
        assert_eq!(r, &[10, 11, 12, 13, 14, 15], "the red plane first");
        assert_eq!(g, &[100, 101, 102, 103, 104, 105], "then green");
        assert_eq!(b, &[200, 201, 202, 203, 204, 205], "then blue");
    }

    /// PS3.5 A.4: with an empty Basic Offset Table any frame may span
    /// fragments, not only the last. Two codestreams where the FIRST arrives in
    /// two Items must still decode as two frames.
    #[test]
    fn a_first_frame_split_across_fragments_with_an_empty_bot_decodes() {
        let (w, h) = (4u32, 4u32);
        let pixels = (w * h) as usize;
        let cs_a = encode_j2k(&vec![0x11u8; pixels], w, h, 1, 8, false);
        let cs_b = encode_j2k(&vec![0x22u8; pixels], w, h, 1, 8, false);
        // Frame 0 arrives in TWO Items and frame 1 in one, with no offset
        // table: only the codestream boundaries say where frame 0 ends. The
        // previous rule gave frame 1 exactly one fragment and let frame 0 take
        // the rest, so this shape was mis-grouped. PS3.5 A.4 pads an odd
        // fragment to an even length and the pad joins the codestream, so the
        // split point is even and away from the closing marker.
        let half = ((cs_a.len() / 2) & !1).min(cs_a.len() - 4);
        let fragments = [cs_a[..half].to_vec(), cs_a[half..].to_vec(), cs_b.clone()];
        let pixeldata = crate::codec::build_encapsulated_pixeldata_multi(&fragments, 0)
            .expect("multi-fragment pixel data");
        let dicom = wrap_j2k_frames("MONOCHROME2", 1, h as u16, w as u16, 2, &pixeldata);
        let decoded = Jpeg2000NativeLosslessCodec
            .decode(&dicom)
            .expect("frame 0 split over two fragments");
        let mut expected = vec![0x11u8; pixels];
        expected.extend_from_slice(&vec![0x22u8; pixels]);
        assert_eq!(decoded.data, expected, "frame 0 joined, frame 1 whole");
    }

    /// PS3.5 8.1.1 one BitsStored for the image: frames of different PRECISION
    /// cannot be described together, even when both need two bytes.
    #[test]
    fn frames_with_different_precision_are_refused() {
        let (w, h) = (4u32, 4u32);
        let ten: Vec<u8> = (0..(w * h) as u16)
            .flat_map(|v| (v & 0x3FF).to_le_bytes())
            .collect();
        let twelve: Vec<u8> = (0..(w * h) as u16)
            .flat_map(|v| (v << 2).to_le_bytes())
            .collect();
        let cs_a = encode_j2k(&ten, w, h, 1, 10, false);
        let cs_b = encode_j2k(&twelve, w, h, 1, 12, false);
        let pixeldata =
            crate::codec::build_encapsulated_pixeldata_multi(&[cs_a, cs_b], 1).expect("pixel data");
        let dicom = wrap_j2k_frames("MONOCHROME2", 1, h as u16, w as u16, 2, &pixeldata);
        let err = Jpeg2000NativeLosslessCodec.decode(&dicom).unwrap_err();
        assert!(
            matches!(err, CodecError::NonConformantCodestream(_)),
            "10-bit next to 12-bit is a conformance refusal, got {err:?}"
        );
        assert!(
            err.to_string().contains("precision"),
            "the reason names the precision: {err}"
        );
    }
}
