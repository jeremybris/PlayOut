// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from ProsperoPkgTool (c) pearlxcore, MIT: Compression/KrakenDecoder.cs.
//
//! Decoder for the Oodle Kraken ("newLZ") compression format.
//!
//! Kraken is the entropy-coded LZ format used inside the PS5 inner PFS image. A single [`decode_block`] call inflates
//! one compressed block (at most 256 KiB of output, encoded as one or two 128 KiB sub-chunks) into a caller-supplied
//! destination buffer.
//!
//! Stream anatomy of one block:
//!   - an 8-byte literal seed (only for a sub-chunk that starts its own window);
//!   - an optional "excess" framing byte whose high bit (0x80) marks a trailing bit-packed substream used for length
//!     escapes;
//!   - four entropy-coded streams, in order: literals, commands, match distances, and packed match/literal lengths;
//!   - a bit-packed region carrying any scaled-distance bits and length escapes.
//!
//! Supported entropy codings (the array types actually emitted by the packages this tool targets): raw/memcpy
//! (type 0) and Huffman code-length tables (types 2 and 4, i.e. single- and triple-stream splits). The TANS (type 1),
//! RLE (type 3) and recursive (type 5) array types are not produced by these packages and are surfaced as
//! [`KrakenDecodeStatus::UnsupportedEntropy`] rather than being guessed at.
//!
//! PORT-NOTE: the C# decoder indexes its arrays freely and lets the runtime throw on damaged input; its caller turns
//! `IndexOutOfRangeException`/`ArgumentException` into a decode failure that names the exception. The port keeps
//! that: every access that damaged input can push out of range returns the [`KrakenThrow`] the runtime would have
//! thrown, and integer arithmetic wraps as it does in C#.

use std::fmt;

/// A single sub-chunk decodes at most 128 KiB.
pub const CHUNK_SIZE: i32 = 0x20000;

const SEED_SIZE: i32 = 8;

/// The result of a block decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KrakenDecodeStatus {
    Success = 0,
    Malformed = 1,
    UnsupportedEntropy = 2,
    #[allow(dead_code)] // part of the original enum; no decode path reports it
    UnsupportedExcessMode = 3,
}

impl fmt::Display for KrakenDecodeStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Success => "Success",
            Self::Malformed => "Malformed",
            Self::UnsupportedEntropy => "UnsupportedEntropy",
            Self::UnsupportedExcessMode => "UnsupportedExcessMode",
        })
    }
}

/// The exception the C# decoder would have thrown on this input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KrakenThrow {
    /// `IndexOutOfRangeException`: an array access outside its bounds.
    IndexOutOfRange,
    /// `ArgumentException`: an `Array.Copy` that does not fit.
    Argument,
    /// `OverflowException`: an array of negative length.
    Overflow,
}

type K<T> = Result<T, KrakenThrow>;

// Per-chunk flag bits describing how a multi-sub-chunk block is laid out. The low nibble describes the first
// sub-chunk, the high nibble the second.
const CHUNK0_SUB_LITERAL: i32 = 0x01; // 1 = delta/sub literals, 0 = raw literals
const CHUNK0_IS_NEW_LZ: i32 = 0x02; // 1 = newLZ, 0 = bare entropy array
const CHUNK1_SUB_LITERAL: i32 = 0x10;
const CHUNK1_IS_NEW_LZ: i32 = 0x20;
const CHUNK1_RESTART_BIT: i32 = 0x40; // 1 = second sub-chunk restarts its LZ window at position 0

// ---- array access as C# does it ----

#[inline]
fn at(data: &[u8], index: i32) -> K<u8> {
    usize::try_from(index).ok().and_then(|i| data.get(i)).copied().ok_or(KrakenThrow::IndexOutOfRange)
}

/// An array indexed with a `long` (C# promotes `int + uint` to `long`).
#[inline]
fn at64(data: &[u8], index: i64) -> K<u8> {
    usize::try_from(index).ok().and_then(|i| data.get(i)).copied().ok_or(KrakenThrow::IndexOutOfRange)
}

#[inline]
fn put(data: &mut [u8], index: i32, value: u8) -> K<()> {
    let slot = usize::try_from(index).ok().and_then(|i| data.get_mut(i)).ok_or(KrakenThrow::IndexOutOfRange)?;
    *slot = value;
    Ok(())
}

#[inline]
fn put64(data: &mut [u8], index: i64, value: u8) -> K<()> {
    let slot = usize::try_from(index).ok().and_then(|i| data.get_mut(i)).ok_or(KrakenThrow::IndexOutOfRange)?;
    *slot = value;
    Ok(())
}

#[inline]
fn at_i32(data: &[i32], index: i32) -> K<i32> {
    usize::try_from(index).ok().and_then(|i| data.get(i)).copied().ok_or(KrakenThrow::IndexOutOfRange)
}

/// `Array.Copy(source, sourceIndex, destination, destinationIndex, length)`.
fn array_copy(source: &[u8], source_index: i32, destination: &mut [u8], destination_index: i32, length: i32) -> K<()> {
    if source_index < 0 || destination_index < 0 || length < 0 {
        return Err(KrakenThrow::Argument);
    }
    let (s, d, n) = (source_index as usize, destination_index as usize, length as usize);
    if s + n > source.len() || d + n > destination.len() {
        return Err(KrakenThrow::Argument);
    }
    destination[d..d + n].copy_from_slice(&source[s..s + n]);
    Ok(())
}

/// Decodes one whole block into `dst`. `flags` carries the per-sub-chunk type bits (see the `CHUNK*` constants);
/// `first_chunk_comp` is the compressed size of the first sub-chunk and is only needed when the block spans two
/// sub-chunks (its output exceeds [`CHUNK_SIZE`]).
pub fn decode_block(payload: &[u8], flags: i32, first_chunk_comp: i32, dst: &mut [u8]) -> K<KrakenDecodeStatus> {
    if dst.is_empty() {
        return Ok(if payload.is_empty() { KrakenDecodeStatus::Success } else { KrakenDecodeStatus::Malformed });
    }
    let (Ok(src_len), Ok(dst_len)) = (i32::try_from(payload.len()), i32::try_from(dst.len())) else {
        // .NET arrays cannot be this long; the format's blocks are at most 256 KiB.
        return Ok(KrakenDecodeStatus::Malformed);
    };

    let src = payload;
    let mut out_buf = vec![0u8; dst.len()];

    let chunk0_new_lz = (flags & CHUNK0_IS_NEW_LZ) != 0;
    let lit_mode0 = if (flags & CHUNK0_SUB_LITERAL) != 0 { 0 } else { 1 };
    let multi_chunk = dst_len > CHUNK_SIZE;

    let status;
    if !multi_chunk {
        status = decode_sub_chunk(src, 0, src_len, &mut out_buf, 0, dst_len, chunk0_new_lz, true, lit_mode0)?;
    } else {
        if first_chunk_comp <= 0 || first_chunk_comp > src_len {
            return Ok(KrakenDecodeStatus::Malformed);
        }

        let chunk1_new_lz = (flags & CHUNK1_IS_NEW_LZ) != 0;
        let lit_mode1 = if (flags & CHUNK1_SUB_LITERAL) != 0 { 0 } else { 1 };
        let chunk1_comp = src_len - first_chunk_comp;
        let chunk1_dst = dst_len - CHUNK_SIZE;

        let first =
            decode_sub_chunk(src, 0, first_chunk_comp, &mut out_buf, 0, CHUNK_SIZE, chunk0_new_lz, true, lit_mode0)?;
        if first != KrakenDecodeStatus::Success {
            return Ok(first);
        }

        // The second sub-chunk normally continues the block window and may back-reference the first sub-chunk's bytes
        // via the shared destination buffer; the restart flag makes it decode as its own window at position 0 with a
        // fresh seed.
        status = decode_sub_chunk(
            src,
            first_chunk_comp,
            chunk1_comp,
            &mut out_buf,
            CHUNK_SIZE,
            chunk1_dst,
            chunk1_new_lz,
            (flags & CHUNK1_RESTART_BIT) != 0,
            lit_mode1,
        )?;
    }

    if status == KrakenDecodeStatus::Success {
        dst.copy_from_slice(&out_buf);
    }
    Ok(status)
}

/// Decodes one sub-chunk into `out_buf`. A sub-chunk whose compressed length equals its uncompressed length is a
/// verbatim copy; otherwise it is a newLZ sub-chunk when `new_lz` is set and a bare entropy array when it is not.
/// `restart` selects a fresh LZ window (own seed, no back-references) instead of continuing the block window.
#[allow(clippy::too_many_arguments)]
fn decode_sub_chunk(
    src: &[u8],
    src_start: i32,
    src_len: i32,
    out_buf: &mut [u8],
    dst_start: i32,
    dst_len: i32,
    new_lz: bool,
    restart: bool,
    lit_mode: i32,
) -> K<KrakenDecodeStatus> {
    if src_len < 0
        || src_start + src_len > src.len() as i32
        || dst_len < 0
        || dst_start + dst_len > out_buf.len() as i32
    {
        return Ok(KrakenDecodeStatus::Malformed);
    }
    if src_len == dst_len {
        array_copy(src, src_start, out_buf, dst_start, dst_len)?;
        return Ok(KrakenDecodeStatus::Success);
    }
    if new_lz {
        decode_chunk(src, src_start, src_len, out_buf, dst_start, dst_len, restart, lit_mode)
    } else {
        decode_bare_entropy(src, src_start, src_len, out_buf, dst_start, dst_len)
    }
}

