//! The `greedy`, `lazy` and `lazy2` strategies: the longest match at each position, and (for
//! lazy and lazy2) a look one or two positions on for a better one.
//!
//! Two searches find the matches: a hash chain ([`HashChain`]), and rows of recent positions
//! with a tag byte each ([`Row`]), which the reference uses once the window is over 16 KiB.
//! Positions are entered into the tables lazily, just before a search needs them; over long
//! stretches with no match only some are, as in the reference.

use std::ops::Range;

use super::matcher::{MatchFinder, count, count_medium, emit, hash, hash_word, read32, read64};
use super::params::{Params, Strategy};
#[cfg(feature = "prefetch")]
use super::prefetch::prefetch;
use super::seq::{Reps, SeqStore};

/// Bytes scanned without a match before the scan starts skipping (the step grows by one every
/// this many bytes).
const SEARCH_STRENGTH: u32 = 8;
/// A step above this stops entering every skipped position into the tables.
const SKIPPING_STEP: usize = 8;

/// What the longest match at a position has to beat to be used.
#[derive(Clone, Copy)]
pub(crate) enum Beat {
    /// This length.
    Len(usize),
    /// This score, as [`gain`] gives it at a weight of 4 and no bonus.
    Score(i64),
}

impl Beat {
    /// A length that isn't enough at `offset` or any farther.
    #[inline(always)]
    fn len_at(self, offset: usize) -> usize {
        match self {
            Self::Len(len) => len,
            Self::Score(score) => {
                ((score + i64::from((offset as u32 + 3).ilog2())).max(0) / 4) as usize
            }
        }
    }
}

/// How the parser finds the longest match at a position.
pub(crate) trait Search: Send + Sync {
    /// The longest match at `ip` of at least 4 bytes, not reading at or past `end`: its
    /// length and offset. Enters the positions before `ip` into the tables first, only some
    /// of them when `skipping`. `next` says the next search is likely to be at `ip + 1`.
    /// Only a match that could win against `beat` is of use, so others needn't be found.
    fn longest(
        &mut self,
        src: &[u8],
        ip: usize,
        end: usize,
        skipping: bool,
        next: bool,
        beat: Beat,
    ) -> Option<(usize, usize)>;

    /// A new block starts at `start`.
    fn begin_block(&mut self, start: usize);

    /// Forgets everything, as if new, keeping the tables' memory.
    fn reset(&mut self);
}

/// The greedy, lazy and lazy2 parsers, over a [`Search`].
pub(crate) struct Lazy<S> {
    search: S,
    window: usize,
    /// 0 for greedy, 1 for lazy, 2 for lazy2.
    depth: u8,
    skipping: bool,
}

impl<S: Search> Lazy<S> {
    pub(crate) fn new(p: &Params, search: S) -> Self {
        Self {
            search,
            window: 1 << p.window_log,
            depth: match p.strategy {
                Strategy::Greedy => 0,
                Strategy::Lazy => 1,
                _ => 2,
            },
            skipping: false,
        }
    }

    /// Whether `offset` can be used at `pos`.
    #[inline]
    fn usable(&self, offset: usize, pos: usize) -> bool {
        offset > 0 && offset <= pos && offset <= self.window
    }

    /// The length of a match with the last offset at `pos`, if it's at least 4.
    #[inline]
    fn repeat_at(&self, src: &[u8], pos: usize, end: usize, rep: usize) -> Option<usize> {
        (self.usable(rep, pos) && read32(src, pos) == read32(src, pos - rep))
            .then(|| 4 + count(src, pos + 4, pos + 4 - rep, end))
    }
}

/// A candidate: where it starts, how long it is, and its offset (0 for the last offset).
#[derive(Clone, Copy)]
struct Candidate {
    start: usize,
    len: usize,
    offset: usize,
}

impl Candidate {
    /// The offset as the format codes it, for weighing what it costs: repeats are cheap.
    fn off_base(self) -> u32 {
        if self.offset == 0 {
            1
        } else {
            self.offset as u32 + 3
        }
    }
}

/// How the reference weighs a match: its length against its offset's cost in bits.
fn gain(len: usize, off_base: u32, weight: i64, bonus: i64) -> i64 {
    len as i64 * weight - i64::from(off_base.ilog2()) + bonus
}

