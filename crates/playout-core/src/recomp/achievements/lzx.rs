//! An LZX decoder (the LZ77 + Huffman format of Microsoft's CAB files and the Xbox 360's XMemCompress), written for
//! PlayOut from the format's public description: enough to unpack the "normal" (LZX) compressed image of an Xbox 360
//! executable (xex.rs). One continuous stream, no reset interval, 32 KB output frames, the bit stream re-aligned to 16
//! bits after each frame, as CAB decoders do.
//!
//! PORT-NOTE: the TypeScript wrote the work as generators (`function*`, one `yield` per step). Rust has no stable
//! generators, so a step sequence is an `async` block that awaits [`step`] where the TypeScript yielded: [`Steps`]
//! wraps it, [`Steps::next`] is the generator's `next()`, and `yield*` is a plain `.await` on the inner steps.

use std::future::Future;
use std::pin::Pin;
use std::sync::LazyLock;
use std::task::{Context, Poll};

/// Output is produced in frames of this many bytes; the bit stream is re-aligned to 16 bits after each one.
const FRAME: usize = 32768;
const NUM_CHARS: usize = 256;
const PRETREE_SYMS: usize = 20;
const LENGTH_SYMS: usize = 249;
const ALIGNED_SYMS: usize = 8;
const MIN_MATCH: i64 = 2;
const BLOCK_VERBATIM: u32 = 1;
const BLOCK_ALIGNED: u32 = 2;
const BLOCK_UNCOMPRESSED: u32 = 3;

/// Extra offset bits and base offset of each position slot.
static SLOTS: LazyLock<([u32; 52], [i64; 52])> = LazyLock::new(|| {
    let mut extra_bits = [0u32; 52];
    let mut position_base = [0i64; 52];
    let mut j = 0u32;
    let mut i = 0;
    while i < 52 {
        extra_bits[i] = j;
        extra_bits[i + 1] = j;
        if i != 0 && j < 17 {
            j += 1;
        }
        i += 2;
    }
    let mut base = 0i64;
    for i in 0..52 {
        position_base[i] = base;
        base += 1i64 << extra_bits[i];
    }
    (extra_bits, position_base)
});

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LzxError(pub String);

fn err(message: impl Into<String>) -> LzxError {
    LzxError(message.into())
}

/// Position slots for a window of 2^bits bytes (15..21).
pub fn position_slots(window_bits: u32) -> usize {
    match window_bits {
        21 => 50,
        20 => 42,
        bits => bits as usize * 2,
    }
}

/// A canonical Huffman decoding table indexed by the next `bits` bits of the stream.
struct Table {
    bits: u32,
    sym: Vec<u16>,
    len: Vec<u8>,
}

/// The table for code lengths `lens` (0 = unused), or `None` when no symbol is used. Over-full codes are refused.
fn build_table(lens: &[u8], count: usize) -> Result<Option<Table>, LzxError> {
    let max = lens[..count].iter().copied().max().unwrap_or(0) as u32;
    if max == 0 {
        return Ok(None);
    }
    if max > 16 {
        return Err(err("code too long"));
    }
    let size = 1usize << max;
    let mut sym = vec![0u16; size];
    let mut len = vec![0u8; size];
    let mut code: usize = 0;
    for bits in 1..=max {
        for (s, &l) in lens[..count].iter().enumerate() {
            if l as u32 != bits {
                continue;
            }
            if code >= 1usize << bits {
                return Err(err("over-subscribed code"));
            }
            let shift = max - bits;
            let start = code << shift;
            let end = start + (1usize << shift);
            for k in start..end {
                sym[k] = s as u16;
                len[k] = bits as u8;
            }
            code += 1;
        }
        code <<= 1;
    }
    Ok(Some(Table {
        bits: max,
        sym,
        len,
    }))
}

/// Bits past the end of the input the decoder may peek at (a Huffman lookup reads ahead): two 16-bit words.
const TAIL_WORDS: usize = 2;

/// Decompress `input` (one LZX stream) into exactly `out_length` bytes. `window_bits` is log2 of the window size
/// (15..21). Fails with [`LzxError`] on a corrupt or truncated stream. Runs to the end at once;
/// [`lzx_decompress_async`] gives the executor a turn every few frames.
pub fn lzx_decompress(
    input: &[u8],
    out_length: usize,
    window_bits: u32,
) -> Result<Vec<u8>, LzxError> {
    run_sync(lzx_steps(input, out_length, window_bits))
}

/// [`lzx_decompress`], giving the executor a turn every few frames (a big image does not hold up the main process).
pub async fn lzx_decompress_async(
    input: &[u8],
    out_length: usize,
    window_bits: u32,
) -> Result<Vec<u8>, LzxError> {
    run_async(lzx_steps(input, out_length, window_bits), None).await
}