/// Decodes a bare entropy array (no seed, no LZ framing): a single `decode_bytes` array expanding to exactly
/// `dst_len` bytes, consuming its entire source span.
fn decode_bare_entropy(
    src: &[u8],
    src_start: i32,
    src_len: i32,
    out_buf: &mut [u8],
    dst_start: i32,
    dst_len: i32,
) -> K<KrakenDecodeStatus> {
    if src_len < 0
        || src_start + src_len > src.len() as i32
        || dst_len < 0
        || dst_start + dst_len > out_buf.len() as i32
    {
        return Ok(KrakenDecodeStatus::Malformed);
    }

    let (used, dec) = decode_bytes(src, src_start, src_start + src_len, dst_len)?;
    if used < 0 {
        return Ok(if used == -2 { KrakenDecodeStatus::UnsupportedEntropy } else { KrakenDecodeStatus::Malformed });
    }
    if used != src_len || dec.len() as i32 != dst_len {
        return Ok(KrakenDecodeStatus::Malformed);
    }

    array_copy(&dec, 0, out_buf, dst_start, dst_len)?;
    Ok(KrakenDecodeStatus::Success)
}

/// Holds the four decoded streams of a single newLZ sub-chunk.
#[derive(Default)]
struct LzStreams {
    literals: Vec<u8>,
    commands: Vec<u8>,
    distances: Vec<i32>,
    lengths: Vec<i32>,
}

/// Decodes one newLZ sub-chunk covering [`dst_start`, `dst_start + dst_size`) of the shared block buffer `dst`.
/// Matches may reference any earlier byte.
#[allow(clippy::too_many_arguments)]
fn decode_chunk(
    src: &[u8],
    src_start: i32,
    src_len: i32,
    dst: &mut [u8],
    dst_start: i32,
    dst_size: i32,
    with_seed: bool,
    literal_mode: i32,
) -> K<KrakenDecodeStatus> {
    if dst_size <= 0 || dst_start + dst_size > dst.len() as i32 || src_len < 0 || src_start + src_len > src.len() as i32
    {
        return Ok(KrakenDecodeStatus::Malformed);
    }

    let src_end = src_start + src_len;
    let offset = if with_seed { 0 } else { dst_start };

    let mut streams = LzStreams::default();
    let rc = read_lz_table(src, src_start, src_end, dst, dst_start, dst_size, offset, &mut streams)?;
    if rc < 0 {
        return Ok(if rc == -2 { KrakenDecodeStatus::UnsupportedEntropy } else { KrakenDecodeStatus::Malformed });
    }

    let ok = process_lz_runs(literal_mode, dst, dst_start, dst_size, offset, &streams)?;
    Ok(if ok { KrakenDecodeStatus::Success } else { KrakenDecodeStatus::Malformed })
}

// =====================================================================================
//  Table reading: seed copy, excess framing, and the four entropy streams.
// =====================================================================================
/// Returns the source position after the tables, or -1 malformed / -2 unsupported entropy type.
#[allow(clippy::too_many_arguments)]
fn read_lz_table(
    src: &[u8],
    mut sp: i32,
    mut src_end: i32,
    dst: &mut [u8],
    dst_start: i32,
    dst_size: i32,
    offset: i32,
    lzt: &mut LzStreams,
) -> K<i32> {
    // A seeded sub-chunk carries an 8-byte literal seed at its head.
    if offset == 0 {
        if src_end - sp < SEED_SIZE {
            return Ok(-1);
        }
        array_copy(src, sp, dst, dst_start, SEED_SIZE)?;
        sp += SEED_SIZE;
    }

    // Excess framing: the post-seed control byte's 0x80 bit marks a trailing substream holding the length escapes;
    // the low bits encode its byte count (with a continuation byte when the count exceeds 0x1F).
    let mut excess_flag = false;
    let mut excess_count: i32 = 0;
    if sp < src_end && (at(src, sp)? & 0x80) != 0 {
        let flag = at(src, sp)?;
        sp += 1;
        if (flag & 0xC0) != 0x80 {
            return Ok(-1); // reserved flag bits set
        }
        excess_flag = true;
        excess_count = i32::from(flag & 0x3F);
        if excess_count > 0x1F {
            if sp >= src_end {
                return Ok(-1);
            }
            excess_count += i32::from(at(src, sp)?) * 0x20;
            sp += 1;
        }
        src_end -= excess_count;
        if src_end < sp {
            return Ok(-1);
        }
    }

    // Literal stream (bounded by dst_size).
    let (n, lit) = decode_bytes(src, sp, src_end, dst_size)?;
    if n < 0 {
        return Ok(n);
    }
    sp += n;
    lzt.literals = lit;

    // Command stream (bounded by dst_size).
    let (n, cmd) = decode_bytes(src, sp, src_end, dst_size)?;
    if n < 0 {
        return Ok(n);
    }
    sp += n;
    let cmd_count = cmd.len() as i32;
    lzt.commands = cmd;

    if src_end - sp < 3 {
        return Ok(-1);
    }

    let mut offs_scaling: i32 = 0;
    let mut packed_offs_extra: Vec<u8> = Vec::new();
    let packed_offs: Vec<u8>;

    if (at(src, sp)? & 0x80) != 0 {
        // Distances coded across two tables.
        offs_scaling = i32::from(at(src, sp)?) - 127;
        sp += 1;
        let (n, offs) = decode_bytes(src, sp, src_end, cmd_count)?;
        if n < 0 {
            return Ok(n);
        }
        sp += n;
        packed_offs = offs;
        if offs_scaling != 1 {
            let (n, extra) = decode_bytes(src, sp, src_end, packed_offs.len() as i32)?;
            if n < 0 {
                return Ok(n);
            }
            if extra.len() != packed_offs.len() {
                return Ok(-1);
            }
            sp += n;
            packed_offs_extra = extra;
        }
    } else {
        let (n, offs) = decode_bytes(src, sp, src_end, cmd_count)?;
        if n < 0 {
            return Ok(n);
        }
        sp += n;
        packed_offs = offs;
    }
    let offs_count = packed_offs.len();

    // Packed literal-length stream (bounded by dst_size / 4).
    let (n, packed_lit_len) = decode_bytes(src, sp, src_end, dst_size >> 2)?;
    if n < 0 {
        return Ok(n);
    }
    sp += n;
    let len_count = packed_lit_len.len();

    lzt.distances = vec![0i32; offs_count];
    lzt.lengths = vec![0i32; len_count];

    let unpacked = unpack_offsets(
        src,
        sp,
        src_end,
        excess_flag,
        excess_count,
        &packed_offs,
        offs_scaling,
        &packed_offs_extra,
        &packed_lit_len,
        &mut lzt.distances,
        &mut lzt.lengths,
    )?;
    Ok(if unpacked { sp } else { -1 })
}