/// A hash chain: the hash table holds the newest position for each hash and the chain table
/// links each position to the previous one with the same hash. A search follows the chain
/// for up to `1 << search_log` candidates, for matches of at least `MLS` bytes (4 to 6).
pub(crate) struct HashChain<const MLS: u32> {
    /// Newest position + 1 for each hash; 0 is empty.
    hash: Vec<u32>,
    hash_log: u32,
    /// Previous position + 1 with the same hash, indexed by position + 1 under the mask.
    /// Both tables are a power of two long, so masking an index keeps it in range without a
    /// check.
    chain: Vec<u32>,
    attempts: u32,
    window: usize,
    /// The first position not yet entered into the tables.
    next_to_update: usize,
}

impl<const MLS: u32> HashChain<MLS> {
    pub(crate) fn new(p: &Params) -> Self {
        Self {
            hash: vec![0; 1 << p.hash_log],
            hash_log: p.hash_log,
            chain: vec![0; 1 << p.chain_log],
            attempts: 1 << p.search_log,
            window: 1 << p.window_log,
            next_to_update: 0,
        }
    }

    /// Enters the positions up to `ip` into the tables; returns the newest earlier position
    /// with `ip`'s hash, + 1 (0 for none).
    #[inline]
    fn insert_and_find(&mut self, src: &[u8], ip: usize, skipping: bool) -> u32 {
        let (hash, chain) = (&mut self.hash[..], &mut self.chain[..]);
        // Never so, but said, so the masked indexes need no check.
        if hash.is_empty() || chain.is_empty() {
            return 0;
        }
        let (hash_mask, chain_mask) = (hash.len() - 1, chain.len() - 1);
        let hash_log = self.hash_log;
        let slot = |pos: usize| hash_word(read64(src, pos), MLS, hash_log) & hash_mask;
        let mut pos = self.next_to_update;
        while pos < ip {
            let h = slot(pos);
            chain[(pos + 1) & chain_mask] = hash[h];
            hash[h] = pos as u32 + 1;
            pos += 1;
            if skipping {
                break;
            }
        }
        self.next_to_update = pos.max(ip);
        hash[slot(ip)]
    }
}

impl<const MLS: u32> Search for HashChain<MLS> {
    fn reset(&mut self) {
        self.hash.fill(0);
        self.chain.fill(0);
        self.next_to_update = 0;
    }

    fn longest(
        &mut self,
        src: &[u8],
        ip: usize,
        end: usize,
        skipping: bool,
        _next: bool,
        beat: Beat,
    ) -> Option<(usize, usize)> {
        let cur = ip + 1;
        let low = cur.saturating_sub(self.window).max(1);
        let mut index = self.insert_and_find(src, ip, skipping) as usize;
        let chain = &self.chain[..];
        if chain.is_empty() {
            return None;
        }
        let min_chain = cur.saturating_sub(chain.len());
        if index < low {
            return None;
        }
        // The chain goes from the nearest candidate to the farthest.
        let mut best = Best::new(src, ip, end, beat.len_at(cur - index))?;
        for _ in 0..self.attempts {
            if index < low {
                break;
            }
            if best.try_candidate(src, ip, index - 1, end) {
                break;
            }
            if index <= min_chain {
                break;
            }
            index = chain[index & (chain.len() - 1)] as usize;
        }
        best.found
    }

    fn begin_block(&mut self, start: usize) {
        self.next_to_update = self.next_to_update.max(start.saturating_sub(self.window));
    }
}

/// The longest match found so far at a position.
struct Best<'a> {
    /// One less than the shortest match worth having next.
    ml: usize,
    found: Option<(usize, usize)>,
    /// The 4 bytes such a match has to end with: those at `ip + ml - 3`, read once for all
    /// the candidates rather than for each.
    tail: u32,
    /// The input from `ml - 3` on, where a candidate's 4 bytes to compare with `tail` start
    /// at its own position. (Read at `m + ml - 3` in the whole input, the sum needs checking
    /// for wrapping round; here, at a position from the tables, it can't.)
    shifted: &'a [u8],
}

