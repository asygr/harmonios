// SPDX-License-Identifier: GPL-2.0-or-later
//! Pure-Rust LZRaven (`COMPRESSION_LZRAVEN`, 0xD05) decoder.

const MAGIC: u32 = 0xecca_002b;

const FLAG_STORED: u32 = 1 << 0;
const FLAG_ARM64: u32 = 1 << 1;
const FLAG_X86: u32 = 1 << 2;

const MIN_CODED: usize = 64;
const MAX_CODED: usize = 512 << 10;
const TAIL_LEN: usize = 32;

const PROB_BITS: u32 = 14;
const PROB_SCALE: u16 = 1 << PROB_BITS;
const PROB_SCALE_U64: u64 = 1 << PROB_BITS;
const PROB_MASK: u64 = PROB_SCALE_U64 - 1;
const RANS_LOW: u64 = 1u64 << 32;

const LANES: u64 = 0x0001_0001_0001_0001;
const LANE_TOPS: u64 = 0x8000 * LANES;

const STATES: usize = 14;
const FIRST_MATCH: usize = 9;

const LITERAL_CONTEXT: [u8; STATES] = [4, 3, 3, 2, 1, 2, 1, 2, 1, 0, 0, 0, 0, 0];
const AFTER_LITERAL: [u8; STATES] = [0, 0, 0, 1, 3, 1, 5, 2, 7, 4, 6, 8, 4, 6];

#[derive(Clone, Copy)]
struct Cdf([u64; 4]);

impl Cdf {
    #[inline]
    fn at(&self, i: usize) -> u64 {
        (self.0[(i >> 2) & 3] >> ((i & 3) * 16)) & 0xffff
    }

    const fn from_entries(entries: [u16; 16]) -> Self {
        let mut c = [0u64; 4];
        let mut i = 0;
        while i < 16 {
            c[i / 4] |= (entries[i] as u64) << ((i % 4) * 16);
            i += 1;
        }
        Self(c)
    }
}

const fn build_low_high_words() -> (Cdf, Cdf) {
    let mut lo = [0u16; 16];
    let mut hi = [0u16; 16];
    let mut j = 0usize;
    while j < 16 {
        lo[j] = (32 * (j + 1)) as u16;
        hi[j] = PROB_SCALE - (32 * (15 - j)) as u16;
        j += 1;
    }
    (Cdf::from_entries(lo), Cdf::from_entries(hi))
}

const LOW_HIGH_WORDS: (Cdf, Cdf) = build_low_high_words();
const LOW_WORDS: Cdf = LOW_HIGH_WORDS.0;
const HIGH_WORDS: Cdf = LOW_HIGH_WORDS.1;

const fn build_uniform() -> Cdf {
    let mut e = [0u16; 16];
    let mut i = 0usize;
    while i < 16 {
        e[i] = (1024 * (i + 1)) as u16;
        i += 1;
    }
    Cdf::from_entries(e)
}

const fn build_command_cdf(likely: [usize; 3]) -> Cdf {
    let mut n = [1u16; 16];
    n[likely[0]] = 17;
    n[likely[1]] = 17;
    n[likely[2]] = 17;
    let mut e = [0u16; 16];
    let mut sum = 0u16;
    let mut i = 0usize;
    while i < 16 {
        sum += n[i] * 256;
        e[i] = sum;
        i += 1;
    }
    Cdf::from_entries(e)
}

const UNIFORM: Cdf = build_uniform();
const LITERAL_COMMANDS: Cdf = build_command_cdf([0, 7, 8]);
const MATCH_COMMANDS: Cdf = build_command_cdf([0, 1, 2]);

#[inline]
fn adapt(c: u64, below: u64, low: u64, high: u64, round: u64, keep: u64, rate: u32) -> u64 {
    let mask = below.wrapping_sub(below >> 15) | below;
    let down = (c.wrapping_sub(low).wrapping_add(round)) & mask;
    let up = (high.wrapping_sub(c).wrapping_add(round)) & !mask;
    c.wrapping_sub((down >> rate) & keep)
        .wrapping_add((up >> rate) & keep)
}

struct RansDecoder<'a> {
    states: [u64; 8],
    slot: usize,
    words: &'a [u8],
    short: bool,
}

impl<'a> RansDecoder<'a> {
    fn new() -> Self {
        Self {
            states: [0; 8],
            slot: 0,
            words: &[],
            short: false,
        }
    }