// =====================================================================================
//  Distance/length unpacking from the trailing bit-packed region.
// =====================================================================================
#[allow(clippy::too_many_arguments)]
fn unpack_offsets(
    src: &[u8],
    bs_begin: i32,
    bs_end: i32,
    excess_flag: bool,
    excess_count: i32,
    packed_offs: &[u8],
    offs_scaling: i32,
    packed_offs_extra: &[u8],
    packed_lit_len: &[u8],
    offs_stream: &mut [i32],
    len_stream: &mut [i32],
) -> K<bool> {
    let offs_count = packed_offs.len();
    let mut fwd = BitReader::forward(src, bs_begin, bs_end);
    let mut bwd = BitReader::backward(src, bs_begin, bs_end);

    let mut u32_len_stream_size: i32 = 0;
    if !excess_flag {
        if bwd.bits < 0x2000 {
            return Ok(false);
        }
        let mut nn = 31 - most_significant_bit(bwd.bits);
        bwd.bit_pos += nn;
        bwd.bits = bwd.bits.wrapping_shl(nn as u32);
        bwd.refill_backward();
        nn += 1;
        u32_len_stream_size = (bwd.bits.wrapping_shr((32 - nn) as u32)).wrapping_sub(1) as i32;
        bwd.bit_pos += nn;
        bwd.bits = bwd.bits.wrapping_shl(nn as u32);
        bwd.refill_backward();
    } else {
        for &value in packed_lit_len {
            if value == 255 {
                u32_len_stream_size += 1;
            }
        }
    }

    if offs_scaling == 0 {
        let mut i = 0;
        while i < offs_count {
            offs_stream[i] = (fwd.read_distance(u32::from(packed_offs[i])) as i32).wrapping_neg();
            i += 1;
            if i >= offs_count {
                break;
            }
            offs_stream[i] = (bwd.read_distance_backward(u32::from(packed_offs[i])) as i32).wrapping_neg();
            i += 1;
        }
    } else {
        let mut i = 0;
        while i < offs_count {
            let mut cmd = u32::from(packed_offs[i]);
            if (cmd >> 3) > 26 {
                return Ok(false);
            }
            let mut off = ((8 + (cmd & 7)) << (cmd >> 3)) | fwd.read_extra((cmd >> 3) as i32);
            offs_stream[i] = 8i32.wrapping_sub(off as i32);
            i += 1;
            if i >= offs_count {
                break;
            }
            cmd = u32::from(packed_offs[i]);
            if (cmd >> 3) > 26 {
                return Ok(false);
            }
            off = ((8 + (cmd & 7)) << (cmd >> 3)) | bwd.read_extra_backward((cmd >> 3) as i32);
            offs_stream[i] = 8i32.wrapping_sub(off as i32);
            i += 1;
        }
        if offs_scaling != 1 {
            combine_scaled_distances(offs_stream, offs_scaling, packed_offs_extra)?;
        }
    }

    if u32_len_stream_size > 512 {
        return Ok(false);
    }
    if u32_len_stream_size < 0 {
        return Err(KrakenThrow::Overflow); // new uint[negative]
    }
    let size = u32_len_stream_size as usize;
    let mut u32s = vec![0u32; size];

    if excess_flag {
        let mut ea = BitReader::forward(src, bs_end, bs_end + excess_count);
        let mut eb = BitReader::backward(src, bs_end, bs_end + excess_count);
        let mut i = 0;
        while i + 1 < size {
            let Some(a) = ea.read_length() else { return Ok(false) };
            u32s[i] = a;
            let Some(b) = eb.read_length_backward() else { return Ok(false) };
            u32s[i + 1] = b;
            i += 2;
        }
        if i < size {
            let Some(a) = ea.read_length() else { return Ok(false) };
            u32s[i] = a;
        }
    } else {
        let mut i = 0;
        while i + 1 < size {
            let Some(a) = fwd.read_length() else { return Ok(false) };
            u32s[i] = a;
            let Some(b) = bwd.read_length_backward() else { return Ok(false) };
            u32s[i + 1] = b;
            i += 2;
        }
        if i < size {
            let Some(a) = fwd.read_length() else { return Ok(false) };
            u32s[i] = a;
        }
    }

    let a_seam = fwd.p - ((24 - fwd.bit_pos) >> 3);
    let b_seam = bwd.p + ((24 - bwd.bit_pos) >> 3);
    if a_seam != b_seam && !excess_flag {
        return Ok(false);
    }

    let mut u = 0usize;
    for (i, &packed) in packed_lit_len.iter().enumerate() {
        let mut v = u32::from(packed);
        if v == 255 {
            if u >= size {
                return Ok(false);
            }
            v = u32s[u].wrapping_add(255);
            u += 1;
        }
        len_stream[i] = (v as i32).wrapping_add(3);
    }
    Ok(u == size)
}

fn combine_scaled_distances(offs: &mut [i32], scale: i32, extra: &[u8]) -> K<()> {
    for (i, off) in offs.iter_mut().enumerate() {
        let byte = *extra.get(i).ok_or(KrakenThrow::IndexOutOfRange)?;
        *off = i32::from(byte as i8).wrapping_sub(off.wrapping_mul(scale));
    }
    Ok(())
}

// =====================================================================================
//  decode_bytes dispatcher: raw/memcpy (type 0) and Huffman (types 2/4).
// =====================================================================================
/// Returns the number of source bytes consumed (or -1 malformed / -2 unsupported type) and the decoded array.
fn decode_bytes(src: &[u8], mut sp: i32, src_end: i32, output_cap: i32) -> K<(i32, Vec<u8>)> {
    let src_org = sp;

    if src_end - sp < 2 {
        return Ok((-1, Vec::new()));
    }

    let first = at(src, sp)?;
    let chunk_type = i32::from((first >> 4) & 0x7);
    let src_size: i32;
    let dst_size: i32;

    if chunk_type == 0 {
        // Raw / memcpy: either a 12-bit short form or a 24-bit long form.
        if first >= 0x80 {
            src_size = ((i32::from(first) << 8) | i32::from(at(src, sp + 1)?)) & 0xFFF;
            sp += 2;
        } else {
            if src_end - sp < 3 {
                return Ok((-1, Vec::new()));
            }
            src_size = (i32::from(first) << 16) | (i32::from(at(src, sp + 1)?) << 8) | i32::from(at(src, sp + 2)?);
            if (src_size & !0x3FFFF) != 0 {
                return Ok((-1, Vec::new()));
            }
            sp += 3;
        }
        if src_size > output_cap || src_end - sp < src_size {
            return Ok((-1, Vec::new()));
        }
        let mut output = vec![0u8; src_size as usize];
        array_copy(src, sp, &mut output, 0, src_size)?;
        return Ok((sp + src_size - src_org, output));
    }

    // Entropy modes carry src_size + dst_size in their framing.
    if first >= 0x80 {
        if src_end - sp < 3 {
            return Ok((-1, Vec::new()));
        }
        let bits = (u32::from(first) << 16) | (u32::from(at(src, sp + 1)?) << 8) | u32::from(at(src, sp + 2)?);
        src_size = (bits & 0x3FF) as i32;
        dst_size = src_size + ((bits >> 10) & 0x3FF) as i32 + 1;
        sp += 3;
    } else {
        if src_end - sp < 5 {
            return Ok((-1, Vec::new()));
        }
        let bits = (u32::from(at(src, sp + 1)?) << 24)
            | (u32::from(at(src, sp + 2)?) << 16)
            | (u32::from(at(src, sp + 3)?) << 8)
            | u32::from(at(src, sp + 4)?);
        src_size = (bits & 0x3FFFF) as i32;
        dst_size = (((bits >> 18) | (u32::from(first) << 14)) & 0x3FFFF) as i32 + 1;
        if src_size >= dst_size {
            return Ok((-1, Vec::new()));
        }
        sp += 5;
    }
    if src_end - sp < src_size || dst_size > output_cap {
        return Ok((-1, Vec::new()));
    }

    let mut output = vec![0u8; dst_size as usize];
    let used = match chunk_type {
        2 | 4 => decode_huffman(src, sp, src_size, &mut output, dst_size, chunk_type >> 1)?,
        // 1 (TANS), 3 (RLE), 5 (recursive): not emitted by the packages this tool targets.
        _ => return Ok((-2, Vec::new())),
    };
    if used != src_size {
        return Ok((-1, Vec::new()));
    }
    Ok((sp + src_size - src_org, output))
}

// =====================================================================================
//  Huffman decoding: code-length readers, LUT build, and the 3-stream scalar core.
// =====================================================================================
const CODE_PREFIX_BASE: [u32; 12] = [0x0, 0x0, 0x2, 0x6, 0xE, 0x1E, 0x3E, 0x7E, 0xFE, 0x1FE, 0x2FE, 0x3FE];

const SYMS_SIZE: usize = 1280;

fn decode_huffman(
    src: &[u8],
    src_start: i32,
    src_size: i32,
    output: &mut [u8],
    output_size: i32,
    huff_type: i32,
) -> K<i32> {
    let src_end = src_start + src_size;
    let mut bits = BitReader::forward(src, src_start, src_end);

    let mut code_prefix = CODE_PREFIX_BASE;
    let mut syms = [0u8; SYMS_SIZE];

    let num_syms = if bits.read_bit_no_refill() == 0 {
        huff_read_code_lengths_old(&mut bits, &mut syms, &mut code_prefix)?
    } else if bits.read_bit_no_refill() == 0 {
        huff_read_code_lengths_new(&mut bits, &mut syms, &mut code_prefix)?
    } else {
        return Ok(-1);
    };

    if num_syms < 1 {
        return Ok(-1);
    }

    let mut sp = bits.p - ((24 - bits.bit_pos) / 8);

    if num_syms == 1 {
        let fill = syms[0];
        for i in 0..output_size {
            put(output, i, fill)?;
        }
        return Ok(src_size);
    }

    let mut lut = HuffLookup::new();
    if !huff_build_lookup(&CODE_PREFIX_BASE, &code_prefix, &mut lut, &syms)? {
        return Ok(-1);
    }

    let mut rev = HuffLookup::new();
    reverse_bits_2048(&lut.bits_to_len, &mut rev.bits_to_len);
    reverse_bits_2048(&lut.bits_to_sym, &mut rev.bits_to_sym);

    if huff_type == 1 {
        if sp + 3 > src_end {
            return Ok(-1);
        }
        let split_mid = i32::from(at(src, sp)?) | (i32::from(at(src, sp + 1)?) << 8);
        sp += 2;
        let mut hr = HuffStreamReader::new(0, output_size, sp, src_end, sp + split_mid);
        if !decode_huffman_core(&mut hr, src, output, &rev)? {
            return Ok(-1);
        }
    } else {
        if sp + 6 > src_end {
            return Ok(-1);
        }
        let half_out = (output_size + 1) >> 1;
        let split_mid =
            i32::from(at(src, sp)?) | (i32::from(at(src, sp + 1)?) << 8) | (i32::from(at(src, sp + 2)?) << 16);
        sp += 3;
        if split_mid > src_end - sp {
            return Ok(-1);
        }
        let src_mid = sp + split_mid;
        let split_left = i32::from(at(src, sp)?) | (i32::from(at(src, sp + 1)?) << 8);
        sp += 2;
        if src_mid - sp < split_left + 2 || src_end - src_mid < 3 {
            return Ok(-1);
        }
        let split_right = i32::from(at(src, src_mid)?) | (i32::from(at(src, src_mid + 1)?) << 8);
        if src_end - (src_mid + 2) < split_right + 2 {
            return Ok(-1);
        }

        let mut hr1 = HuffStreamReader::new(0, half_out, sp, src_mid, sp + split_left);
        if !decode_huffman_core(&mut hr1, src, output, &rev)? {
            return Ok(-1);
        }

        let mut hr2 = HuffStreamReader::new(half_out, output_size, src_mid + 2, src_end, src_mid + 2 + split_right);
        if !decode_huffman_core(&mut hr2, src, output, &rev)? {
            return Ok(-1);
        }
    }
    Ok(src_size)
}

