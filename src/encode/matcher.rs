//! What every match finder shares: reading the input, hashing, measuring matches, and
//! recording sequences.

use std::ops::Range;

use super::seq::{Reps, Seq, SeqStore};

/// The input as a scan reads it: a slice, or a small input's copy in a [`Small`] buffer.
pub(crate) trait Bytes<'a>: Copy {
    /// All of it, for the less frequent work (measuring and recording matches).
    fn all(self) -> &'a [u8];
    fn read64(self, pos: usize) -> u64;
    fn read32(self, pos: usize) -> u32;
    fn byte(self, pos: usize) -> u8;
}

impl<'a> Bytes<'a> for &'a [u8] {
    #[inline(always)]
    fn all(self) -> &'a [u8] {
        self
    }
    #[inline(always)]
    fn read64(self, pos: usize) -> u64 {
        read64(self, pos)
    }
    #[inline(always)]
    fn read32(self, pos: usize) -> u32 {
        read32(self, pos)
    }
    #[inline(always)]
    fn byte(self, pos: usize) -> u8 {
        self[pos]
    }
}

/// The most input a [`Small`] copy holds.
pub(crate) const SMALL: usize = 1 << 16;

/// A small input's copy, kept from block to block of a frame.
///
/// Every index into it is masked to under [`SMALL`], and the buffer has 8 bytes more than
/// that, so the compiler can see that no read needs a bounds check. For positions in the
/// input the mask changes nothing.
#[derive(Default)]
pub(crate) struct SmallCopy {
    buf: Vec<u8>,
    /// How much of the frame's input is copied: within a frame it only grows.
    copied: usize,
}

impl SmallCopy {
    /// `src`, the frame's input up to the end of the block, read from the copy; `None` if it's
    /// too long. Copies only what's new since the last block.
    pub(crate) fn view(&mut self, src: &[u8]) -> Option<Small<'_>> {
        if src.len() > SMALL {
            return None;
        }
        if self.buf.is_empty() {
            self.buf = vec![0; SMALL + 8];
        }
        let buf: &mut [u8; SMALL + 8] = self.buf.as_mut_slice().try_into().ok()?;
        let from = if self.copied <= src.len() {
            self.copied
        } else {
            0
        };
        buf.get_mut(from..src.len())?
            .copy_from_slice(src.get(from..)?);
        self.copied = src.len();
        Some(Small {
            buf,
            len: src.len(),
        })
    }

    /// Forgets the copy, for a new frame (keeping its memory).
    pub(crate) fn reset(&mut self) {
        self.copied = 0;
    }
}

/// A finder's memory, kept for the next one when a compressor goes on to an input that needs
/// other parameters: for small inputs, allocating and clearing it afresh costs a good part of
/// what compressing does.
#[derive(Default)]
pub(crate) struct Memory {
    pub(crate) tables: [Vec<u32>; 2],
    pub(crate) small: SmallCopy,
}

impl Memory {
    /// Table `i`'s memory as a table of `1 << log` zeros.
    pub(crate) fn table(&mut self, i: usize, log: u32) -> Vec<u32> {
        let mut table = std::mem::take(&mut self.tables[i]);
        if table.capacity() < 1 << log {
            return vec![0; 1 << log];
        }
        table.clear();
        table.resize(1 << log, 0);
        table
    }

    /// The small input's copy, empty.
    pub(crate) fn small(&mut self) -> SmallCopy {
        self.small.reset();
        std::mem::take(&mut self.small)
    }
}

/// An input of at most [`SMALL`] bytes, read from its [`SmallCopy`].
#[derive(Clone, Copy)]
pub(crate) struct Small<'a> {
    buf: &'a [u8; SMALL + 8],
    len: usize,
}

impl<'a> Bytes<'a> for Small<'a> {
    #[inline(always)]
    fn all(self) -> &'a [u8] {
        &self.buf[..self.len]
    }
    #[inline(always)]
    fn read64(self, pos: usize) -> u64 {
        let p = pos & (SMALL - 1);
        let mut a = [0u8; 8];
        a.copy_from_slice(&self.buf[p..p + 8]);
        u64::from_le_bytes(a)
    }
    #[inline(always)]
    fn read32(self, pos: usize) -> u32 {
        let p = pos & (SMALL - 1);
        let mut a = [0u8; 4];
        a.copy_from_slice(&self.buf[p..p + 4]);
        u32::from_le_bytes(a)
    }
    #[inline(always)]
    fn byte(self, pos: usize) -> u8 {
        self.buf[pos & (SMALL - 1)]
    }
}

/// A match finder: turns one block of `src` into sequences, using everything before the
/// block as history. `Send` and `Sync`, so the compressors that hold one are too.
pub(crate) trait MatchFinder: Send + Sync {
    /// Finds sequences for `src[block]`, appending them and their literals to `store` and
    /// updating `reps` the way the decoder will.
    fn find(&mut self, src: &[u8], block: Range<usize>, reps: &mut Reps, store: &mut SeqStore);