impl<'a> Best<'a> {
    /// For matches longer than `beat` (and of at least 4 bytes) at `ip`; `None` if one can't
    /// fit before `end`.
    #[inline(always)]
    fn new(src: &'a [u8], ip: usize, end: usize, beat: usize) -> Option<Self> {
        let ml = beat.max(3);
        (ip + ml < end).then(|| Self {
            ml,
            found: None,
            tail: read32(src, ip + ml - 3),
            shifted: &src[ml - 3..],
        })
    }

    /// Measures the candidate `m` for `ip`; returns whether the match reaches `end`, so no
    /// longer one is possible.
    #[inline(always)]
    fn try_candidate(&mut self, src: &'a [u8], ip: usize, m: usize, end: usize) -> bool {
        // Only a match longer than the best so far is worth counting: check the 4 bytes that
        // end where it would have to reach.
        if read32(self.shifted, m) == self.tail {
            let len = count_medium(src, ip, m, end);
            if len > self.ml {
                self.ml = len;
                self.found = Some((len, ip - m));
                if ip + len == end {
                    return true;
                }
                self.tail = read32(src, ip + len - 3);
                self.shifted = &src[len - 3..];
            }
        }
        false
    }
}

/// Rows of recent positions, as the reference's row-based finder keeps them. A hash picks a
/// row of 16, 32 or 64 entries and a tag byte; each entry holds a position and its tag, and
/// the row's first tag byte says where the newest entry is. A search compares the tag with
/// the whole row at once and looks only at the entries that match, newest first, for
/// matches of at least `MLS` bytes (4 to 6), with rows of `1 << ROW_LOG` entries (4 to 6).
pub(crate) struct Row<const MLS: u32, const ROW_LOG: u32> {
    /// Position + 1 per entry; 0 is empty.
    table: Vec<u32>,
    tags: Vec<u8>,
    /// Bits of the hash that pick the row; 8 more make the tag.
    hash_bits: u32,
    window: usize,
    /// The first position not yet entered into the rows.
    next_to_update: usize,
    ahead: Ahead,
}

/// The position after the last one searched, with its row and tag, worked out early: see
/// `locate_searched`.
#[cfg(not(feature = "prefetch"))]
struct Ahead(usize, usize, u8);

/// The hashes of the next positions, whose rows are being fetched: see `locate_next`.
#[cfg(feature = "prefetch")]
struct Ahead {
    /// The position that the hashes start at.
    pos: usize,
    /// Each at its position modulo the length.
    hashes: [u32; FETCH_AHEAD],
}

/// How many positions ahead rows are fetched, as in the reference.
#[cfg(feature = "prefetch")]
const FETCH_AHEAD: usize = 8;

impl Ahead {
    /// Nothing worked out.
    #[cfg(not(feature = "prefetch"))]
    const NONE: Self = Self(usize::MAX, 0, 0);
    #[cfg(feature = "prefetch")]
    const NONE: Self = Self {
        pos: usize::MAX,
        hashes: [0; FETCH_AHEAD],
    };
}

/// After a match longer than this, only the positions at its start and end go into the rows.
const ROW_SKIP: usize = 384;
const ROW_SKIP_START: usize = 96;
const ROW_SKIP_END: usize = 32;

impl<const MLS: u32, const ROW_LOG: u32> Row<MLS, ROW_LOG> {
    const ENTRIES: usize = 1 << ROW_LOG;
    const MASK: usize = Self::ENTRIES - 1;

    /// The row size the reference uses for `p`, as a log.
    pub(crate) fn log_for(p: &Params) -> u32 {
        p.search_log.clamp(4, 6)
    }

    pub(crate) fn new(p: &Params) -> Self {
        // The reference tries `1 << min(searchLog, rowLog)` candidates; rows are used from
        // searchLog 4 (as many as the smallest row), so that's always the whole row, and a
        // search needs no count of its own.
        debug_assert!(p.search_log >= ROW_LOG);
        Self {
            table: vec![0; 1 << p.hash_log],
            tags: vec![0; 1 << p.hash_log],
            hash_bits: p.hash_log - ROW_LOG,
            window: 1 << p.window_log,
            next_to_update: 0,
            ahead: Ahead::NONE,
        }
    }

