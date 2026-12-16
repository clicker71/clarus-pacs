// Copyright (C) 2026 Daniil Solgalov <clicker71@github>. License: LGPLv3.

//! Dependency-free Baseline JPEG encoder (8-bit grayscale, 1 component).
//!
//! Scope: encode only. This is the Default media type producer for the
//! Rendered and Thumbnail resources (PS3.18 8.7.4 Table 8.7.4-1 names
//! `image/jpeg` as the Default single-frame media type), so the default build
//! needs a JPEG encoder that is not the third-party `jpeg-encoder` crate.
//!
//! The encoder covers exactly the default-build paths, which are all MONO and
//! already reduced to a Gray8 plane by the render core. RGB / YBR_FULL_422
//! encoding stays with `jpeg-encoder` in `codec/jpeg_baseline.rs` under the
//! `transcode` feature; this module deliberately does not duplicate it.
//!
//! References (ITU-T T.81 | ISO/IEC 10918-1:1994):
//! - B.1.1.3 - B.1.1.5: marker segments (SOI/DQT/SOF0/DHT/SOS/EOI), byte
//!   stuffing and 1-bit padding.
//! - B.2.4.1: DQT values are transmitted in zig-zag order.
//! - A.3.3 / A.3.4: the forward DCT as a separable transform; the orthonormal
//!   scale (factor 1/4, Cu=Cv=1/sqrt(2) at DC) is what makes a flat block of
//!   `v` produce the DC coefficient `8*v`, which Annex K.1's DC step of 16 is
//!   calibrated against.
//! - Figure A.6: the zig-zag sequence.
//! - K.1 (Table K.1) and K.3.3 (Tables K.3 - K.6): the fixed luminance
//!   quantisation and Huffman tables.
//!
//! No decoder exists here: the server only ever WRITES previews. A decoder
//! would be the security-sensitive half (attacker-controlled bitstream), so
//! keeping it out of the default build is the point, not a cost.

#![forbid(unsafe_code)]

use std::fmt;

/// Failure of [`encode`]. Encoding is infallible for a well-formed input; the
/// only failures are geometry the Baseline container cannot express: a zero
/// extent, an extent beyond the 16-bit SOF0 fields, or a sample count that
/// does not match `w * h`.
#[derive(Debug)]
pub struct EncodingError {
    reason: &'static str,
}

impl fmt::Display for EncodingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason)
    }
}

impl std::error::Error for EncodingError {}

/// The fixed luminance quantisation table, Annex K.1 Table K.1, in NATURAL
/// (row-major) order. The DQT segment reorders it with [`ZIGZAG`] (B.2.4.1).
const QUANT_LUMA: [u16; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, //
    12, 12, 14, 19, 26, 58, 60, 55, //
    14, 13, 16, 24, 40, 57, 69, 56, //
    14, 17, 22, 29, 51, 87, 80, 62, //
    18, 22, 37, 56, 68, 109, 103, 77, //
    24, 35, 55, 64, 81, 104, 113, 92, //
    49, 64, 78, 87, 103, 121, 120, 101, //
    72, 92, 95, 98, 112, 100, 103, 99, //
];

/// Zig-zag sequence, Figure A.6: `ZIGZAG[zz]` is the NATURAL index of the
/// coefficient transmitted at zig-zag position `zz`.
const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, //
    17, 24, 32, 25, 18, 11, 4, 5, //
    12, 19, 26, 33, 40, 48, 41, 34, //
    27, 20, 13, 6, 7, 14, 21, 28, //
    35, 42, 49, 56, 57, 50, 43, 36, //
    29, 22, 15, 23, 30, 37, 44, 51, //
    58, 59, 52, 45, 38, 31, 39, 46, //
    53, 60, 61, 54, 47, 55, 62, 63, //
];

/// DC luminance Huffman code LENGTHS, Annex K.3.3.1 Table K.3: the number of
/// codes of each length 1..=16.
const DC_BITS: [u8; 16] = [
    0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, //
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
];

/// DC luminance Huffman VALUES (categories 0..=11), Annex K.3.3.1 Table K.4.
const DC_VALUES: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

/// AC luminance Huffman code LENGTHS, Annex K.3.3.2 Table K.5.
const AC_BITS: [u8; 16] = [
    0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, //
    0x05, 0x05, 0x04, 0x04, 0x00, 0x00, 0x01, 0x7D, //
];