    /// Forgets everything, as if new, keeping the tables' memory (for the next frame).
    fn reset(&mut self);

    /// Gives up the finder's memory, for the finder that takes its place. Only worth doing for
    /// the fast strategies.
    fn take_memory(&mut self) -> Memory {
        Memory::default()
    }
}

#[inline(always)]
pub(crate) fn read32(src: &[u8], pos: usize) -> u32 {
    // Copied whole, so it compiles to one load (built byte by byte it can become four).
    let mut a = [0u8; 4];
    a.copy_from_slice(&src[pos..pos + 4]);
    u32::from_le_bytes(a)
}

#[inline(always)]
pub(crate) fn read64(src: &[u8], pos: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&src[pos..pos + 8]);
    u64::from_le_bytes(a)
}

const PRIME3: u32 = 506_832_829;
const PRIME4: u32 = 2_654_435_761;
const PRIME5: u64 = 889_523_592_379;
const PRIME6: u64 = 227_718_039_650_203;
const PRIME7: u64 = 58_295_818_150_454_627;
const PRIME8: u64 = 0xCF1B_BCDC_B7A5_6463;

/// A hash of the `MLS` (3 to 8) bytes at `pos`, `bits` wide. Needs 8 readable bytes for
/// `MLS` over 4. The finders are generic over `MLS`, so this compiles to one case.
#[inline(always)]
pub(crate) fn hash<const MLS: u32>(src: &[u8], pos: usize, bits: u32) -> usize {
    hash_dyn(src, pos, MLS, bits)
}

/// [`hash`] with the length known only at run time.
#[inline(always)]
pub(crate) fn hash_dyn(src: &[u8], pos: usize, mls: u32, bits: u32) -> usize {
    match mls {
        3 | 4 => hash_word(u64::from(read32(src, pos)), mls, bits),
        _ => hash_word(read64(src, pos), mls, bits),
    }
}

/// [`hash`] of the bytes already read: `word` holds the 8 at the position (or at least the
/// first 4, for `mls` 3 and 4), first byte lowest. A scan that compares the bytes it hashed
/// reads them once.
#[inline(always)]
pub(crate) fn hash_word(word: u64, mls: u32, bits: u32) -> usize {
    match mls {
        3 => (((word as u32) << 8).wrapping_mul(PRIME3) >> (32 - bits)) as usize,
        4 => ((word as u32).wrapping_mul(PRIME4) >> (32 - bits)) as usize,
        5 => ((word << 24).wrapping_mul(PRIME5) >> (64 - bits)) as usize,
        6 => ((word << 16).wrapping_mul(PRIME6) >> (64 - bits)) as usize,
        7 => ((word << 8).wrapping_mul(PRIME7) >> (64 - bits)) as usize,
        _ => (word.wrapping_mul(PRIME8) >> (64 - bits)) as usize,
    }
}

/// How many bytes match at `a` and `b` (with `b` < `a`), not reading at or past `limit`.
#[inline(always)]
pub(crate) fn count(src: &[u8], a: usize, b: usize, limit: usize) -> usize {
    // Slice both once, so the loop runs without a bounds check per step.
    let n = limit.saturating_sub(a);
    let (x, y) = (&src[a..a + n], &src[b..b + n]);
    let (xs, _) = x.as_chunks::<8>();
    let (ys, _) = y.as_chunks::<8>();
    for (i, (p, q)) in xs.iter().zip(ys).enumerate() {
        let diff = u64::from_le_bytes(*p) ^ u64::from_le_bytes(*q);
        if diff != 0 {
            return i * 8 + (diff.trailing_zeros() / 8) as usize;
        }
    }
    let done = xs.len() * 8;
    done + x[done..]
        .iter()
        .zip(&y[done..])
        .take_while(|(p, q)| p == q)
        .count()
}

/// [`count`], out of line for the few matches that go on past what was compared inline.
#[inline(never)]
fn count_rest(src: &[u8], a: usize, b: usize, limit: usize) -> usize {
    count(src, a, b, limit)
}

/// [`count`] for matches of around 8 bytes (as the lazy strategies find them): the first 16
/// bytes compared at once, with no branch on whether the match ends in the first 8, which
/// can't be predicted.
#[inline(always)]
pub(crate) fn count_medium(src: &[u8], a: usize, b: usize, limit: usize) -> usize {
    // One check for each 16 bytes.
    if let (true, Some(x), Some(y)) = (
        a + 16 <= limit,
        src.get(a..).and_then(|x| x.first_chunk::<16>()),
        src.get(b..).and_then(|y| y.first_chunk::<16>()),
    ) {
        let diff = u128::from_le_bytes(*x) ^ u128::from_le_bytes(*y);
        if diff != 0 {
            return (diff.trailing_zeros() / 8) as usize;
        }
        return 16 + count_rest(src, a + 16, b + 16, limit);
    }
    count_rest(src, a, b, limit)
}