    /// The row (where its entries start) and tag for the position `pos`.
    #[inline]
    fn locate(&self, src: &[u8], pos: usize) -> (usize, u8) {
        let h = hash::<MLS>(src, pos, self.hash_bits + 8);
        ((h >> 8) << ROW_LOG, h as u8)
    }

    /// The entry the next position in `row` goes in: the one before the newest, going round
    /// and skipping the first (which holds the head).
    #[inline]
    fn next_slot(&mut self, row: usize) -> usize {
        let mut next = usize::from(self.tags[row]).wrapping_sub(1) & Self::MASK;
        if next == 0 {
            next = Self::MASK;
        }
        self.tags[row] = next as u8;
        next
    }

    /// Enters `pos` into its row, with its tag.
    #[inline(always)]
    fn insert(&mut self, pos: usize, (row, tag): (usize, u8)) {
        let slot = self.next_slot(row);
        self.tags[row + slot] = tag;
        self.table[row + slot] = pos as u32 + 1;
    }

    /// Enters the positions up to `target`; after a long match, only those at each end.
    fn update(&mut self, src: &[u8], target: usize) {
        let mut pos = self.next_to_update;
        if target - pos > ROW_SKIP {
            self.insert_all(src, pos..pos + ROW_SKIP_START);
            pos = target - ROW_SKIP_END;
        }
        self.insert_all(src, pos..target);
        self.next_to_update = target;
    }
}

#[cfg(not(feature = "prefetch"))]
impl<const MLS: u32, const ROW_LOG: u32> Row<MLS, ROW_LOG> {
    /// Enters every position in `range`.
    #[inline(always)]
    fn insert_all(&mut self, src: &[u8], range: Range<usize>) {
        for pos in range {
            self.insert(pos, self.locate(src, pos));
        }
    }

    /// The row and tag of `ip`, which is being searched; `next` says `ip + 1` is likely to be
    /// next.
    #[inline(always)]
    fn locate_searched(
        &mut self,
        src: &[u8],
        ip: usize,
        _skipping: bool,
        next: bool,
    ) -> (usize, u8) {
        let found = if self.ahead.0 == ip {
            (self.ahead.1, self.ahead.2)
        } else {
            self.locate(src, ip)
        };
        // If the next position is searched next, read its row now, so that its loads from
        // memory overlap this search. (A real prefetch needs unsafe code: the `prefetch`
        // feature.)
        if next && ip + 9 <= src.len() {
            let (next, next_tag) = self.locate(src, ip + 1);
            std::hint::black_box(u32::from(self.tags[next]) ^ self.table[next]);
            self.ahead = Ahead(ip + 1, next, next_tag);
        }
        found
    }
}

/// With rows fetched from memory [`FETCH_AHEAD`] positions before they are used, as the
/// reference does. The tables of the higher levels are larger than the cache, or than one
/// thread's part of it, and waiting for each row in turn takes up to half of the time.
#[cfg(feature = "prefetch")]
impl<const MLS: u32, const ROW_LOG: u32> Row<MLS, ROW_LOG> {
    /// The hash of `pos`, whose row is now being fetched.
    #[inline(always)]
    fn fetch(&self, src: &[u8], pos: usize) -> u32 {
        let h = hash::<MLS>(src, pos, self.hash_bits + 8);
        let row = (h >> 8) << ROW_LOG;
        prefetch(&self.tags, row);
        prefetch(&self.table, row);
        if ROW_LOG > 4 {
            prefetch(&self.table, row + 16);
        }
        h as u32
    }

    /// Makes `ahead` start at `pos`.
    #[cold]
    #[inline(never)]
    fn fetch_from(&mut self, src: &[u8], pos: usize) {
        for p in pos..pos + FETCH_AHEAD {
            self.ahead.hashes[p % FETCH_AHEAD] = self.fetch(src, p);
        }
        self.ahead.pos = pos;
    }

    /// [`Row::locate`] for positions one after another: fetches the row of the one
    /// [`FETCH_AHEAD`] on, and has the hash of this one from when that was done for it.
    #[inline(always)]
    fn locate_next(&mut self, src: &[u8], pos: usize) -> (usize, u8) {
        // Hashing reads 8 bytes.
        if pos + FETCH_AHEAD + 8 > src.len() {
            return self.locate(src, pos);
        }
        if self.ahead.pos != pos {
            self.fetch_from(src, pos);
        }
        let new = self.fetch(src, pos + FETCH_AHEAD);
        let h = std::mem::replace(&mut self.ahead.hashes[pos % FETCH_AHEAD], new) as usize;
        self.ahead.pos = pos + 1;
        ((h >> 8) << ROW_LOG, h as u8)
    }