struct HuffLookup {
    bits_to_len: Vec<u8>,
    bits_to_sym: Vec<u8>,
}

impl HuffLookup {
    fn new() -> Self {
        Self { bits_to_len: vec![0u8; 2048 + 16], bits_to_sym: vec![0u8; 2048 + 16] }
    }
}

fn huff_build_lookup(
    prefix_base: &[u32; 12],
    prefix_cur: &[u32; 12],
    lut: &mut HuffLookup,
    syms: &[u8; SYMS_SIZE],
) -> K<bool> {
    let mut currslot: u32 = 0;
    for i in 1..11u32 {
        let start = prefix_base[i as usize];
        let count = prefix_cur[i as usize].wrapping_sub(start);
        if count != 0 {
            let stepsize = 1u32 << (11 - i);
            let num_to_set = count.wrapping_shl(11 - i);
            if currslot.wrapping_add(num_to_set) > 2048 {
                return Ok(false);
            }
            fill_byte(&mut lut.bits_to_len, currslot as i32, i as u8, num_to_set as i32)?;
            let mut p = currslot as i32;
            let mut j: u32 = 0;
            while j != count {
                let sym = *syms.get(start.wrapping_add(j) as usize).ok_or(KrakenThrow::IndexOutOfRange)?;
                fill_byte(&mut lut.bits_to_sym, p, sym, stepsize as i32)?;
                j = j.wrapping_add(1);
                p = p.wrapping_add(stepsize as i32);
            }
            currslot += num_to_set;
        }
    }
    if prefix_cur[11].wrapping_sub(prefix_base[11]) != 0 {
        let num_to_set = prefix_cur[11].wrapping_sub(prefix_base[11]);
        if currslot.wrapping_add(num_to_set) > 2048 {
            return Ok(false);
        }
        fill_byte(&mut lut.bits_to_len, currslot as i32, 11, num_to_set as i32)?;
        array_copy(syms, prefix_base[11] as i32, &mut lut.bits_to_sym, currslot as i32, num_to_set as i32)?;
        currslot += num_to_set;
    }
    Ok(currslot == 2048)
}

fn fill_byte(dst: &mut [u8], off: i32, value: u8, n: i32) -> K<()> {
    for i in 0..n {
        put(dst, off.wrapping_add(i), value)?;
    }
    Ok(())
}

/// `output[i] = input[reverse-low-11-bits(i)]`: MSB-first LUT to LSB-first form.
fn reverse_bits_2048(input: &[u8], output: &mut [u8]) {
    for i in 0..2048usize {
        output[i] = input[reverse11(i)];
    }
}

fn reverse11(mut v: usize) -> usize {
    let mut r = 0;
    for _ in 0..11 {
        r = (r << 1) | (v & 1);
        v >>= 1;
    }
    r
}

/// `syms[codePrefix[codelen]++] = (byte)sym`.
fn push_sym(syms: &mut [u8; SYMS_SIZE], code_prefix: &mut [u32; 12], codelen: i32, sym: i32) -> K<()> {
    let slot = usize::try_from(codelen).ok().and_then(|i| code_prefix.get_mut(i)).ok_or(KrakenThrow::IndexOutOfRange)?;
    let index = *slot;
    *slot = slot.wrapping_add(1);
    *syms.get_mut(index as usize).ok_or(KrakenThrow::IndexOutOfRange)? = sym as u8;
    Ok(())
}

fn huff_read_code_lengths_old(
    bits: &mut BitReader<'_>,
    syms: &mut [u8; SYMS_SIZE],
    code_prefix: &mut [u32; 12],
) -> K<i32> {
    if bits.read_bit_no_refill() != 0 {
        let mut sym: i32 = 0;
        let mut num_symbols: i32 = 0;
        let mut avg_bits_x4: i32 = 32;
        let forced_bits = bits.read_bits_no_refill(2) as i32;
        let thres: u32 = 1u32.wrapping_shl((31 - (20u32 >> forced_bits) as i32) as u32);
        let mut skip = bits.read_bit() != 0;

        loop {
            if !skip {
                if (bits.bits & 0xFF00_0000) == 0 {
                    return Ok(-1);
                }
                let width = 2 * (count_leading_zeros(bits.bits) + 1);
                sym = sym.wrapping_add((bits.read_bits_no_refill(width) as i32).wrapping_sub(2).wrapping_add(1));
                if sym >= 256 {
                    break;
                }
            }
            skip = false;

            bits.refill();
            if (bits.bits & 0xFF00_0000) == 0 {
                return Ok(-1);
            }
            let width = 2 * (count_leading_zeros(bits.bits) + 1);
            let mut n = (bits.read_bits_no_refill(width) as i32).wrapping_sub(2).wrapping_add(1);
            if sym.wrapping_add(n) > 256 {
                return Ok(-1);
            }
            bits.refill();
            num_symbols = num_symbols.wrapping_add(n);
            loop {
                if bits.bits < thres {
                    return Ok(-1);
                }
                let lz = count_leading_zeros(bits.bits);
                let v = (bits.read_bits_no_refill(lz + forced_bits + 1) as i32)
                    .wrapping_add((lz - 1).wrapping_shl(forced_bits as u32));
                let codelen = ((-(v & 1)) ^ (v >> 1)).wrapping_add((avg_bits_x4 + 2) >> 2);
                if !(1..=11).contains(&codelen) {
                    return Ok(-1);
                }
                avg_bits_x4 = codelen + ((3 * avg_bits_x4 + 2) >> 2);
                bits.refill();
                push_sym(syms, code_prefix, codelen, sym)?;
                sym = sym.wrapping_add(1);
                n = n.wrapping_sub(1);
                if n == 0 {
                    break;
                }
            }

            if sym == 256 {
                break;
            }
        }
        Ok(if sym == 256 && num_symbols >= 2 { num_symbols } else { -1 })
    } else {
        let num_symbols = bits.read_bits_no_refill(8) as i32;
        if num_symbols == 0 {
            return Ok(-1);
        }
        if num_symbols == 1 {
            syms[0] = bits.read_bits_no_refill(8) as u8;
        } else {
            let codelen_bits = bits.read_bits_no_refill(3) as i32;
            if codelen_bits > 4 {
                return Ok(-1);
            }
            for _ in 0..num_symbols {
                bits.refill();
                let sym = bits.read_bits_no_refill(8) as i32;
                let codelen = bits.read_bits_no_refill_zero(codelen_bits) as i32 + 1;
                if codelen > 11 {
                    return Ok(-1);
                }
                push_sym(syms, code_prefix, codelen, sym)?;
            }
        }
        Ok(num_symbols)
    }
}

const CODE_LEN_SIZE: usize = 512 + 16;

fn huff_read_code_lengths_new(
    bits: &mut BitReader<'_>,
    syms: &mut [u8; SYMS_SIZE],
    code_prefix: &mut [u32; 12],
) -> K<i32> {
    let forced_bits = bits.read_bits_no_refill(2) as i32;
    let num_symbols = bits.read_bits_no_refill(8) as i32 + 1;
    let fluff = bits.read_fluff(num_symbols);

    let mut code_len = [0u8; CODE_LEN_SIZE];
    let mut br2 = GolombReader {
        data: bits.data,
        bit_pos: (bits.bit_pos - 24) & 7,
        end: bits.bound,
        p: bits.p - ((24 - bits.bit_pos + 7) >> 3),
    };

    if !decode_golomb_rice_lengths(&mut code_len, num_symbols + fluff, &mut br2) {
        return Ok(-1);
    }
    for z in 0..16 {
        put(&mut code_len, num_symbols + fluff + z, 0)?;
    }
    if !decode_golomb_rice_bits(&mut code_len, num_symbols, forced_bits, &mut br2) {
        return Ok(-1);
    }

    bits.bit_pos = 24;
    bits.p = br2.p;
    bits.bits = 0;
    bits.refill();
    bits.bits = bits.bits.wrapping_shl(br2.bit_pos as u32);
    bits.bit_pos += br2.bit_pos;

    let mut running_sum: u32 = 0x1e;
    for i in 0..num_symbols {
        let mut v = i32::from(at(&code_len, i)?);
        v = (-(v & 1)) ^ (v >> 1);
        let cl = v + (running_sum >> 2) as i32 + 1;
        if !(1..=11).contains(&cl) {
            return Ok(-1);
        }
        put(&mut code_len, i, cl as u8)?;
        running_sum = (running_sum as i32).wrapping_add(v) as u32;
    }

    let mut range = [HuffRange::default(); 128];
    let ranges = huff_convert_to_ranges(&mut range, num_symbols, fluff, &code_len, num_symbols, bits)?;
    if ranges <= 0 {
        return Ok(-1);
    }

    let mut cp: i32 = 0;
    for entry in range.iter().take(ranges as usize) {
        let mut sym = entry.symbol;
        let mut nn = entry.num;
        loop {
            let codelen = i32::from(at(&code_len, cp)?);
            cp += 1;
            push_sym(syms, code_prefix, codelen, sym)?;
            sym = sym.wrapping_add(1);
            nn = nn.wrapping_sub(1);
            if nn == 0 {
                break;
            }
        }
    }
    Ok(num_symbols)
}