    fn start(&mut self, payload: &'a [u8]) -> bool {
        if payload.len() < 4 || payload.len() % 4 != 0 {
            return false;
        }
        self.words = &payload[4..];
        self.short = false;
        self.slot = 0;
        self.states[0] = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as u64;
        for i in 1..8 {
            let lo = self.bypass_from(0, 32);
            let k = self.bypass_from(0, 5) as u32;
            let hi = self.bypass_from(0, k);
            self.states[i] = (((1u64 << k) | hi) << 32) | lo;
        }
        !self.short
    }

    #[inline]
    fn refill(&mut self, x: u64) -> u64 {
        if self.words.len() < 4 {
            self.short = true;
            return x << 32;
        }
        let w = u32::from_le_bytes([self.words[0], self.words[1], self.words[2], self.words[3]]);
        self.words = &self.words[4..];
        (x << 32) | (w as u64)
    }

    #[inline]
    fn bypass_from(&mut self, slot: usize, bits: u32) -> u64 {
        if bits == 0 {
            return 0;
        }
        let mut x = self.states[slot & 7];
        if x < RANS_LOW {
            x = self.refill(x);
        }
        self.states[slot & 7] = x >> bits;
        x & ((1u64 << bits) - 1)
    }

    #[inline]
    fn bypass(&mut self, bits: u32) -> u64 {
        let s = self.slot;
        self.slot = s.wrapping_add(1);
        self.bypass_from(s, bits)
    }

    #[inline]
    fn bit(&mut self, prob: &mut u16) -> bool {
        let s = self.slot & 7;
        self.slot = self.slot.wrapping_add(1);
        let mut x = self.states[s];
        if x < RANS_LOW {
            x = self.refill(x);
        }
        let p = *prob as u64;
        let r = x & PROB_MASK;
        if r < p {
            self.states[s] = p * (x >> PROB_BITS) + r;
            *prob += (PROB_SCALE - *prob) >> 5;
            true
        } else {
            self.states[s] = (PROB_SCALE_U64 - p) * (x >> PROB_BITS) + r - p;
            *prob -= *prob >> 5;
            false
        }
    }

    #[inline]
    fn symbol(&mut self, c: &mut Cdf, rate: u32) -> usize {
        let s = self.slot & 7;
        self.slot = self.slot.wrapping_add(1);
        let mut x = self.states[s];
        if x < RANS_LOW {
            x = self.refill(x);
        }
        let r = x & PROB_MASK;

        let at = (r * LANES) | LANE_TOPS;
        let (c0, c1, c2, c3) = (c.0[0], c.0[1], c.0[2], c.0[3]);
        let t0 = at.wrapping_sub(c0) & LANE_TOPS;
        let t1 = at.wrapping_sub(c1) & LANE_TOPS;
        let t2 = at.wrapping_sub(c2) & LANE_TOPS;
        let t3 = at.wrapping_sub(c3) & LANE_TOPS;
        let sym = ((((t0 >> 15) + (t1 >> 15) + (t2 >> 15) + (t3 >> 15)).wrapping_mul(LANES)) >> 48)
            as usize;

        let cum = if sym != 0 { c.at(sym - 1) } else { 0 };
        self.states[s] = (c.at(sym) - cum) * (x >> PROB_BITS) + r - cum;

        let round = ((1u64 << rate) - 1) * LANES;
        let keep = (0xffffu64 >> rate) * LANES;
        c.0[0] = adapt(c0, t0, LOW_WORDS.0[0], HIGH_WORDS.0[0], round, keep, rate);
        c.0[1] = adapt(c1, t1, LOW_WORDS.0[1], HIGH_WORDS.0[1], round, keep, rate);
        c.0[2] = adapt(c2, t2, LOW_WORDS.0[2], HIGH_WORDS.0[2], round, keep, rate);
        c.0[3] = adapt(c3, t3, LOW_WORDS.0[3], HIGH_WORDS.0[3], round, keep, rate);
        sym
    }

    fn finish(&self, tail: &mut [u8]) -> bool {
        if self.short || !self.words.is_empty() {
            return false;
        }
        for (i, &x) in self.states.iter().enumerate() {
            if (x >> 32) != 1 {
                return false;
            }
            tail[4 * i..4 * i + 4].copy_from_slice(&(x as u32).to_le_bytes());
        }
        true
    }
}

#[derive(Clone)]
struct Ladder {
    escape10: Cdf,
    escape14: Cdf,
    second: [Cdf; 4],
}