/// Work done in steps: each awaited [`step`] inside is a point where the caller may give the executor a turn.
pub struct Steps<'a, T>(Pin<Box<dyn Future<Output = T> + Send + 'a>>);

impl<'a, T> Steps<'a, T> {
    /// The steps of `work`, which awaits [`step`] wherever it can be paused.
    pub fn new(work: impl Future<Output = T> + Send + 'a) -> Self {
        Steps(Box::pin(work))
    }

    /// Run up to the next step (the generator's `next()`): `None` at a step, `Some(value)` when the work is done.
    /// Not to be called again after it gave the value.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<T> {
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        match self.0.as_mut().poll(&mut cx) {
            Poll::Ready(value) => Some(value),
            Poll::Pending => None,
        }
    }
}

/// `yield*`: steps awaited inside other steps pause the outer ones at each of their own steps.
impl<T> Future for Steps<'_, T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        self.0.as_mut().poll(cx)
    }
}

/// One step (the generator's `yield`): pending once, then done.
pub struct Step(bool);

impl Future for Step {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            // Under a real executor (steps awaited directly) the work goes on at its next turn.
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// A point where work done in [`Steps`] may be paused.
pub fn step() -> Step {
    Step(false)
}

/// Run `steps` to the end at once.
pub fn run_sync<T>(mut steps: Steps<'_, T>) -> T {
    loop {
        if let Some(value) = steps.next() {
            return value;
        }
    }
}

/// Run `steps` to the end, giving the executor a turn every `every` steps (default 8).
pub async fn run_async<T>(mut steps: Steps<'_, T>, every: Option<usize>) -> T {
    let every = every.unwrap_or(8).max(1);
    let mut n: usize = 1;
    loop {
        if let Some(value) = steps.next() {
            return value;
        }
        if n % every == 0 {
            tokio::task::yield_now().await;
        }
        n += 1;
    }
}

/// The bit stream: 16-bit little-endian words read most significant bit first, kept left-aligned in a 32-bit buffer.
/// Past the input's end only TAIL_WORDS zero words are given (a look-ahead): a stream that needs more is truncated,
/// so made-up bits never produce output.
struct Bits<'a> {
    input: &'a [u8],
    p: usize,
    bit_buf: u32,
    bits_left: u32,
}

/// A code length is kept in a byte, as in the TypeScript's Uint8Array: a negative one wraps (and is then refused as
/// a code too long). Lengths past the table's end are dropped.
fn set_len(lens: &mut [u8], x: usize, v: i32) {
    if x < lens.len() {
        lens[x] = v as u8;
    }
}

fn len_at(lens: &[u8], x: usize) -> i32 {
    lens.get(x).copied().unwrap_or(0) as i32
}

impl Bits<'_> {
    fn ensure(&mut self, n: u32) -> Result<(), LzxError> {
        while self.bits_left < n {
            let len = self.input.len();
            if self.p >= len + TAIL_WORDS * 2 {
                return Err(err("truncated stream"));
            }
            let word: u32 = if self.p + 1 < len {
                self.input[self.p] as u32 | ((self.input[self.p + 1] as u32) << 8)
            } else if self.p < len {
                self.input[self.p] as u32
            } else {
                0
            };
            self.p += 2;
            // bits_left < n <= 17 here, so the shift is 0..=16.
            self.bit_buf |= word << (16 - self.bits_left);
            self.bits_left += 16;
        }
        Ok(())
    }

    fn remove(&mut self, n: u32) {
        self.bit_buf = if n >= 32 { 0 } else { self.bit_buf << n };
        self.bits_left -= n;
    }

    fn read(&mut self, n: u32) -> Result<u32, LzxError> {
        if n == 0 {
            return Ok(0);
        }
        self.ensure(n)?;
        let v = self.bit_buf >> (32 - n);
        self.remove(n);
        Ok(v)
    }

    fn decode(&mut self, table: Option<&Table>) -> Result<u32, LzxError> {
        let Some(t) = table else {
            return Err(err("empty code used"));
        };
        self.ensure(16)?;
        let idx = (self.bit_buf >> (32 - t.bits)) as usize;
        let l = t.len[idx] as u32;
        if l == 0 {
            return Err(err("invalid code"));
        }
        self.remove(l);
        Ok(t.sym[idx] as u32)
    }

    fn read_lens(&mut self, lens: &mut [u8], first: usize, last: usize) -> Result<(), LzxError> {
        let mut pre = [0u8; PRETREE_SYMS];
        for slot in pre.iter_mut() {
            *slot = self.read(4)? as u8;
        }
        let table = build_table(&pre, PRETREE_SYMS)?;
        let table = table.as_ref();
        let mut x = first;
        while x < last {
            let z = self.decode(table)?;
            if z == 17 {
                let y = self.read(4)? + 4;
                for _ in 0..y {
                    set_len(lens, x, 0);
                    x += 1;
                }
            } else if z == 18 {
                let y = self.read(5)? + 20;
                for _ in 0..y {
                    set_len(lens, x, 0);
                    x += 1;
                }
            } else if z == 19 {
                let y = self.read(1)? + 4;
                let z = self.decode(table)?;
                let mut v = len_at(lens, x) - z as i32;
                if v < 0 {
                    v += 17;
                }
                for _ in 0..y {
                    set_len(lens, x, v);
                    x += 1;
                }
            } else {
                let mut v = len_at(lens, x) - z as i32;
                if v < 0 {
                    v += 17;
                }
                set_len(lens, x, v);
                x += 1;
            }
        }
        Ok(())
    }
}

