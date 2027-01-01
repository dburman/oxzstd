//! The `fast` strategy (levels 1 and below): one hash table, one candidate per position.
//!
//! The scan looks at two neighbouring positions per step (`ip0`, `ip1`), and checks the last
//! offset at `ip2`, a step ahead, before the hash candidate at `ip0`: a repeat match costs
//! almost nothing, so it's worth preferring. Over data that doesn't match the step grows by
//! one every [`STEP_INCREASE`] bytes.

use std::ops::Range;

use super::matcher::{Bytes, MatchFinder, Memory, SmallCopy, count_short, emit, hash_word};
use super::params::{Params, Strategy};
use super::seq::{Reps, Seq, SeqStore};

/// Bytes scanned without a match before the step grows by one.
const STEP_INCREASE: usize = 128;

/// The finder for matches of at least `MLS` bytes (4 to 7).
pub(crate) struct Fast<const MLS: u32> {
    /// The newest position for each hash. Empty entries say 0, which is harmless: a
    /// candidate is only taken when its bytes match.
    table: Vec<u32>,
    hash_log: u32,
    step: usize,
    window: usize,
    /// For a small input: a copy the scan reads without bounds checks.
    small: SmallCopy,
}

/// The scan's state around a match.
struct Scan<'a, B> {
    /// The input up to the block's end.
    src: B,
    /// The finder's table: a power of two long, so masking an index keeps it in range
    /// without a check.
    table: &'a mut [u32],
    hash_log: u32,
    anchor: usize,
    /// The last position the scan reads 8 bytes at: the block's end less 8.
    limit: usize,
    window: usize,
}

impl<'a, B: Bytes<'a>> Scan<'_, B> {
    /// The table slot for the bytes `word` (read at some position).
    #[inline(always)]
    fn slot<const MLS: u32>(&self, word: u64) -> usize {
        hash_word(word, MLS, self.hash_log) & (self.table.len() - 1)
    }

    /// The table slot for the bytes at `pos`.
    #[inline(always)]
    fn slot_at<const MLS: u32>(&self, pos: usize) -> usize {
        self.slot::<MLS>(self.src.read64(pos))
    }
}

impl<const MLS: u32> Fast<MLS> {
    pub(crate) fn new(p: &Params, mut memory: Memory) -> Self {
        Self {
            table: memory.table(0, p.hash_log),
            hash_log: p.hash_log,
            // For the fast strategy the target length is the acceleration: 0 at levels 1
            // and 2 (a step of 2, so ip0 and ip1 cover every position), and more at the
            // negative levels. The other strategies' target lengths mean something else.
            step: if p.strategy == Strategy::Fast {
                (p.target_length as usize + 1).max(2)
            } else {
                2
            },
            window: 1 << p.window_log,
            small: memory.small(),
        }
    }
}

impl<const MLS: u32> MatchFinder for Fast<MLS> {
    fn reset(&mut self) {
        self.table.fill(0);
        self.small.reset();
    }

    fn take_memory(&mut self) -> Memory {
        Memory {
            tables: [std::mem::take(&mut self.table), Vec::new()],
            small: std::mem::take(&mut self.small),
        }
    }

    fn find(&mut self, src: &[u8], block: Range<usize>, reps: &mut Reps, store: &mut SeqStore) {
        let (table, hash_log, step, window) =
            (&mut self.table, self.hash_log, self.step, self.window);
        let src = &src[..block.end];
        if let Some(small) = self.small.view(src) {
            return scan::<MLS, _>(table, hash_log, step, window, small, block, reps, store);
        }
        scan::<MLS, _>(table, hash_log, step, window, src, block, reps, store);
    }
}