    /// Enters every position in `range`.
    #[inline(always)]
    fn insert_all(&mut self, src: &[u8], range: Range<usize>) {
        for pos in range {
            let found = self.locate_next(src, pos);
            self.insert(pos, found);
        }
    }

    /// The row and tag of `ip`, which is being searched. When `skipping`, the positions after
    /// it aren't likely to be used.
    #[inline(always)]
    fn locate_searched(
        &mut self,
        src: &[u8],
        ip: usize,
        skipping: bool,
        _next: bool,
    ) -> (usize, u8) {
        if skipping {
            self.locate(src, ip)
        } else {
            self.locate_next(src, ip)
        }
    }
}

/// Which of the `tags` (16, 32 or 64) equal `tag`, as a bit per tag (the low bit for the
/// first).
#[inline(always)]
fn match_mask(tags: &[u8], tag: u8) -> u64 {
    if tags.len() > 16 {
        match_mask_wide(tags, tag)
    } else {
        match_mask_narrow(tags, tag)
    }
}

/// [`match_mask`] in general registers, 8 tags at a time: for 16 tags, faster than the vector
/// compare, whose result takes a while to reach a general register on aarch64.
#[inline(always)]
fn match_mask_narrow(tags: &[u8], tag: u8) -> u64 {
    const LOW7: u64 = 0x7F7F_7F7F_7F7F_7F7F;
    let splat = u64::from(tag) * 0x0101_0101_0101_0101;
    let mut mask = 0;
    for (i, chunk) in tags.as_chunks::<8>().0.iter().enumerate() {
        let x = u64::from_le_bytes(*chunk) ^ splat;
        // The high bit of each byte that is zero, exactly (no borrows between bytes).
        let zero = !(((x & LOW7) + LOW7) | x | LOW7);
        // Gather those 8 bits into one byte.
        let bits = ((zero >> 7).wrapping_mul(0x0102_0408_1020_4080)) >> 56;
        mask |= bits << (8 * i);
    }
    mask
}

/// [`match_mask`] 16 tags at a time, as a plain loop that the compiler makes into a vector
/// compare and a gather of its results (`pcmpeqb` and `pmovmskb` on x86-64, `cmeq` and
/// `addp` on aarch64). Out of line: inlined, the compiler widens it into something far
/// longer.
#[inline(never)]
fn match_mask_wide(tags: &[u8], tag: u8) -> u64 {
    let mut mask = 0;
    for (i, chunk) in tags.as_chunks::<16>().0.iter().enumerate() {
        let mut bits = 0u16;
        for (j, &t) in chunk.iter().enumerate() {
            bits |= u16::from(t == tag) << j;
        }
        mask |= u64::from(bits) << (16 * i);
    }
    mask
}

impl<const MLS: u32, const ROW_LOG: u32> Search for Row<MLS, ROW_LOG> {
    fn reset(&mut self) {
        self.table.fill(0);
        self.tags.fill(0);
        self.next_to_update = 0;
        self.ahead = Ahead::NONE;
    }