/// The decoder, one 32 KB output frame per step.
pub fn lzx_steps(
    input: &[u8],
    out_length: usize,
    window_bits: u32,
) -> Steps<'_, Result<Vec<u8>, LzxError>> {
    Steps::new(lzx_work(input, out_length, window_bits))
}

async fn lzx_work(input: &[u8], out_length: usize, window_bits: u32) -> Result<Vec<u8>, LzxError> {
    if !(15..=21).contains(&window_bits) {
        return Err(err(format!("bad window size 2^{window_bits}")));
    }
    let (extra_bits, position_base) = &*SLOTS;
    let mut out = vec![0u8; out_length];
    let main_count = NUM_CHARS + position_slots(window_bits) * 8;
    let mut main_lens = vec![0u8; main_count];
    let mut length_lens = vec![0u8; LENGTH_SYMS];
    let mut aligned_lens = [0u8; ALIGNED_SYMS];
    let mut main_table: Option<Table> = None;
    let mut length_table: Option<Table> = None;
    let mut aligned_table: Option<Table> = None;

    let mut bits = Bits {
        input,
        p: 0,
        bit_buf: 0,
        bits_left: 0,
    };

    let mut r0: i64 = 1;
    let mut r1: i64 = 1;
    let mut r2: i64 = 1;
    let mut block_type: u32 = 0;
    let mut block_length: i64 = 0;
    let mut block_remaining: i64 = 0;
    let mut intel_started = false;
    let mut intel_file_size: i64 = 0;
    {
        let flag = bits.read(1)?;
        if flag != 0 {
            let hi = bits.read(16)? as i64;
            let lo = bits.read(16)? as i64;
            intel_file_size = hi * 65536 + lo;
        }
    }

    let mut pos: usize = 0;
    let mut frame: usize = 0;
    while frame * FRAME < out_length {
        let frame_start = frame * FRAME;
        let frame_end = (frame_start + FRAME).min(out_length);
        let mut todo = frame_end as i64 - pos as i64;
        while todo > 0 {
            if block_remaining == 0 {
                // An odd-sized uncompressed block is followed by a padding byte.
                if block_type == BLOCK_UNCOMPRESSED && block_length & 1 != 0 {
                    bits.p += 1;
                }
                block_type = bits.read(3)?;
                let hi = bits.read(16)? as i64;
                let lo = bits.read(8)? as i64;
                block_length = hi * 256 + lo;
                block_remaining = block_length;
                if block_type == BLOCK_ALIGNED || block_type == BLOCK_VERBATIM {
                    if block_type == BLOCK_ALIGNED {
                        for slot in aligned_lens.iter_mut() {
                            *slot = bits.read(3)? as u8;
                        }
                        aligned_table = build_table(&aligned_lens, ALIGNED_SYMS)?;
                    }
                    bits.read_lens(&mut main_lens, 0, NUM_CHARS)?;
                    bits.read_lens(&mut main_lens, NUM_CHARS, main_count)?;
                    main_table = build_table(&main_lens, main_count)?;
                    if main_lens[0xe8] != 0 {
                        intel_started = true;
                    }
                    bits.read_lens(&mut length_lens, 0, LENGTH_SYMS)?;
                    length_table = build_table(&length_lens, LENGTH_SYMS)?;
                } else if block_type == BLOCK_UNCOMPRESSED {
                    intel_started = true;
                    // Align to the next 16-bit word (a whole word when already aligned), then the three repeated
                    // offsets.
                    if bits.bits_left == 0 {
                        bits.ensure(16)?;
                    }
                    bits.bits_left = 0;
                    bits.bit_buf = 0;
                    if bits.p + 12 > input.len() {
                        return Err(err("truncated block"));
                    }
                    r0 = u32le(input, bits.p) as i64;
                    r1 = u32le(input, bits.p + 4) as i64;
                    r2 = u32le(input, bits.p + 8) as i64;
                    bits.p += 12;
                } else {
                    return Err(err(format!("bad block type {block_type}")));
                }
            }
            let mut run = block_remaining.min(todo);
            block_remaining -= run;
            if block_type == BLOCK_UNCOMPRESSED {
                let count = run as usize;
                if bits.p + count > input.len() {
                    return Err(err("truncated block"));
                }
                out[pos..pos + count].copy_from_slice(&input[bits.p..bits.p + count]);
                bits.p += count;
                pos += count;
            } else {
                let aligned = block_type == BLOCK_ALIGNED;
                while run > 0 {
                    let mut sym = bits.decode(main_table.as_ref())? as usize;
                    if sym < NUM_CHARS {
                        out[pos] = sym as u8;
                        pos += 1;
                        run -= 1;
                        continue;
                    }
                    sym -= NUM_CHARS;
                    let mut length = (sym & 7) as i64;
                    if length == 7 {
                        length += bits.decode(length_table.as_ref())? as i64;
                    }
                    length += MIN_MATCH;
                    let slot = sym >> 3;
                    let offset: i64;
                    if slot > 2 {
                        let extra = extra_bits[slot];
                        if !aligned {
                            offset = if slot == 3 {
                                1
                            } else {
                                position_base[slot] - 2 + bits.read(extra)? as i64
                            };
                        } else {
                            let mut o = position_base[slot] - 2;
                            if extra > 3 {
                                o += bits.read(extra - 3)? as i64 * 8;
                                o += bits.decode(aligned_table.as_ref())? as i64;
                            } else if extra == 3 {
                                o += bits.decode(aligned_table.as_ref())? as i64;
                            } else if extra > 0 {
                                o += bits.read(extra)? as i64;
                            } else {
                                o = 1;
                            }
                            offset = o;
                        }
                        r2 = r1;
                        r1 = r0;
                        r0 = offset;
                    } else if slot == 0 {
                        offset = r0;
                    } else if slot == 1 {
                        offset = r1;
                        r1 = r0;
                        r0 = offset;
                    } else {
                        offset = r2;
                        r2 = r0;
                        r0 = offset;
                    }
                    if offset > pos as i64 || offset <= 0 {
                        return Err(err("match before the start"));
                    }
                    if pos as i64 + length > out_length as i64 {
                        return Err(err("match past the end"));
                    }
                    let offset = offset as usize;
                    for _ in 0..length {
                        out[pos] = out[pos - offset];
                        pos += 1;
                    }
                    run -= length;
                }
                // A match that ran past the block's end takes its bytes from the next block's count.
                if run < 0 {
                    if -run > block_remaining {
                        return Err(err("match past the block"));
                    }
                    block_remaining += run;
                }
            }
            todo = frame_end as i64 - pos as i64;
        }
        if pos != frame_end {
            return Err(err("frame overrun"));
        }
        // Re-align the bit stream to 16 bits.
        if bits.bits_left > 0 {
            bits.ensure(16)?;
        }
        if bits.bits_left & 15 != 0 {
            bits.remove(bits.bits_left & 15);
        }
        step().await;
        frame += 1;
    }
    // The x86 CALL translation is undone on a copy: later matches refer to the bytes as they were decoded.
    if !intel_started || intel_file_size == 0 {
        return Ok(out);
    }
    let mut result = out;
    let mut start = 0usize;
    let mut frame = 0usize;
    while start < out_length && frame < 32768 {
        let end = (start + FRAME).min(out_length);
        if end - start > 10 {
            undo_e8(&mut result, start, end, intel_file_size);
        }
        if frame % 32 == 31 {
            step().await;
        }
        start += FRAME;
        frame += 1;
    }
    Ok(result)
}

/// A little-endian 32-bit unsigned value.
fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Undo the x86 CALL (0xE8) translation in one frame.
fn undo_e8(out: &mut [u8], start: usize, end: usize, file_size: i64) {
    let last = end - 10;
    let mut i = start;
    while i < last {
        if out[i] != 0xe8 {
            i += 1;
            continue;
        }
        let cur = i as i64;
        i += 1;
        let abs = i32::from_le_bytes([out[i], out[i + 1], out[i + 2], out[i + 3]]) as i64;
        if abs >= -cur && abs < file_size {
            let rel = if abs >= 0 { abs - cur } else { abs + file_size };
            out[i..i + 4].copy_from_slice(&(rel as i32).to_le_bytes());
        }
        i += 4;
    }
}