#[derive(Clone, Copy, Default)]
struct HuffRange {
    symbol: i32,
    num: i32,
}

fn huff_convert_to_ranges(
    range: &mut [HuffRange; 128],
    num_symbols: i32,
    p: i32,
    symlen: &[u8],
    mut symlen_off: i32,
    bits: &mut BitReader<'_>,
) -> K<i32> {
    let num_ranges = p >> 1;
    let mut sym_idx: i32 = 0;

    if (p & 1) != 0 {
        bits.refill();
        let v = i32::from(at(symlen, symlen_off)?);
        symlen_off += 1;
        if v >= 8 {
            return Ok(-1);
        }
        sym_idx = bits.read_bits_no_refill(v + 1) as i32 + (1 << (v + 1)) - 1;
    }
    let mut syms_used: i32 = 0;

    for i in 0..num_ranges {
        bits.refill();
        let mut v = i32::from(at(symlen, symlen_off)?);
        if v >= 9 {
            return Ok(-1);
        }
        let num = bits.read_bits_no_refill_zero(v) as i32 + (1 << v);
        v = i32::from(at(symlen, symlen_off + 1)?);
        if v >= 8 {
            return Ok(-1);
        }
        let space = bits.read_bits_no_refill(v + 1) as i32 + (1 << (v + 1)) - 1;
        let slot = usize::try_from(i).ok().and_then(|index| range.get_mut(index)).ok_or(KrakenThrow::IndexOutOfRange)?;
        slot.symbol = sym_idx;
        slot.num = num;
        syms_used += num;
        sym_idx += num + space;
        symlen_off += 2;
    }

    if sym_idx >= 256 || syms_used >= num_symbols || sym_idx + num_symbols - syms_used > 256 {
        return Ok(-1);
    }

    let last =
        usize::try_from(num_ranges).ok().and_then(|index| range.get_mut(index)).ok_or(KrakenThrow::IndexOutOfRange)?;
    last.symbol = sym_idx;
    last.num = num_symbols - syms_used;
    Ok(num_ranges + 1)
}

struct HuffStreamReader {
    src: i32,
    src_end: i32,
    src_mid: i32,
    src_mid_original: i32,
    out_off: i32,
    out_end: i32,
}

impl HuffStreamReader {
    fn new(out_off: i32, out_end: i32, src: i32, src_end: i32, src_mid: i32) -> Self {
        Self { src, src_end, src_mid, src_mid_original: src_mid, out_off, out_end }
    }
}

/// 3-stream scalar Huffman core.
fn decode_huffman_core(hr: &mut HuffStreamReader, data: &[u8], outp: &mut [u8], lut: &HuffLookup) -> K<bool> {
    let b2len = &lut.bits_to_len;
    let b2sym = &lut.bits_to_sym;

    let mut src = hr.src;
    let mut src_bits: u32 = 0;
    let mut src_bitpos: i32 = 0;
    let mut src_mid = hr.src_mid;
    let mut src_mid_bits: u32 = 0;
    let mut src_mid_bitpos: i32 = 0;
    let mut src_end = hr.src_end;
    let mut src_end_bits: u32 = 0;
    let mut src_end_bitpos: i32 = 0;

    let mut dst = hr.out_off;
    let dst_end = hr.out_end;

    if src > src_mid {
        return Ok(false);
    }

    loop {
        if dst >= dst_end {
            break;
        }

        if src_mid - src <= 1 {
            if src_mid - src == 1 {
                src_bits |= u32::from(at(data, src)?).wrapping_shl(src_bitpos as u32);
            }
        } else {
            let word = u32::from(at(data, src)?) | (u32::from(at(data, src + 1)?) << 8);
            src_bits |= word.wrapping_shl(src_bitpos as u32);
        }
        let mut k = (src_bits & 0x7FF) as usize;
        let mut n = i32::from(b2len[k]);
        src_bitpos -= n;
        src_bits = src_bits.wrapping_shr(n as u32);
        put(outp, dst, b2sym[k])?;
        dst += 1;
        src += (7 - src_bitpos) >> 3;
        src_bitpos &= 7;

        if dst < dst_end {
            if src_end - src_mid <= 1 {
                if src_end - src_mid == 1 {
                    let byte = u32::from(at(data, src_mid)?);
                    src_end_bits |= byte.wrapping_shl(src_end_bitpos as u32);
                    src_mid_bits |= byte.wrapping_shl(src_mid_bitpos as u32);
                }
            } else {
                let vv = u32::from(at(data, src_end - 2)?) | (u32::from(at(data, src_end - 1)?) << 8);
                src_end_bits |= (((vv >> 8) | (vv << 8)) & 0xFFFF).wrapping_shl(src_end_bitpos as u32);
                let word = u32::from(at(data, src_mid)?) | (u32::from(at(data, src_mid + 1)?) << 8);
                src_mid_bits |= word.wrapping_shl(src_mid_bitpos as u32);
            }
            k = (src_end_bits & 0x7FF) as usize;
            n = i32::from(b2len[k]);
            put(outp, dst, b2sym[k])?;
            dst += 1;
            src_end_bitpos -= n;
            src_end_bits = src_end_bits.wrapping_shr(n as u32);
            src_end -= (7 - src_end_bitpos) >> 3;
            src_end_bitpos &= 7;
            if dst < dst_end {
                k = (src_mid_bits & 0x7FF) as usize;
                n = i32::from(b2len[k]);
                put(outp, dst, b2sym[k])?;
                dst += 1;
                src_mid_bitpos -= n;
                src_mid_bits = src_mid_bits.wrapping_shr(n as u32);
                src_mid += (7 - src_mid_bitpos) >> 3;
                src_mid_bitpos &= 7;
            }
        }
        if src > src_mid || src_mid > src_end {
            return Ok(false);
        }
    }
    if src != hr.src_mid_original || src_end != src_mid {
        return Ok(false);
    }
    hr.src = src;
    hr.src_mid = src_mid;
    hr.src_end = src_end;
    Ok(true)
}

// =====================================================================================
//  Golomb-Rice length/bit decoding.
// =====================================================================================
struct GolombReader<'a> {
    data: &'a [u8],
    p: i32,
    end: i32,
    bit_pos: i32,
}

fn decode_golomb_rice_lengths(dst: &mut [u8], size: i32, br: &mut GolombReader<'_>) -> bool {
    let mut p = br.p;
    let p_end = br.end;
    let mut dst_pos: i32 = 0;
    let dst_end = size;
    if p >= p_end {
        return false;
    }

    let mut count: i32 = -br.bit_pos;
    let mut v: u32 = u32::from(at_or_zero(br.data, p)) & (255u32 >> br.bit_pos);
    p += 1;
    loop {
        if v == 0 {
            count += 8;
        } else {
            let x = RICE_VALUE[v as usize];
            let lo = (count as u32).wrapping_add(x & 0x0F0F_0F0F);
            write_le32(dst, dst_pos, lo);
            write_le32(dst, dst_pos + 4, (x >> 4) & 0x0F0F_0F0F);
            dst_pos += i32::from(RICE_LENGTH[v as usize]);
            if dst_pos >= dst_end {
                break;
            }
            count = (x >> 28) as i32;
        }
        if p >= p_end {
            return false;
        }
        v = u32::from(at_or_zero(br.data, p));
        p += 1;
    }
    if dst_pos > dst_end {
        let mut nn = dst_pos - dst_end;
        loop {
            v &= v.wrapping_sub(1);
            nn -= 1;
            if nn == 0 {
                break;
            }
        }
    }
    let mut bitpos = 0;
    if (v & 1) == 0 {
        p -= 1;
        let q = least_significant_bit(v);
        bitpos = 8 - q;
    }
    br.p = p;
    br.bit_pos = bitpos;
    true
}