    fn longest(
        &mut self,
        src: &[u8],
        ip: usize,
        end: usize,
        skipping: bool,
        next: bool,
        beat: Beat,
    ) -> Option<(usize, usize)> {
        if skipping {
            self.next_to_update = ip;
        } else {
            self.update(src, ip);
        }
        let low = (ip + 1).saturating_sub(self.window).max(1);
        let (row, tag) = self.locate_searched(src, ip, skipping, next);
        let (entries, mask) = (Self::ENTRIES, Self::MASK);
        // Sliced once, so an entry picked by a masked slot needs no check.
        let (tags, positions) = (
            &self.tags[row..row + entries],
            &self.table[row..row + entries],
        );
        let head = usize::from(tags[0]) & mask;
        // The first tag byte is the head, not a tag.
        let matches = match_mask(tags, tag) & !1;
        // Newest first: the head's entry, then the ones written before it.
        let full = if entries == 64 {
            u64::MAX
        } else {
            (1 << entries) - 1
        };
        let mut matches = if head == 0 {
            matches
        } else {
            ((matches >> head) | (matches << (entries - head))) & full
        };
        // Each candidate measured as it's found (nothing here writes the row). A row holds
        // fewer than a search may try, so only the row bounds the search: see `new`.
        let mut found = None;
        // The nearest candidate; the others' offsets are longer.
        let newest = positions[(head + matches.trailing_zeros() as usize) & mask] as usize;
        if matches != 0
            && newest >= low
            && let Some(mut best) = Best::new(src, ip, end, beat.len_at(ip + 1 - newest))
        {
            while matches != 0 {
                let slot = (head + matches.trailing_zeros() as usize) & mask;
                matches &= matches - 1;
                let index = positions[slot] as usize;
                if index < low {
                    break;
                }
                if best.try_candidate(src, ip, index - 1, end) {
                    break;
                }
            }
            found = best.found;
        }
        // The current position goes in now, saving the next update a step.
        self.insert(ip, (row, tag));
        self.next_to_update = ip + 1;
        found
    }

    fn begin_block(&mut self, start: usize) {
        self.next_to_update = self.next_to_update.max(start.saturating_sub(self.window));
        // The input may have moved since the last block.
        self.ahead = Ahead::NONE;
    }
}

impl<S: Search> MatchFinder for Lazy<S> {
    fn reset(&mut self) {
        self.search.reset();
        self.skipping = false;
    }