/// AC luminance Huffman VALUES (run/size bytes), Annex K.3.3.2 Table K.6.
const AC_VALUES: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, //
    0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, //
    0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0, 0x24, 0x33, 0x62, 0x72, //
    0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28, //
    0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, //
    0x46, 0x47, 0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, //
    0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x73, 0x74, 0x75, //
    0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, //
    0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, //
    0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, //
    0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, //
    0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2, //
    0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, //
    0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA, //
];

/// Canonical Huffman codes for a (BITS, VALUES) pair: `(code, length)` indexed
/// by symbol. Built at compile time (Annex K.2 Figure K.1/K.2) so the encoder
/// never pays for table construction on the hot path and `#![forbid(unsafe_code)]`
/// has no lazy `static mut` to reject.
const fn build_canonical(bits: &[u8; 16], values: &[u8]) -> ([u16; 256], [u8; 256]) {
    let mut codes = [0u16; 256];
    let mut lens = [0u8; 256];
    let mut code: u32 = 0;
    let mut k = 0usize;
    let mut l = 0usize;
    while l < 16 {
        let mut i = 0;
        while i < bits[l] as usize {
            if k < values.len() {
                let sym = values[k] as usize;
                codes[sym] = code as u16;
                lens[sym] = (l + 1) as u8;
                k += 1;
            }
            code += 1;
            i += 1;
        }
        code <<= 1;
        l += 1;
    }
    (codes, lens)
}

/// DC Huffman table (categories 0..=11 indexed directly).
const DC_HUFF: ([u16; 256], [u8; 256]) = build_canonical(&DC_BITS, &DC_VALUES);

/// AC Huffman table (run/size bytes indexed directly; 0x00 = EOB, 0xF0 = ZRL).
const AC_HUFF: ([u16; 256], [u8; 256]) = build_canonical(&AC_BITS, &AC_VALUES);

/// Fixed-point scale of the DCT cosine table. 2^16 keeps the worst-case
/// coefficient error below one quantisation step after the two separable
/// passes: the 8-sample sum accumulates at most ~8 * 2^-16 relative error, so
/// a coefficient near a rounding boundary can shift by one step, which the
/// decoder's own fixed-point IDCT already dominates. Any more precision would
/// buy nothing and force i64 accumulators; any less would add visible banding.
const DCT_SCALE: i32 = 1 << 16;

/// `round((1/2) * Cu * cos((2x+1)u*pi/16) * 2^16)` for each output frequency
/// `u` and input sample `x`, with `Cu = 1/sqrt(2)` at `u = 0`. The `1/2` folds
/// in the 1D DCT's own `1/2` factor, so two passes (rows, then columns) yield
/// the orthonormal 2D DCT of T.81 A.3.3 (factor 1/4 overall).
const COS_TABLE: [[i32; 8]; 8] = [
    [23170, 23170, 23170, 23170, 23170, 23170, 23170, 23170],
    [32138, 27246, 18205, 6393, -6393, -18205, -27246, -32138],
    [30274, 12540, -12540, -30274, -30274, -12540, 12540, 30274],
    [27246, -6393, -32138, -18205, 18205, 32138, 6393, -27246],
    [23170, -23170, -23170, 23170, 23170, -23170, -23170, 23170],
    [18205, -32138, 6393, 27246, -27246, -6393, 32138, -18205],
    [12540, -30274, 30274, -12540, -12540, 30274, -30274, 12540],
    [6393, -18205, 27246, -32138, 32138, -27246, 18205, -6393],
];

/// Fixed marker-segment overhead in bytes: SOI (2) + DQT (69) + SOF0 (13) +
/// DHT-DC (33) + DHT-AC (183) + SOS (10) + EOI (2).
const HEADER_BYTES: usize = 312;

/// Per-block ceiling on the entropy-coded segment, including byte stuffing.
///
/// Bounded from above: one block has one DC symbol (at most 14 bits: a 9-bit
/// Huffman code plus an 8-bit amplitude) and 63 AC symbols (at most 24 bits
/// each: a 16-bit Huffman code plus an 8-bit amplitude), for 1526 bits = 191
/// bytes. Byte stuffing can at most double that (every 0xFF byte gains a 0x00
/// byte), so 384 bytes is a strict over-bound; 512 keeps the margin visible
/// in the constant rather than buried in an argument.
const BLOCK_BYTES: usize = 512;

/// Upper bound on the encoded size, used to size the single output allocation.
///
/// The bound is exact in the ap101 sense: the encoder reserves exactly this
/// many bytes up front, and the body never exceeds it (Huffman output is
/// shorter). The real output is normally far smaller than `worst_case_len`.
pub const fn worst_case_len(w: u32, h: u32) -> usize {
    let blocks_x = (w as usize).div_ceil(8);
    let blocks_y = (h as usize).div_ceil(8);
    HEADER_BYTES + blocks_x * blocks_y * BLOCK_BYTES
}