/// [`count`] for matches that are mostly short (as the fast strategies find them): the first
/// 8 bytes compared at once, without setting up the loop.
#[inline(always)]
pub(crate) fn count_short(src: &[u8], a: usize, b: usize, limit: usize) -> usize {
    if a + 8 <= limit {
        let diff = read64(src, a) ^ read64(src, b);
        if diff != 0 {
            return (diff.trailing_zeros() / 8) as usize;
        }
        return 8 + count(src, a + 8, b + 8, limit);
    }
    count(src, a, b, limit)
}

/// Records literals `src[anchor..start]` and a match of `len` bytes `offset` back.
#[inline(always)]
pub(crate) fn emit(
    src: &[u8],
    anchor: usize,
    start: usize,
    offset: usize,
    len: usize,
    reps: &mut Reps,
    store: &mut SeqStore,
) {
    debug_assert!(
        offset > 0
            && offset <= start
            && src[start..start + len] == src[start - offset..start - offset + len],
        "a bad match at {start}: offset {offset}, length {len}, anchor {anchor}"
    );
    let lit_len = (start - anchor) as u32;
    store.push_lits(src, anchor, start);
    let off_value = reps.code(offset as u32, lit_len);
    store.push_seq(Seq {
        lit_len,
        match_len: len as u32,
        off_value,
    });
}

/// Records literals `src[anchor..start]` and a match of `len` bytes coded as `off_value` (a
/// repeat code or an offset + 3), if the bytes really match there; returns whether they did
/// (a parser that tracks the repeat offsets itself can't make a wrong match this way). For the
/// optimal parser: the sequence is recorded uncoded, after [`SeqStore::prepare_raw`].
pub(crate) fn emit_coded(
    src: &[u8],
    anchor: usize,
    start: usize,
    off_value: u32,
    len: usize,
    reps: &mut Reps,
    store: &mut SeqStore,
) -> bool {
    let lit_len = (start - anchor) as u32;
    let offset = reps.resolve(off_value, lit_len) as usize;
    let valid = offset > 0
        && offset <= start
        && start + len <= src.len()
        && src[start..start + len] == src[start - offset..start - offset + len];
    if valid {
        reps.apply(off_value, lit_len);
        store.push_lits(src, anchor, start);
        store.push_raw_seq(Seq {
            lit_len,
            match_len: len as u32,
            off_value,
        });
    }
    valid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counting_stops_at_the_first_difference_or_the_limit() {
        let src = b"abcdefghijabcdefghXjabcdefghijabcdefghij";
        assert_eq!(count(src, 10, 0, src.len()), 8);
        assert_eq!(count(src, 30, 20, src.len()), 10);
        assert_eq!(count(src, 30, 20, 35), 5);
    }

    #[test]
    fn counting_agrees_with_one_byte_at_a_time() {
        let mut src: Vec<u8> = (0..200u32).map(|i| (i % 7) as u8).collect();
        src[150] = 99;
        for b in 0..20 {
            for a in b + 1..60 {
                for limit in [a, a + 1, a + 9, a + 30, 200] {
                    let limit = limit.min(200);
                    let slow = (a..limit).take_while(|&i| src[i] == src[i - a + b]).count();
                    assert_eq!(count(&src, a, b, limit), slow, "{a} {b} {limit}");
                }
            }
        }
    }

    #[test]
    fn counting_short_agrees_with_counting() {
        let mut src: Vec<u8> = (0..200u32).map(|i| (i % 7) as u8).collect();
        src[150] = 99;
        for b in 0..20 {
            for a in b + 1..60 {
                for limit in [a, a + 1, a + 7, a + 8, a + 9, a + 30, 200] {
                    let limit = limit.min(200);
                    assert_eq!(count_short(&src, a, b, limit), count(&src, a, b, limit));
                }
            }
        }
    }

    #[test]
    fn literal_runs_append_exactly() {
        let src: Vec<u8> = (0..100u8).collect();
        for (from, to) in [(0, 0), (3, 4), (10, 26), (10, 27), (90, 100), (0, 100)] {
            let mut store = SeqStore::default();
            store.prepare(102);
            store.push_lits(b"xy", 0, 2);
            store.push_lits(&src, from, to);
            assert_eq!(store.lits()[..2], *b"xy");
            assert_eq!(store.lits()[2..], src[from..to]);
        }
    }

    #[test]
    fn hashes_fit_their_width() {
        let src: Vec<u8> = (0..64u8).collect();
        for mls in 3..=8 {
            for pos in 0..40 {
                assert!(hash_dyn(&src, pos, mls, 12) < 1 << 12);
            }
        }
    }

    #[test]
    fn counts_agree() {
        // Differing at each place around the 8 and 16 bytes compared at once, or nowhere, and
        // with the limit at each place too.
        for same in 0..40 {
            let mut data = vec![7u8; 100];
            if same < 39 {
                data[50 + same] = 8;
            }
            for limit in 50..=90 {
                let want = (50..limit).take_while(|&i| data[i] == data[i - 50]).count();
                for f in [count, count_short, count_medium] {
                    assert_eq!(f(&data, 50, 0, limit), want, "{same} the same, to {limit}");
                }
            }
        }
    }
}