    fn find(&mut self, src: &[u8], block: Range<usize>, reps: &mut Reps, store: &mut SeqStore) {
        let end = block.end;
        // Hashing reads 8 bytes.
        let limit = end.saturating_sub(8);
        let mut anchor = block.start;
        let mut ip = block.start.max(1);
        self.search.begin_block(block.start);
        while ip < limit {
            let rep = reps.0[0] as usize;
            let mut best = Candidate {
                start: ip + 1,
                len: 0,
                offset: 0,
            };
            if let Some(len) = self.repeat_at(src, ip + 1, end, rep) {
                best.len = len;
            }
            if self.depth > 0 || best.len == 0 {
                // Without a match, the next search is at `ip + 1` while the step is 1; with
                // one, it is for the lazy parsers.
                let near = (ip - anchor) >> SEARCH_STRENGTH == 0;
                if let Some((len, offset)) =
                    self.search
                        .longest(src, ip, end, self.skipping, near, Beat::Len(best.len))
                    && len > best.len
                {
                    best = Candidate {
                        start: ip,
                        len,
                        offset,
                    };
                }
                if best.len < 4 {
                    let step = ((ip - anchor) >> SEARCH_STRENGTH) + 1;
                    ip += step;
                    self.skipping = step > SKIPPING_STEP;
                    continue;
                }
                // A better match one or two positions on?
                let mut look = 0;
                while look < self.depth && ip < limit {
                    ip += 1;
                    look += 1;
                    let (rep_weight, rep_bonus, bonus) =
                        if look == 1 { (3, 1, 4) } else { (4, 1, 7) };
                    if let Some(len) = self.repeat_at(src, ip, end, rep)
                        && gain(len, 1, rep_weight, 0)
                            > gain(best.len, best.off_base(), rep_weight, rep_bonus)
                    {
                        best = Candidate {
                            start: ip,
                            len,
                            offset: 0,
                        };
                    }
                    let score = gain(best.len, best.off_base(), 4, bonus);
                    let beat = Beat::Score(score);
                    if let Some((len, offset)) =
                        self.search
                            .longest(src, ip, end, self.skipping, look < self.depth, beat)
                        && gain(len, offset as u32 + 3, 4, 0) > score
                    {
                        best = Candidate {
                            start: ip,
                            len,
                            offset,
                        };
                        // Found a better one: look on from here.
                        look = 0;
                    }
                }
            }
            let Candidate {
                mut start,
                mut len,
                offset,
            } = best;
            let offset = if offset == 0 {
                rep
            } else {
                // Extend backwards over bytes that match too.
                while start > anchor && start > offset && src[start - 1] == src[start - 1 - offset]
                {
                    start -= 1;
                    len += 1;
                }
                offset
            };
            emit(src, anchor, start, offset, len, reps, store);
            ip = start + len;
            anchor = ip;
            self.skipping = false;
            // Repeats of the second offset straight away, with no literals between.
            while ip <= limit {
                let rep2 = reps.0[1] as usize;
                let Some(len) = self.repeat_at(src, ip, end, rep2) else {
                    break;
                };
                emit(src, anchor, ip, rep2, len, reps, store);
                ip += len;
                anchor = ip;
            }
        }
        store.push_lits(src, anchor, end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_match_too_short_to_try_could_have_won() {
        for best_len in 4..40 {
            for best_off_base in [1, 4, 5, 100, 70_000, 1 << 22, (1 << 27) + 3] {
                for bonus in [4, 7] {
                    let score = gain(best_len, best_off_base, 4, bonus);
                    for nearest in [1usize, 2, 12, 13, 60, 5000, 1 << 20, 1 << 27] {
                        let len = Beat::Score(score).len_at(nearest);
                        for offset in [nearest, nearest + 1, nearest * 2, nearest * 9] {
                            // What decides in the parser.
                            assert!(gain(len, offset as u32 + 3, 4, 0) <= score || len == 0);
                        }
                        // And no stricter than that: one longer wins at the nearest.
                        assert!(gain(len + 1, nearest as u32 + 3, 4, 0) > score);
                    }
                }
            }
        }
        assert_eq!(Beat::Len(9).len_at(1 << 20), 9);
    }

    #[test]
    fn every_position_gets_into_its_own_row() {
        let params = Params {
            hash_log: 12,
            ..Params::for_level(9, None)
        };
        let text = |seed: u32| -> Vec<u8> {
            (0..30_000u32)
                .map(|i| ((i * i / 7 + seed) % 61) as u8)
                .collect()
        };
        let (mut rows, mut plain) = (Row::<5, 4>::new(&params), Row::<5, 4>::new(&params));
        let mut enter = |src: &[u8], range: Range<usize>| {
            for pos in range {
                plain.insert(pos, plain.locate(src, pos));
            }
        };
        let steps = [1, 1, 1, 2, 3, 1, 7, 8, 9, 40, 1, 384, 385, 1, 386, 700, 5];
        let (mut entered, mut ip) = (0, 1);
        // The second time with other data from there on, as when the input has moved.
        for (src, until) in [(text(0), 15_000), (text(5), 30_000 - 8)] {
            rows.begin_block(ip);
            for step in steps.iter().cycle() {
                if ip >= until {
                    break;
                }
                let _ = rows.longest(&src, ip, src.len(), false, *step == 1, Beat::Len(0));
                if ip - entered > ROW_SKIP {
                    enter(&src, entered..entered + ROW_SKIP_START);
                    enter(&src, ip - ROW_SKIP_END..ip + 1);
                } else {
                    enter(&src, entered..ip + 1);
                }
                entered = ip + 1;
                ip += step;
            }
        }
        assert_eq!(rows.tags, plain.tags);
        assert_eq!(rows.table, plain.table);
    }

    #[test]
    fn tag_masks_mark_exactly_the_equal_bytes() {
        let tags: Vec<u8> = (0..64u32).map(|i| (i * 37 % 7) as u8).collect();
        for len in [16, 32, 64] {
            let tags = &tags[..len];
            for tag in 0..8u8 {
                let mask = match_mask(tags, tag);
                assert_eq!(mask >> (len - 1) >> 1, 0, "bits past {len}");
                for (i, &t) in tags.iter().enumerate() {
                    assert_eq!(mask >> i & 1 == 1, t == tag, "tag {tag} at {i} of {len}");
                }
                assert_eq!(match_mask_narrow(tags, tag), match_mask_wide(tags, tag));
            }
        }
        // Bytes next to a match, and 0x80 and 0xFF, aren't mistaken for one.
        let tricky = [0u8, 1, 0x80, 0xFF, 0, 0x7F, 0x81, 0].repeat(2);
        for f in [match_mask_narrow, match_mask_wide] {
            assert_eq!(f(&tricky, 0), 0b1001_0001_1001_0001);
            assert_eq!(f(&tricky, 0x80), 0b0000_0100_0000_0100);
        }
    }
}