fn decode_golomb_rice_bits(dst: &mut [u8], size: i32, bitcount: i32, br: &mut GolombReader<'_>) -> bool {
    if bitcount == 0 {
        return true;
    }
    let mut dst_pos: i32 = 0;
    let dst_end = size;
    let mut p = br.p;
    let bitpos = br.bit_pos;

    let bits_required = bitpos + bitcount * size;
    let bytes_required = (bits_required + 7) >> 3;
    if bytes_required > br.end - p {
        return false;
    }

    br.p = p + (bits_required >> 3);
    br.bit_pos = bits_required & 7;

    let bak = read_le64(dst, dst_end);

    if bitcount == 1 {
        loop {
            let mut bits = u64::from((read_le32(br.data, p).swap_bytes() >> (24 - bitpos)) as u8);
            p += 1;
            bits = (bits | (bits << 28)) & 0xF_0000_000F;
            bits = (bits | (bits << 14)) & 0x3_0003_0003_0003;
            bits = (bits | (bits << 7)) & 0x0101_0101_0101_0101;
            let cur = read_le64(dst, dst_pos);
            write_le64(dst, dst_pos, cur.wrapping_mul(2).wrapping_add(bits.swap_bytes()));
            dst_pos += 8;
            if dst_pos >= dst_end {
                break;
            }
        }
    } else if bitcount == 2 {
        loop {
            let mut bits = u64::from((read_le32(br.data, p).swap_bytes() >> (16 - bitpos)) as u16);
            p += 2;
            bits = (bits | (bits << 24)) & 0xFF_0000_00FF;
            bits = (bits | (bits << 12)) & 0xF_000F_000F_000F;
            bits = (bits | (bits << 6)) & 0x0303_0303_0303_0303;
            let cur = read_le64(dst, dst_pos);
            write_le64(dst, dst_pos, cur.wrapping_mul(4).wrapping_add(bits.swap_bytes()));
            dst_pos += 8;
            if dst_pos >= dst_end {
                break;
            }
        }
    } else {
        // bitcount == 3
        loop {
            let mut bits = u64::from((read_le32(br.data, p).swap_bytes() >> (8 - bitpos)) & 0xFF_FFFF);
            p += 3;
            bits = (bits | (bits << 20)) & 0xFFF_0000_0FFF;
            bits = (bits | (bits << 10)) & 0x3F_003F_003F_003F;
            bits = (bits | (bits << 5)) & 0x0707_0707_0707_0707;
            let cur = read_le64(dst, dst_pos);
            write_le64(dst, dst_pos, cur.wrapping_mul(8).wrapping_add(bits.swap_bytes()));
            dst_pos += 8;
            if dst_pos >= dst_end {
                break;
            }
        }
    }
    write_le64(dst, dst_end, bak);
    true
}

// =====================================================================================
//  LZ run reconstruction (raw and sub/delta literal modes).
// =====================================================================================
fn process_lz_runs(
    mode: i32,
    dst: &mut [u8],
    dst_start: i32,
    dst_size: i32,
    offset: i32,
    lzt: &LzStreams,
) -> K<bool> {
    let dst_end = dst_start + dst_size;
    let start = dst_start + if offset == 0 { SEED_SIZE } else { 0 };
    let dst_base_start = dst_start - offset;
    match mode {
        1 => process_lz_runs_impl(lzt, dst, start, dst_end, dst_base_start, false),
        0 => process_lz_runs_impl(lzt, dst, start, dst_end, dst_base_start, true),
        _ => Ok(false),
    }
}

/// `ProcessLzRunsRaw` (`sub_literals` false) and `ProcessLzRunsSub` (true): the two differ only in how a literal
/// becomes a byte (copied, or added to the byte at the last match offset).
fn process_lz_runs_impl(
    lzt: &LzStreams,
    dst: &mut [u8],
    mut dst_pos: i32,
    dst_end: i32,
    dst_start: i32,
    sub_literals: bool,
) -> K<bool> {
    let cmd = &lzt.commands;
    let len = &lzt.lengths;
    let mut len_pos: i32 = 0;
    let len_end = len.len() as i32;
    let lit = &lzt.literals;
    let mut lit_pos: i32 = 0;
    let lit_end = lit.len() as i32;
    let offs = &lzt.distances;
    let mut offs_pos: i32 = 0;
    let offs_end = offs.len() as i32;

    let mut recent = [0i32; 7];
    recent[3] = -8;
    recent[4] = -8;
    recent[5] = -8;
    let mut last_offset: i32 = -8;

    for &command in cmd {
        let f = u32::from(command);
        let mut litlen = f & 3;
        let offs_index = (f >> 6) as usize;
        let matchlen = (f >> 2) & 0xF;

        if litlen == 3 {
            if len_pos >= len_end {
                return Ok(false);
            }
            litlen = at_i32(len, len_pos)? as u32;
            len_pos += 1;
        }
        recent[6] = if offs_pos < offs_end { at_i32(offs, offs_pos)? } else { 0 };

        if litlen != 0 {
            // `int + uint` is `long` in C#.
            if i64::from(lit_pos) + i64::from(litlen) > i64::from(lit_end)
                || i64::from(dst_pos) + i64::from(litlen) > i64::from(dst_end)
            {
                return Ok(false);
            }
            copy_literals(dst, dst_pos, lit, lit_pos, litlen, sub_literals, last_offset)?;
            dst_pos = dst_pos.wrapping_add(litlen as i32);
            lit_pos = lit_pos.wrapping_add(litlen as i32);
        }

        let offset = recent[offs_index + 3];
        recent[offs_index + 3] = recent[offs_index + 2];
        recent[offs_index + 2] = recent[offs_index + 1];
        recent[offs_index + 1] = recent[offs_index];
        recent[3] = offset;
        last_offset = offset;

        offs_pos += ((offs_index as i32 + 1) & 4) >> 2;

        if dst_pos.wrapping_add(offset) < dst_start {
            return Ok(false);
        }
        let copy_from = dst_pos.wrapping_add(offset);

        let actual: u32;
        if matchlen != 15 {
            actual = matchlen + 2;
        } else {
            if len_pos >= len_end {
                return Ok(false);
            }
            actual = 14u32.wrapping_add(at_i32(len, len_pos)? as u32);
            len_pos += 1;
        }
        if i64::from(dst_pos) + i64::from(actual) > i64::from(dst_end) {
            return Ok(false);
        }
        copy_match(dst, dst_pos, copy_from, actual)?;
        dst_pos = dst_pos.wrapping_add(actual as i32);
    }

    if offs_pos != offs_end || len_pos != len_end {
        return Ok(false);
    }
    let final_len = dst_end.wrapping_sub(dst_pos);
    if final_len != lit_end - lit_pos {
        return Ok(false);
    }
    if final_len > 0 {
        copy_literals(dst, dst_pos, lit, lit_pos, final_len as u32, sub_literals, last_offset)?;
    }
    Ok(true)
}

/// The literal run of one command: `dst[dstPos + c] = lit[litPos + c]`, plus `dst[dstPos + c + lastOffset]` in
/// sub-literal mode.
fn copy_literals(
    dst: &mut [u8],
    dst_pos: i32,
    lit: &[u8],
    lit_pos: i32,
    count: u32,
    sub_literals: bool,
    last_offset: i32,
) -> K<()> {
    // The callers checked both ranges against the stream and block ends; the positions themselves never go negative.
    let (Ok(d), Ok(l)) = (usize::try_from(dst_pos), usize::try_from(lit_pos)) else {
        return Err(KrakenThrow::IndexOutOfRange);
    };
    let n = count as usize;
    if d + n > dst.len() || l + n > lit.len() {
        return Err(KrakenThrow::IndexOutOfRange);
    }
    if !sub_literals {
        dst[d..d + n].copy_from_slice(&lit[l..l + n]);
        return Ok(());
    }
    for c in 0..n {
        // `dstPos + (int)c + lastOffset`, an `int`.
        let from = dst_pos.wrapping_add(c as i32).wrapping_add(last_offset);
        let base = at(dst, from)?;
        dst[d + c] = lit[l + c].wrapping_add(base);
    }
    Ok(())
}

/// The match of one command: a byte-by-byte forward copy (the ranges may overlap), `dst[dstPos + c] = dst[copyFrom + c]`.
fn copy_match(dst: &mut [u8], dst_pos: i32, copy_from: i32, count: u32) -> K<()> {
    let n = i64::from(count);
    let (d, s) = (i64::from(dst_pos), i64::from(copy_from));
    let length = dst.len() as i64;
    if d >= 0 && s >= 0 && d + n <= length && s + n <= length {
        let (d, s) = (d as usize, s as usize);
        for c in 0..count as usize {
            dst[d + c] = dst[s + c];
        }
        return Ok(());
    }
    // Damaged input: fail on the same byte the C# loop would.
    for c in 0..n {
        let byte = at64(dst, s + c)?;
        put64(dst, d + c, byte)?;
    }
    Ok(())
}

// =====================================================================================
//  MSB-first bit reader (24-bit refill window), forward and backward.
// =====================================================================================
struct BitReader<'a> {
    data: &'a [u8],
    /// Current byte index.
    p: i32,
    /// Forward: exclusive high bound; backward: inclusive low bound.
    bound: i32,
    bits: u32,
    bit_pos: i32,
    backward: bool,
}

impl<'a> BitReader<'a> {
    fn forward(data: &'a [u8], start: i32, end: i32) -> Self {
        let mut reader = Self { data, p: start, bound: end, bits: 0, bit_pos: 24, backward: false };
        reader.refill_forward();
        reader
    }

    fn backward(data: &'a [u8], low: i32, high: i32) -> Self {
        let mut reader = Self { data, p: high, bound: low, bits: 0, bit_pos: 24, backward: true };
        reader.refill_backward();
        reader
    }