/// Encode an 8-bit grayscale plane as a Baseline JPEG.
///
/// `samples` is one byte per pixel, row-major, tightly packed. The plane is
/// the windowed Gray8 output of the render core, so no colour conversion is
/// involved. One heap allocation, sized to [`worst_case_len`].
pub fn encode(samples: &[u8], w: u32, h: u32) -> Result<Vec<u8>, EncodingError> {
    if w == 0 || h == 0 {
        return Err(EncodingError {
            reason: "jpeg: image extent must be non-zero",
        });
    }
    // SOF0 (Baseline) stores height and width in 16-bit fields (B.2.2), so an
    // extent beyond 65535 has no Baseline encoding.
    if w > u16::MAX as u32 || h > u16::MAX as u32 {
        return Err(EncodingError {
            reason: "jpeg: extent exceeds 65535",
        });
    }
    let pixels = w.checked_mul(h).ok_or(EncodingError {
        reason: "jpeg: pixel count overflows u32",
    })? as usize;
    if samples.len() != pixels {
        return Err(EncodingError {
            reason: "jpeg: sample count does not match w * h",
        });
    }

    let mut out = Vec::with_capacity(worst_case_len(w, h));

    // SOI (B.1.1.2).
    out.extend_from_slice(&[0xFF, 0xD8]);

    // DQT, table 0, 8-bit precision (B.2.4.1): length 67 = 2 + 1 + 64.
    out.extend_from_slice(&[0xFF, 0xDB]);
    out.extend_from_slice(&67u16.to_be_bytes());
    out.push(0x00);
    for &zz in ZIGZAG.iter() {
        out.push(QUANT_LUMA[zz as usize] as u8);
    }

    // SOF0, Baseline DCT, one component, 1x1 sampling (B.2.2): length 11.
    out.extend_from_slice(&[0xFF, 0xC0]);
    out.extend_from_slice(&11u16.to_be_bytes());
    out.push(8); // sample precision
    out.extend_from_slice(&(h as u16).to_be_bytes());
    out.extend_from_slice(&(w as u16).to_be_bytes());
    out.push(1); // one component
    out.push(1); // component id 1
    out.push(0x11); // horizontal 1, vertical 1
    out.push(0x00); // quant table 0

    // DHT, DC table 0 (B.2.4.2): length 31 = 2 + 1 + 16 + 12.
    out.extend_from_slice(&[0xFF, 0xC4]);
    out.extend_from_slice(&31u16.to_be_bytes());
    out.push(0x00);
    out.extend_from_slice(&DC_BITS);
    out.extend_from_slice(&DC_VALUES);

    // DHT, AC table 0 (B.2.4.2): length 181 = 2 + 1 + 16 + 162.
    out.extend_from_slice(&[0xFF, 0xC4]);
    out.extend_from_slice(&181u16.to_be_bytes());
    out.push(0x10);
    out.extend_from_slice(&AC_BITS);
    out.extend_from_slice(&AC_VALUES);

    // SOS (B.2.3): one component, DC/AC table 0, Ss=0, Se=63, Ah=Al=0.
    out.extend_from_slice(&[0xFF, 0xDA]);
    out.extend_from_slice(&8u16.to_be_bytes());
    out.push(1); // one component in the scan
    out.push(1); // component id 1
    out.push(0x00); // DC table 0, AC table 0
    out.push(0x00); // Ss
    out.push(0x3F); // Se
    out.push(0x00); // Ah/Al

    let w = w as usize;
    let h = h as usize;
    let blocks_x = w.div_ceil(8);
    let blocks_y = h.div_ceil(8);
    let mut bw = BitWriter {
        out: &mut out,
        acc: 0,
        nbits: 0,
    };
    let mut prev_dc = 0i32;
    for by in 0..blocks_y {
        for bx in 0..blocks_x {
            let mut block = [0i32; 64];
            for dy in 0..8 {
                for dx in 0..8 {
                    block[dy * 8 + dx] = sample_at(samples, w, h, bx * 8 + dx, by * 8 + dy);
                }
            }
            fdct_2d(&mut block);
            for idx in 0..64 {
                block[idx] = quantize(block[idx], QUANT_LUMA[idx] as i32);
            }
            encode_block(&mut bw, &block, &mut prev_dc);
        }
    }
    bw.flush();

    // EOI (B.1.1.2).
    out.extend_from_slice(&[0xFF, 0xD9]);

    Ok(out)
}