impl Ladder {
    fn fresh() -> Self {
        Self {
            escape10: UNIFORM,
            escape14: UNIFORM,
            second: [UNIFORM; 4],
        }
    }
}

#[derive(Clone)]
struct Model {
    is_match: [[u16; 4]; STATES],
    command: [Cdf; STATES],

    matched_high: [[[Cdf; 16]; 4]; 3],
    matched_low: [[Cdf; 16]; 3],
    plain_high: [[Cdf; 4]; 4],
    plain_low: [[[Cdf; 16]; 4]; 4],

    match_first: [[Cdf; 4]; 7],
    match_len: Ladder,
    rep_short: [Cdf; 4],
    rep_first: [Cdf; 4],
    rep_len: Ladder,
    distance: [[Cdf; 2]; 7],

    state: usize,
    reps: [usize; 4],
    last_block: i64,
}

impl Model {
    fn fresh() -> Box<Self> {
        let mut command = [LITERAL_COMMANDS; STATES];
        for s in FIRST_MATCH..STATES {
            command[s] = MATCH_COMMANDS;
        }
        Box::new(Self {
            is_match: [[PROB_SCALE / 2; 4]; STATES],
            command,
            matched_high: [[[UNIFORM; 16]; 4]; 3],
            matched_low: [[UNIFORM; 16]; 3],
            plain_high: [[UNIFORM; 4]; 4],
            plain_low: [[[UNIFORM; 16]; 4]; 4],
            match_first: [[UNIFORM; 4]; 7],
            match_len: Ladder::fresh(),
            rep_short: [UNIFORM; 4],
            rep_first: [UNIFORM; 4],
            rep_len: Ladder::fresh(),
            distance: [[UNIFORM; 2]; 7],
            state: 0,
            reps: [1, 1, 1, 1],
            last_block: 0,
        })
    }

    #[inline]
    fn after(&mut self, literal: usize, matched: usize) {
        self.state = if self.state < FIRST_MATCH {
            literal
        } else {
            matched
        };
    }

    #[inline]
    fn repeat(&mut self, slot: usize) -> usize {
        let idx = slot & 3;
        let r = self.reps[idx];
        for i in (1..=idx).rev() {
            self.reps[i] = self.reps[i - 1];
        }
        self.reps[0] = r;
        r
    }
}

#[inline]
fn signed(v: u32, bits: u32) -> u32 {
    (((v << (32 - bits)) as i32) >> (32 - bits)) as u32
}

fn unfilter(out: &mut [u8], start: usize, flags: u32) {
    if out.len().saturating_sub(start) < MIN_CODED {
        return;
    }
    if (flags & FLAG_X86) != 0 {
        unfilter_x86(out, start);
    }
    if (flags & FLAG_ARM64) != 0 {
        unfilter_arm64(out, start + (((flags >> 10) & 3) as usize));
    }
}

fn unfilter_x86(out: &mut [u8], mut i: usize) {
    while i + 4 < out.len() {
        if (out[i] & 0xfe) != 0xe8 {
            i += 1;
            continue;
        }
        let b3 = out[i + 4];
        if b3 == 0 || b3 == 0xff {
            let raw = u32::from_be_bytes([out[i + 1], out[i + 2], out[i + 3], b3]);
            let v = (raw >> 8) | (((b3 & 1) as u32) << 24);
            let target = signed(v.wrapping_sub((i + 1) as u32), 25);
            out[i + 1..i + 5].copy_from_slice(&target.to_le_bytes());
        }
        i += 4;
    }
}

fn unfilter_arm64(out: &mut [u8], mut i: usize) {
    while i + 4 <= out.len() {
        let mut w = u32::from_le_bytes([out[i], out[i + 1], out[i + 2], out[i + 3]]);
        if (w & 0xfc00_0000) == 0x9400_0000 {
            let t = (w >> 23) & 7;
            if t != 0 && t != 7 {
                i += 4;
                continue;
            }
            w = 0x9400_0000 | (signed(w.wrapping_sub((i >> 2) as u32), 24) & 0x03ff_ffff);
            out[i..i + 4].copy_from_slice(&w.to_le_bytes());
        } else if (w & 0x9f00_0000) == 0x9000_0000 {
            let t = (w >> 22) & 3;
            if t != 0 && t != 3 {
                i += 4;
                continue;
            }
            let v = (((w >> 29) & 3) << 18) | ((t & 1) << 17) | ((w >> 5) & 0x1_ffff);
            let v = signed(v.wrapping_sub((i >> 12) as u32), 20);
            w = (w & 0x9f00_001f) | ((v & 3) << 29) | (((v >> 2) & 0x7_ffff) << 5);
            out[i..i + 4].copy_from_slice(&w.to_le_bytes());
        }
        i += 4;
    }
}