    /// `Data[P]` inside the reader's bounds. The bounds always lie inside the array (they are the source range the
    /// caller validated), so this cannot be out of range; a byte outside reads as 0 like the bytes past the bound.
    fn byte(&self, index: i32) -> u32 {
        u32::from(at_or_zero(self.data, index))
    }

    fn refill(&mut self) {
        if self.backward {
            self.refill_backward();
        } else {
            self.refill_forward();
        }
    }

    fn refill_forward(&mut self) {
        while self.bit_pos > 0 {
            let byte = if self.p < self.bound { self.byte(self.p) } else { 0 };
            self.bits |= byte.wrapping_shl(self.bit_pos as u32);
            self.bit_pos -= 8;
            self.p = self.p.wrapping_add(1);
        }
    }

    fn refill_backward(&mut self) {
        while self.bit_pos > 0 {
            self.p = self.p.wrapping_sub(1);
            let byte = if self.p >= self.bound { self.byte(self.p) } else { 0 };
            self.bits |= byte.wrapping_shl(self.bit_pos as u32);
            self.bit_pos -= 8;
        }
    }

    fn read_bit(&mut self) -> i32 {
        self.refill();
        self.read_bit_no_refill()
    }

    fn read_bit_no_refill(&mut self) -> i32 {
        let r = (self.bits >> 31) as i32;
        self.bits <<= 1;
        self.bit_pos += 1;
        r
    }

    fn read_bits_no_refill(&mut self, n: i32) -> u32 {
        let r = self.bits.wrapping_shr((32 - n) as u32);
        self.bits = self.bits.wrapping_shl(n as u32);
        self.bit_pos += n;
        r
    }

    fn read_bits_no_refill_zero(&mut self, n: i32) -> u32 {
        let r = (self.bits >> 1).wrapping_shr((31 - n) as u32);
        self.bits = self.bits.wrapping_shl(n as u32);
        self.bit_pos += n;
        r
    }

    fn read_fluff(&mut self, num_symbols: i32) -> i32 {
        if num_symbols == 256 {
            return 0;
        }
        let mut x = 257 - num_symbols;
        if x > num_symbols {
            x = num_symbols;
        }
        x *= 2;
        let y = most_significant_bit((x - 1) as u32) + 1;
        let v = self.bits.wrapping_shr((32 - y) as u32);
        let z = ((1i32 << y) - x) as u32;
        if (v >> 1) >= z {
            self.bits = self.bits.wrapping_shl(y as u32);
            self.bit_pos += y;
            v.wrapping_sub(z) as i32
        } else {
            self.bits = self.bits.wrapping_shl((y - 1) as u32);
            self.bit_pos += y - 1;
            (v >> 1) as i32
        }
    }

    fn read_extra(&mut self, n: i32) -> u32 {
        let rv = if n <= 24 {
            self.read_bits_no_refill_zero(n)
        } else {
            let high = self.read_bits_no_refill(24).wrapping_shl((n - 24) as u32);
            self.refill_forward();
            high.wrapping_add(self.read_bits_no_refill(n - 24))
        };
        self.refill_forward();
        rv
    }

    fn read_extra_backward(&mut self, n: i32) -> u32 {
        let rv = if n <= 24 {
            self.read_bits_no_refill_zero(n)
        } else {
            let high = self.read_bits_no_refill(24).wrapping_shl((n - 24) as u32);
            self.refill_backward();
            high.wrapping_add(self.read_bits_no_refill(n - 24))
        };
        self.refill_backward();
        rv
    }

    /// The part of a distance read that does not depend on the direction; `true` when the long form's low 12 bits
    /// still have to be read after a refill.
    fn read_distance_head(&mut self, v: u32) -> (u32, bool) {
        let long_form = v >= 0xF0;
        let n = if long_form { (v - 0xF0) as i32 + 4 } else { (v >> 4) as i32 + 4 };
        let w = (self.bits | 1).rotate_left(n as u32);
        self.bit_pos += n;
        let m = (2u32.wrapping_shl(n as u32)).wrapping_sub(1);
        self.bits = w & !m;
        if long_form {
            (8_322_816u32.wrapping_add((w & m) << 12), true)
        } else {
            (((w & m) << 4).wrapping_add(v & 0xF).wrapping_sub(248), false)
        }
    }

    fn read_distance_tail(&mut self, rv: u32) -> u32 {
        let rv = rv.wrapping_add(self.bits >> 20);
        self.bit_pos += 12;
        self.bits <<= 12;
        rv
    }

    fn read_distance(&mut self, v: u32) -> u32 {
        let (mut rv, long_form) = self.read_distance_head(v);
        if long_form {
            self.refill_forward();
            rv = self.read_distance_tail(rv);
        }
        self.refill_forward();
        rv
    }

    fn read_distance_backward(&mut self, v: u32) -> u32 {
        let (mut rv, long_form) = self.read_distance_head(v);
        if long_form {
            self.refill_backward();
            rv = self.read_distance_tail(rv);
        }
        self.refill_backward();
        rv
    }

    fn read_length(&mut self) -> Option<u32> {
        let mut n = 31 - most_significant_bit(self.bits);
        if n > 12 {
            return None;
        }
        self.bit_pos += n;
        self.bits = self.bits.wrapping_shl(n as u32);
        self.refill_forward();
        n += 7;
        self.bit_pos += n;
        let v = self.bits.wrapping_shr((32 - n) as u32).wrapping_sub(64);
        self.bits = self.bits.wrapping_shl(n as u32);
        self.refill_forward();
        Some(v)
    }

    fn read_length_backward(&mut self) -> Option<u32> {
        let mut n = 31 - most_significant_bit(self.bits);
        if n > 12 {
            return None;
        }
        self.bit_pos += n;
        self.bits = self.bits.wrapping_shl(n as u32);
        self.refill_backward();
        n += 7;
        self.bit_pos += n;
        let v = self.bits.wrapping_shr((32 - n) as u32).wrapping_sub(64);
        self.bits = self.bits.wrapping_shl(n as u32);
        self.refill_backward();
        Some(v)
    }
}

// =====================================================================================
//  Bit/byte helpers and static tables.
// =====================================================================================
fn most_significant_bit(x: u32) -> i32 {
    if x == 0 {
        0
    } else {
        31 - x.leading_zeros() as i32
    }
}

fn least_significant_bit(x: u32) -> i32 {
    if x == 0 {
        0
    } else {
        x.trailing_zeros() as i32
    }
}

fn count_leading_zeros(x: u32) -> i32 {
    if x == 0 {
        31
    } else {
        x.leading_zeros() as i32
    }
}

/// `At`: the byte, or 0 outside the array.
fn at_or_zero(data: &[u8], index: i32) -> u8 {
    usize::try_from(index).ok().and_then(|i| data.get(i)).copied().unwrap_or(0)
}

fn read_le32(data: &[u8], off: i32) -> u32 {
    let mut r = 0u32;
    for i in 0..4 {
        r |= u32::from(at_or_zero(data, off.wrapping_add(i))) << (8 * i);
    }
    r
}

fn read_le64(data: &[u8], off: i32) -> u64 {
    let mut r = 0u64;
    for i in 0..8 {
        r |= u64::from(at_or_zero(data, off.wrapping_add(i))) << (8 * i);
    }
    r
}

fn write_le32(data: &mut [u8], off: i32, v: u32) {
    for i in 0..4 {
        if let Some(slot) = usize::try_from(off.wrapping_add(i)).ok().and_then(|index| data.get_mut(index)) {
            *slot = (v >> (8 * i)) as u8;
        }
    }
}

fn write_le64(data: &mut [u8], off: i32, v: u64) {
    for i in 0..8 {
        if let Some(slot) = usize::try_from(off.wrapping_add(i)).ok().and_then(|index| data.get_mut(index)) {
            *slot = (v >> (8 * i)) as u8;
        }
    }
}