/// The scan of [`Fast::find`], over `src` up to the block's end.
#[allow(
    clippy::too_many_arguments,
    reason = "the finder's fields, split from the small buffer it borrows"
)]
#[inline(always)]
fn scan<'a, const MLS: u32, B: Bytes<'a>>(
    table: &mut [u32],
    hash_log: u32,
    step0: usize,
    window: usize,
    src: B,
    block: Range<usize>,
    reps: &mut Reps,
    store: &mut SeqStore,
) {
    let end = block.end;
    // Hashing reads 8 bytes, and a match needs 4 more bytes after it to be worth it.
    let Some(limit) = end.checked_sub(8) else {
        store.push_lits(src.all(), block.start, end);
        return;
    };
    // The lowest position a match may come from: one bound for the whole block, from its
    // end, as the reference does.
    let low = end.saturating_sub(window);
    let mut s = Scan {
        src,
        table,
        hash_log,
        anchor: block.start,
        limit,
        window,
    };
    // Never so (the table has 1 << hash_log entries), but said, so the masked indexes
    // need no check.
    if s.table.is_empty() {
        store.push_lits(src.all(), block.start, end);
        return;
    }
    let src = s.src;
    let mut ip0 = block.start.max(1);
    'scan: loop {
        // The last offset, checked once until the next match rather than at every
        // position: one in the block (or any offset found in it) stays usable.
        let rep = reps.0[0] as usize;
        let rep = if rep <= ip0 && rep <= window { rep } else { 0 };
        let mut step = step0;
        let mut next_step = ip0 + STEP_INCREASE;
        let mut ip1 = ip0 + 1;
        let mut ip2 = ip0 + step;
        let mut ip3 = ip2 + 1;
        if ip3 >= limit {
            break;
        }
        // The bytes at ip0 and ip1, read once: hashed, then compared with a candidate's.
        let mut word0 = src.read64(ip0);
        let mut word1 = src.read64(ip1);
        let mut hash0 = s.slot::<MLS>(word0);
        let mut hash1 = s.slot::<MLS>(word1);
        let mut entry = s.table[hash0];
        loop {
            // The last offset at ip2, then the candidate at ip0.
            s.table[hash0] = ip0 as u32;
            let word2 = src.read64(ip2);
            if rep > 0 && word2 as u32 == src.read32(ip2 - rep) {
                let mut start = ip2;
                let mut len = 4;
                if start > s.anchor && src.byte(start - 1) == src.byte(start - 1 - rep) {
                    start -= 1;
                    len += 1;
                }
                let len = len + count_short(src.all(), start + len, start + len - rep, end);
                emit(src.all(), s.anchor, start, rep, len, reps, store);
                ip0 = after_match::<MLS, _>(&mut s, ip0, (ip1, hash1), start + len, reps, store);
                continue 'scan;
            }
            let m = entry as usize;
            if m >= low && src.read32(m) == word0 as u32 {
                ip0 = take::<MLS, _>(&mut s, ip0, m, (ip1, hash1), reps, store);
                continue 'scan;
            }
            // Step to ip1.
            entry = s.table[hash1];
            hash0 = hash1;
            hash1 = s.slot::<MLS>(word2);
            word0 = word1;
            word1 = word2;
            ip0 = ip1;
            ip1 = ip2;
            ip2 = ip3;
            s.table[hash0] = ip0 as u32;
            let m = entry as usize;
            if m >= low && src.read32(m) == word0 as u32 {
                ip0 = take::<MLS, _>(&mut s, ip0, m, (ip1, hash1), reps, store);
                continue 'scan;
            }
            // And on by a whole step.
            let word2 = src.read64(ip2);
            entry = s.table[hash1];
            hash0 = hash1;
            hash1 = s.slot::<MLS>(word2);
            word0 = word1;
            word1 = word2;
            ip0 = ip1;
            ip1 = ip2;
            ip2 = ip0 + step;
            ip3 = ip2 + 1;
            if ip2 >= next_step {
                step += 1;
                next_step += STEP_INCREASE;
            }
            if ip3 >= limit {
                break 'scan;
            }
        }
    }
    store.push_lits(src.all(), s.anchor, end);
}

/// A hash match at `ip` with `m`: extend it backwards, record it, and go on after it.
#[inline(always)]
fn take<'a, const MLS: u32, B: Bytes<'a>>(
    s: &mut Scan<'_, B>,
    ip: usize,
    m: usize,
    next: (usize, usize),
    reps: &mut Reps,
    store: &mut SeqStore,
) -> usize {
    let src = s.src;
    // Forwards past the 4 bytes known to match, then backwards: apart, so the count needn't
    // wait on the bytes before.
    let (mut a, mut c) = (ip, m);
    let mut len = 4 + count_short(src.all(), ip + 4, m + 4, src.all().len());
    while a > s.anchor && c > 0 && src.byte(a - 1) == src.byte(c - 1) {
        a -= 1;
        c -= 1;
        len += 1;
    }
    // Coded as a new offset without looking at the repeat offsets, as the reference codes
    // them: a hash match is seldom at one, and the comparisons cost more than the rare repeat
    // code saves (the output comes out a little smaller, if anything).
    let lit_len = (a - s.anchor) as u32;
    store.push_lits(src.all(), s.anchor, a);
    let off_value = reps.new_offset((a - c) as u32);
    store.push_seq(Seq {
        lit_len,
        match_len: len as u32,
        off_value,
    });
    after_match::<MLS, _>(s, ip, next, a + len, reps, store)
}

/// After a match found while scanning from `scan`, ending at `ip`: fill the table a little,
/// then take repeats of the second offset straight away (no literals between). `next` is the
/// position the scan had hashed next, and its slot. Returns where the scan resumes.
#[inline(always)]
fn after_match<'a, const MLS: u32, B: Bytes<'a>>(
    s: &mut Scan<'_, B>,
    scan: usize,
    next: (usize, usize),
    mut ip: usize,
    reps: &mut Reps,
    store: &mut SeqStore,
) -> usize {
    let src = s.src;
    s.anchor = ip;
    // Only a position the match covers: one past it is still to be scanned, and would find
    // itself in the table.
    if next.0 < ip {
        s.table[next.1] = next.0 as u32;
    }
    if ip > s.limit {
        return ip;
    }
    if scan + 2 < ip {
        let h = s.slot_at::<MLS>(scan + 2);
        s.table[h] = scan as u32 + 2;
    }
    let h = s.slot_at::<MLS>(ip - 2);
    s.table[h] = ip as u32 - 2;
    while ip <= s.limit {
        let rep2 = reps.0[1] as usize;
        if rep2 == 0 || rep2 > ip || rep2 > s.window {
            break;
        }
        if src.read32(ip) != src.read32(ip - rep2) {
            break;
        }
        let len = 4 + count_short(src.all(), ip + 4, ip + 4 - rep2, src.all().len());
        let h = s.slot_at::<MLS>(ip);
        s.table[h] = ip as u32;
        emit(src.all(), s.anchor, ip, rep2, len, reps, store);
        ip += len;
        s.anchor = ip;
    }
    ip
}