/// Level-shifted sample at image position (x, y), with edge replication for
/// the partial right/bottom blocks (the same extension IJG uses: a block that
/// falls off the image repeats the last sample rather than ringing against a
/// zero pad).
#[inline]
fn sample_at(samples: &[u8], w: usize, h: usize, x: usize, y: usize) -> i32 {
    let x = x.min(w - 1);
    let y = y.min(h - 1);
    samples[y * w + x] as i32 - 128
}

/// One 1D DCT: `out[u] = round(sum_x input[x] * COS_TABLE[u][x] / 2^16)`.
fn fdct_1d(input: &[i32; 8]) -> [i32; 8] {
    let mut out = [0i32; 8];
    for u in 0..8 {
        let mut sum: i64 = 0;
        for x in 0..8 {
            sum += i64::from(input[x]) * i64::from(COS_TABLE[u][x]);
        }
        out[u] = ((sum + i64::from(DCT_SCALE / 2)) >> 16) as i32;
    }
    out
}

/// Separable 2D DCT (T.81 A.3.3/A.3.4): rows first, then columns.
fn fdct_2d(block: &mut [i32; 64]) {
    let mut tmp = [0i32; 64];
    for y in 0..8 {
        let row = core::array::from_fn(|x| block[y * 8 + x]);
        let out = fdct_1d(&row);
        for u in 0..8 {
            tmp[y * 8 + u] = out[u];
        }
    }
    for u in 0..8 {
        let col = core::array::from_fn(|y| tmp[y * 8 + u]);
        let out = fdct_1d(&col);
        for v in 0..8 {
            block[v * 8 + u] = out[v];
        }
    }
}

/// Quantise to the nearest integer, half away from zero.
#[inline]
fn quantize(v: i32, q: i32) -> i32 {
    let sign = if v < 0 { -1 } else { 1 };
    (v.abs() + q / 2) / q * sign
}

/// Number of bits needed for `|v|` (0 for v == 0). This is the JPEG
/// "category" of a DC difference or an AC coefficient.
#[inline]
fn category_of(v: i32) -> u8 {
    (32 - v.unsigned_abs().leading_zeros()) as u8
}

/// Emit the `size`-bit amplitude of `v` (B.1.1.4): the value itself for
/// non-negative `v`, the `size`-bit two's complement of `v - 1` for negative.
#[inline]
fn emit_amplitude(bw: &mut BitWriter<'_>, v: i32, size: u8) {
    if size == 0 {
        return;
    }
    let bits = if v >= 0 { v } else { v + (1 << size) - 1 };
    bw.write_bits(bits as u16, size);
}

/// Entropy-encode one 8x8 block of quantised coefficients (B.1.1.3/4).
fn encode_block(bw: &mut BitWriter<'_>, block: &[i32; 64], prev_dc: &mut i32) {
    let diff = block[0] - *prev_dc;
    *prev_dc = block[0];
    let cat = category_of(diff);
    bw.write_bits(DC_HUFF.0[cat as usize], DC_HUFF.1[cat as usize]);
    emit_amplitude(bw, diff, cat);

    let mut run: u8 = 0;
    for zz in 1..64 {
        let v = block[ZIGZAG[zz] as usize];
        if v == 0 {
            run += 1;
            continue;
        }
        // Runs longer than 15 are split by the ZRL symbol (0xF0), Figure F.2.
        while run > 15 {
            bw.write_bits(AC_HUFF.0[0xF0], AC_HUFF.1[0xF0]);
            run -= 16;
        }
        let size = category_of(v);
        let sym = (run << 4) | size;
        bw.write_bits(AC_HUFF.0[sym as usize], AC_HUFF.1[sym as usize]);
        emit_amplitude(bw, v, size);
        run = 0;
    }
    // EOB (0x00) only when the block ends in a run of zeros; a nonzero 63rd
    // coefficient must not be followed by one.
    if run > 0 {
        bw.write_bits(AC_HUFF.0[0x00], AC_HUFF.1[0x00]);
    }
}

/// MSB-first bit writer with JPEG byte stuffing (B.1.1.5): a 0xFF byte in the
/// entropy-coded segment is followed by a 0x00 stuff byte.
struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    acc: u32,
    nbits: u32,
}