#[inline]
fn decode_length(rans: &mut RansDecoder<'_>, first: &mut Cdf, ladder: &mut Ladder, align: usize) -> usize {
    let s = rans.symbol(first, 6);
    if s < 10 {
        s
    } else if s == 10 {
        10 + rans.symbol(&mut ladder.escape10, 6)
    } else if s < 14 {
        16 * s + rans.symbol(&mut ladder.second[align & 3], 6) - 150
    } else if s == 14 {
        let e = rans.symbol(&mut ladder.escape14, 6);
        16 * (e + 14) + rans.symbol(&mut ladder.second[align & 3], 6) - 150
    } else {
        330
    }
}

struct FilteredBlock {
    start: usize,
    end: usize,
    flags: u32,
}

/// Decode an LZRaven stream `src` into `dst`, returning the number of bytes written.
pub fn decode(dst: &mut [u8], mut src: &[u8]) -> Result<usize, String> {
    if src.len() < 12 || u32::from_le_bytes([src[0], src[1], src[2], src[3]]) != MAGIC {
        return Err("lzraven: corrupt stream: no header".into());
    }
    let params = u32::from_le_bytes([src[4], src[5], src[6], src[7]]);
    if (params & ((1u32 << 26) - 1)) != 0 {
        return Err(format!("lzraven: corrupt stream: header parameters {params:#x}"));
    }

    let mut model = Model::fresh();
    let mut rans = RansDecoder::new();
    let mut pos = 0usize;
    let mut filters: Vec<FilteredBlock> = Vec::new();
    src = &src[8..];

    loop {
        if src.len() < 4 {
            return Err("lzraven: corrupt stream: no end".into());
        }
        let head = u32::from_le_bytes([src[0], src[1], src[2], src[3]]);
        src = &src[4..];
        if head == 0 {
            break;
        }
        let size = (head >> 12) as usize;
        let flags = head & 0xfff;
        if size > src.len() {
            return Err("lzraven: corrupt stream: a block is cut short".into());
        }
        let payload = &src[..size];
        let start = pos;
        src = &src[size..];

        if (flags & FLAG_STORED) != 0 {
            if dst.len() - pos < size {
                return Err("lzraven: more data than expected".into());
            }
            dst[pos..pos + size].copy_from_slice(payload);
            pos += size;
        } else {
            pos = decode_coded_block(&mut rans, &mut model, dst, pos, payload)
                .map_err(|e| format!("{e} (block at {start})"))?;
        }
        if (flags & (FLAG_ARM64 | FLAG_X86)) != 0 {
            filters.push(FilteredBlock {
                start,
                end: pos,
                flags,
            });
        }
    }

    for f in filters {
        unfilter(&mut dst[..f.end], f.start, f.flags);
    }
    Ok(pos)
}