#[rustfmt::skip]
static RICE_VALUE: [u32; 256] = [
    0x80000000, 0x00000007, 0x10000006, 0x00000006, 0x20000005, 0x00000105, 0x10000005, 0x00000005,
    0x30000004, 0x00000204, 0x10000104, 0x00000104, 0x20000004, 0x00010004, 0x10000004, 0x00000004,
    0x40000003, 0x00000303, 0x10000203, 0x00000203, 0x20000103, 0x00010103, 0x10000103, 0x00000103,
    0x30000003, 0x00020003, 0x10010003, 0x00010003, 0x20000003, 0x01000003, 0x10000003, 0x00000003,
    0x50000002, 0x00000402, 0x10000302, 0x00000302, 0x20000202, 0x00010202, 0x10000202, 0x00000202,
    0x30000102, 0x00020102, 0x10010102, 0x00010102, 0x20000102, 0x01000102, 0x10000102, 0x00000102,
    0x40000002, 0x00030002, 0x10020002, 0x00020002, 0x20010002, 0x01010002, 0x10010002, 0x00010002,
    0x30000002, 0x02000002, 0x11000002, 0x01000002, 0x20000002, 0x00000012, 0x10000002, 0x00000002,
    0x60000001, 0x00000501, 0x10000401, 0x00000401, 0x20000301, 0x00010301, 0x10000301, 0x00000301,
    0x30000201, 0x00020201, 0x10010201, 0x00010201, 0x20000201, 0x01000201, 0x10000201, 0x00000201,
    0x40000101, 0x00030101, 0x10020101, 0x00020101, 0x20010101, 0x01010101, 0x10010101, 0x00010101,
    0x30000101, 0x02000101, 0x11000101, 0x01000101, 0x20000101, 0x00000111, 0x10000101, 0x00000101,
    0x50000001, 0x00040001, 0x10030001, 0x00030001, 0x20020001, 0x01020001, 0x10020001, 0x00020001,
    0x30010001, 0x02010001, 0x11010001, 0x01010001, 0x20010001, 0x00010011, 0x10010001, 0x00010001,
    0x40000001, 0x03000001, 0x12000001, 0x02000001, 0x21000001, 0x01000011, 0x11000001, 0x01000001,
    0x30000001, 0x00000021, 0x10000011, 0x00000011, 0x20000001, 0x00001001, 0x10000001, 0x00000001,
    0x70000000, 0x00000600, 0x10000500, 0x00000500, 0x20000400, 0x00010400, 0x10000400, 0x00000400,
    0x30000300, 0x00020300, 0x10010300, 0x00010300, 0x20000300, 0x01000300, 0x10000300, 0x00000300,
    0x40000200, 0x00030200, 0x10020200, 0x00020200, 0x20010200, 0x01010200, 0x10010200, 0x00010200,
    0x30000200, 0x02000200, 0x11000200, 0x01000200, 0x20000200, 0x00000210, 0x10000200, 0x00000200,
    0x50000100, 0x00040100, 0x10030100, 0x00030100, 0x20020100, 0x01020100, 0x10020100, 0x00020100,
    0x30010100, 0x02010100, 0x11010100, 0x01010100, 0x20010100, 0x00010110, 0x10010100, 0x00010100,
    0x40000100, 0x03000100, 0x12000100, 0x02000100, 0x21000100, 0x01000110, 0x11000100, 0x01000100,
    0x30000100, 0x00000120, 0x10000110, 0x00000110, 0x20000100, 0x00001100, 0x10000100, 0x00000100,
    0x60000000, 0x00050000, 0x10040000, 0x00040000, 0x20030000, 0x01030000, 0x10030000, 0x00030000,
    0x30020000, 0x02020000, 0x11020000, 0x01020000, 0x20020000, 0x00020010, 0x10020000, 0x00020000,
    0x40010000, 0x03010000, 0x12010000, 0x02010000, 0x21010000, 0x01010010, 0x11010000, 0x01010000,
    0x30010000, 0x00010020, 0x10010010, 0x00010010, 0x20010000, 0x00011000, 0x10010000, 0x00010000,
    0x50000000, 0x04000000, 0x13000000, 0x03000000, 0x22000000, 0x02000010, 0x12000000, 0x02000000,
    0x31000000, 0x01000020, 0x11000010, 0x01000010, 0x21000000, 0x01001000, 0x11000000, 0x01000000,
    0x40000000, 0x00000030, 0x10000020, 0x00000020, 0x20000010, 0x00001010, 0x10000010, 0x00000010,
    0x30000000, 0x00002000, 0x10001000, 0x00001000, 0x20000000, 0x00100000, 0x10000000, 0x00000000,
];

#[rustfmt::skip]
static RICE_LENGTH: [u8; 256] = [
    0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4, 1, 2, 2, 3, 2, 3, 3, 4, 2, 3, 3, 4, 3, 4, 4, 5,
    1, 2, 2, 3, 2, 3, 3, 4, 2, 3, 3, 4, 3, 4, 4, 5, 2, 3, 3, 4, 3, 4, 4, 5, 3, 4, 4, 5, 4, 5, 5, 6,
    1, 2, 2, 3, 2, 3, 3, 4, 2, 3, 3, 4, 3, 4, 4, 5, 2, 3, 3, 4, 3, 4, 4, 5, 3, 4, 4, 5, 4, 5, 5, 6,
    2, 3, 3, 4, 3, 4, 4, 5, 3, 4, 4, 5, 4, 5, 5, 6, 3, 4, 4, 5, 4, 5, 5, 6, 4, 5, 5, 6, 5, 6, 6, 7,
    1, 2, 2, 3, 2, 3, 3, 4, 2, 3, 3, 4, 3, 4, 4, 5, 2, 3, 3, 4, 3, 4, 4, 5, 3, 4, 4, 5, 4, 5, 5, 6,
    2, 3, 3, 4, 3, 4, 4, 5, 3, 4, 4, 5, 4, 5, 5, 6, 3, 4, 4, 5, 4, 5, 5, 6, 4, 5, 5, 6, 5, 6, 6, 7,
    2, 3, 3, 4, 3, 4, 4, 5, 3, 4, 4, 5, 4, 5, 5, 6, 3, 4, 4, 5, 4, 5, 5, 6, 4, 5, 5, 6, 5, 6, 6, 7,
    3, 4, 4, 5, 4, 5, 5, 6, 4, 5, 5, 6, 5, 6, 6, 7, 4, 5, 5, 6, 5, 6, 6, 7, 5, 6, 6, 7, 6, 7, 7, 8,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_destination_needs_an_empty_payload() {
        assert_eq!(decode_block(&[], 0, 0, &mut []), Ok(KrakenDecodeStatus::Success));
        assert_eq!(decode_block(&[1], 0, 0, &mut []), Ok(KrakenDecodeStatus::Malformed));
    }

    #[test]
    fn equal_sizes_are_a_verbatim_copy() {
        let payload = [1u8, 2, 3, 4, 5];
        let mut dst = [0u8; 5];
        assert_eq!(decode_block(&payload, 0x02, 0, &mut dst), Ok(KrakenDecodeStatus::Success));
        assert_eq!(dst, payload);
    }

    #[test]
    fn bare_entropy_raw_array_expands_to_its_bytes() {
        // Type 0 short form: 0x80 | size high nibble, size low byte, then the bytes. The block is one bare array.
        let mut payload = vec![0x80, 0x06];
        payload.extend_from_slice(b"kraken");
        let mut dst = [0u8; 6];
        assert_eq!(decode_block(&payload, 0, 0, &mut dst), Ok(KrakenDecodeStatus::Success));
        assert_eq!(&dst, b"kraken");
    }

    #[test]
    fn bare_entropy_must_consume_its_whole_source() {
        let mut payload = vec![0x80, 0x03];
        payload.extend_from_slice(b"abcd");
        let mut dst = [0u8; 4];
        assert_eq!(decode_block(&payload, 0, 0, &mut dst), Ok(KrakenDecodeStatus::Malformed));
    }

    #[test]
    fn unsupported_entropy_types_are_reported() {
        // Type 1 (TANS), short entropy header: srcSize 2, dstSize 2 + 0 + 1.
        let payload = [0x90, 0x00, 0x02, 0xAA, 0xBB];
        let mut dst = [0u8; 3];
        assert_eq!(decode_block(&payload, 0, 0, &mut dst), Ok(KrakenDecodeStatus::UnsupportedEntropy));
    }

    #[test]
    fn huffman_single_symbol_fills_the_output() {
        // Type 2, short entropy header (srcSize 3, dstSize 3 + 5 + 1 = 9); old code lengths, the "few symbols" form
        // with one symbol 'Z': bits 0 (old), 0 (explicit list), 00000001 (count), 01011010 ('Z').
        // 0 0 00000001 01011010 -> 00000000 01010110 10000000
        let payload = [0xA0, 0x14, 0x03, 0x00, 0x56, 0x80];
        let mut dst = [0u8; 9];
        assert_eq!(decode_block(&payload, 0, 0, &mut dst), Ok(KrakenDecodeStatus::Success));
        assert_eq!(&dst, b"ZZZZZZZZZ");
    }

    #[test]
    fn truncated_two_chunk_block_is_malformed() {
        let mut dst = vec![0u8; CHUNK_SIZE as usize + 16];
        assert_eq!(decode_block(&[1, 2, 3], 0x22, 0, &mut dst), Ok(KrakenDecodeStatus::Malformed));
        assert_eq!(decode_block(&[1, 2, 3], 0x22, 9, &mut dst), Ok(KrakenDecodeStatus::Malformed));
    }

    #[test]
    fn new_lz_chunk_too_short_for_its_seed_is_malformed() {
        let mut dst = [0u8; 64];
        assert_eq!(decode_block(&[1, 2, 3], 0x02, 0, &mut dst), Ok(KrakenDecodeStatus::Malformed));
    }

    #[test]
    fn damaged_streams_never_panic() {
        // A deterministic pseudo-random sweep: whatever the bytes, the decoder answers with a status or the
        // exception the C# decoder would have thrown.
        let mut state: u32 = 0x1234_5678;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        for round in 0..4000 {
            let len = (next() % 96) as usize + 1;
            let mut payload: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            // Steer most rounds into the entropy and LZ paths.
            if round % 2 == 0 {
                payload[0] = [0x20, 0x40, 0xA0, 0xC0][(next() % 4) as usize] | (payload[0] & 0x0F);
            }
            let mut dst = vec![0u8; (next() % 512) as usize + 1];
            let flags = [0x00, 0x01, 0x02, 0x03][(next() % 4) as usize];
            let _ = decode_block(&payload, flags, 0, &mut dst);
        }
    }
}