impl BitWriter<'_> {
    /// Append `n` bits of `code`, most significant bit first.
    fn write_bits(&mut self, code: u16, n: u8) {
        self.acc = (self.acc << n) | u32::from(code);
        self.nbits += u32::from(n);
        while self.nbits >= 8 {
            self.nbits -= 8;
            let byte = (self.acc >> self.nbits) as u8;
            self.acc &= (1u32 << self.nbits) - 1;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0x00);
            }
        }
    }

    /// Pad the final partial byte with 1-bits (B.1.1.5).
    fn flush(&mut self) {
        if self.nbits > 0 {
            let pad = 8 - self.nbits;
            let byte = ((self.acc << pad) | ((1u32 << pad) - 1)) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0x00);
            }
            self.nbits = 0;
            self.acc = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dct_of_a_constant_input_has_only_dc() {
        // A flat block maps entirely into the DC coefficient: the AC cosine
        // rows sum to zero over a constant input.
        let c = 100;
        let input = [c; 8];
        let out = fdct_1d(&input);
        // DC = round(8 * 23170 / 65536 * c) = round(2.8284 * 100).
        assert_eq!(out[0], 283);
        for (u, &v) in out.iter().enumerate().skip(1) {
            assert_eq!(v, 0, "constant input must have no AC at u={u}");
        }
    }

    #[test]
    fn quantize_rounds_half_away_from_zero() {
        assert_eq!(quantize(24, 10), 2);
        assert_eq!(quantize(-24, 10), -2);
        assert_eq!(quantize(5, 10), 1); // half -> away from zero
        assert_eq!(quantize(-5, 10), -1);
        assert_eq!(quantize(4, 10), 0);
    }

    #[test]
    fn category_counts_the_magnitude_bits() {
        assert_eq!(category_of(0), 0);
        assert_eq!(category_of(1), 1);
        assert_eq!(category_of(-1), 1);
        assert_eq!(category_of(7), 3);
        assert_eq!(category_of(64), 7);
    }

    #[test]
    fn canonical_dc_codes_match_annex_k() {
        // Annex K.3.3.1: category 0 is "00" (2 bits), category 11 is
        // "111111110" (9 bits, value 510).
        assert_eq!(DC_HUFF.1[0], 2);
        assert_eq!(DC_HUFF.0[0], 0b00);
        assert_eq!(DC_HUFF.1[11], 9);
        assert_eq!(DC_HUFF.0[11], 0b1_1111_1110);
    }

    #[test]
    fn canonical_ac_codes_match_annex_k() {
        // EOB (0x00) is the first 4-bit code: "1010" (value 10).
        assert_eq!(AC_HUFF.1[0x00], 4);
        assert_eq!(AC_HUFF.0[0x00], 0b1010);
        // ZRL (0xF0) is present and non-zero in length.
        assert!(AC_HUFF.1[0xF0] > 0);
    }

    #[test]
    fn a_non_multiple_of_eight_extent_is_padded_and_encodes() {
        // 3x3 and 10x7 both leave partial right/bottom blocks; the encoder
        // must edge-replicate and still emit a well-formed stream.
        for (w, h) in [(3u32, 3u32), (10, 7)] {
            let src: Vec<u8> = (0..(w * h) as usize).map(|i| (i % 251) as u8).collect();
            let body = encode(&src, w, h).expect("encode");
            assert_eq!(&body[0..2], &[0xFF, 0xD8], "SOI");
            assert_eq!(&body[body.len() - 2..], &[0xFF, 0xD9], "EOI");
        }
    }

    #[test]
    fn encode_rejects_geometry_it_cannot_express() {
        assert!(encode(&[0u8; 4], 0, 2).is_err());
        assert!(encode(&[0u8; 4], 2, 0).is_err());
        assert!(encode(&[0u8; 3], 2, 2).is_err(), "sample count mismatch");
        assert!(encode(&[0u8; 4], 2, 3).is_err(), "sample count mismatch");
        // 65536 exceeds the SOF0 16-bit width field.
        assert!(encode(&[], 65536, 1).is_err());
    }

    #[test]
    fn worst_case_len_bounds_the_real_output() {
        for (w, h) in [(1u32, 1u32), (8, 8), (16, 16), (37, 19), (256, 256)] {
            let src: Vec<u8> = (0..(w * h) as usize).map(|i| (i % 251) as u8).collect();
            let body = encode(&src, w, h).expect("encode");
            assert!(
                body.len() <= worst_case_len(w, h),
                "encoded {w}x{h} produced {} bytes over the {} bound",
                body.len(),
                worst_case_len(w, h)
            );
            assert_eq!(body.capacity(), worst_case_len(w, h));
        }
    }
}