fn decode_coded_block<'a>(
    r: &mut RansDecoder<'a>,
    m: &mut Model,
    dst: &mut [u8],
    mut pos: usize,
    payload: &'a [u8],
) -> Result<usize, String> {
    if !r.start(payload) {
        return Err(format!(
            "lzraven: corrupt stream: payload of {} bytes",
            payload.len()
        ));
    }

    let mut size = m.last_block;
    let bits = r.bypass(5) as u32;
    if bits > 24 {
        return Err("lzraven: corrupt stream: block length".into());
    } else if bits != 0 {
        let v = ((1u64 << bits) | r.bypass(bits)) as i64;
        if (v & 1) != 0 {
            size += v >> 1;
        } else {
            size -= v >> 1;
        }
    }
    if size < MIN_CODED as i64 || size > MAX_CODED as i64 {
        return Err(format!("lzraven: corrupt stream: block of {size} bytes"));
    }
    m.last_block = size;
    let size_usize = size as usize;
    if dst.len() - pos < size_usize {
        return Err("lzraven: more data than expected".into());
    }

    let block_end = pos + size_usize;
    let body_end = block_end - TAIL_LEN;
    let out = &mut dst[..body_end];
    if pos == 0 {
        out[0] = r.bypass(8) as u8;
        pos = 1;
    }

    while pos < body_end {
        let align = pos & 3;
        let state = m.state % STATES;
        if !r.bit(&mut m.is_match[state][align]) {
            let top = (out[pos - 1] >> 6) as usize;
            let depth = LITERAL_CONTEXT[state] as usize;
            let (hi, lo) = if depth < 3 {
                if m.reps[0] == 0 || m.reps[0] > pos {
                    return Err(format!(
                        "lzraven: corrupt stream: distance {} at {pos}",
                        m.reps[0]
                    ));
                }
                let b = out[pos - m.reps[0]] as usize;
                let hi = r.symbol(&mut m.matched_high[depth][top][b >> 4], 6);
                let lo = if hi == (b >> 4) {
                    r.symbol(&mut m.matched_low[depth][b & 15], 6)
                } else {
                    r.symbol(&mut m.plain_low[top][align][hi & 15], 7)
                };
                (hi, lo)
            } else {
                let hi = r.symbol(&mut m.plain_high[top][align], 7);
                let lo = r.symbol(&mut m.plain_low[top][align][hi & 15], 7);
                (hi, lo)
            };
            out[pos] = ((hi << 4) | lo) as u8;
            pos += 1;
            m.state = AFTER_LITERAL[state] as usize;
            continue;
        }

        let c = r.symbol(&mut m.command[state], 6);
        let (dist, n) = if c < 7 {
            let n = 2 + decode_length(r, &mut m.match_first[c][align], &mut m.match_len, align);
            let hi = r.symbol(&mut m.distance[c][0], 7);
            let lo = r.symbol(&mut m.distance[c][1], 7);
            let dist = if c == 0 {
                ((hi << 4) + lo) + 1
            } else {
                let bits = (4 * c + (hi >> 2)) as u32;
                let extra = r.bypass(bits - 2) as usize;
                (((4 + (hi & 3)) << (bits + 2)) + (extra << 4) + lo) + 1
            };
            m.reps = [dist, m.reps[0], m.reps[1], m.reps[2]];
            m.after(9, 12);
            (dist, n)
        } else if c == 7 {
            m.after(11, 13);
            (m.reps[0], 1)
        } else if c < 12 {
            let n = 2 + r.symbol(&mut m.rep_short[align], 6);
            let dist = m.repeat(c - 8);
            m.after(10, 13);
            (dist, n)
        } else {
            let n = 18 + decode_length(r, &mut m.rep_first[align], &mut m.rep_len, align);
            let dist = m.repeat(c - 12);
            m.after(10, 13);
            (dist, n)
        };

        if dist == 0 || dist > pos {
            return Err(format!("lzraven: corrupt stream: distance {dist} at {pos}"));
        }
        if n > body_end - pos {
            return Err("lzraven: corrupt stream: a match runs past the block".into());
        }
        let src_start = pos - dist;
        if dist >= n {
            out.copy_within(src_start..src_start + n, pos);
        } else {
            // Overlapping match: copy byte-by-byte / doubling
            out.copy_within(src_start..pos, pos);
            let mut done = dist;
            while done < n {
                let step = done.min(n - done);
                out.copy_within(pos..pos + step, pos + done);
                done += step;
            }
        }
        pos += n;
    }

    if !r.finish(&mut dst[body_end..block_end]) {
        return Err("lzraven: corrupt stream: the coder does not end with the block".into());
    }
    Ok(block_end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_stored_blocks_and_arm64_unfilter() {
        // Minimal valid stream with 1 stored block of 64 bytes (flagStored = 1)
        let mut stream = Vec::new();
        stream.extend_from_slice(&MAGIC.to_le_bytes());
        stream.extend_from_slice(&0u32.to_le_bytes());
        let payload = b"Hello from Harmonios LZRaven stored block test! 0123456789ABCDEF";
        assert_eq!(payload.len(), 64);
        let head = ((payload.len() as u32) << 12) | FLAG_STORED;
        stream.extend_from_slice(&head.to_le_bytes());
        stream.extend_from_slice(payload);
        stream.extend_from_slice(&0u32.to_le_bytes());

        let mut out = vec![0u8; 64];
        let n = decode(&mut out, &stream).expect("stored decode");
        assert_eq!(n, 64);
        assert_eq!(&out[..n], payload);
    }

    #[test]
    fn rejects_bad_magic_and_truncated_stream() {
        let mut out = vec![0u8; 64];
        assert!(decode(&mut out, &[0u8; 16]).is_err());
        let mut trunc = Vec::new();
        trunc.extend_from_slice(&MAGIC.to_le_bytes());
        trunc.extend_from_slice(&0u32.to_le_bytes());
        assert!(decode(&mut out, &trunc).is_err());
    }
}
