//! The crate's only `unsafe` code, and only built with the `prefetch` feature, which is off
//! by default: one instruction that asks the processor to fetch memory ahead of its use.
//!
//! It exists until Rust has a safe one: `core::hint::prefetch_read`, unstable as of 1.100
//! (<https://github.com/rust-lang/rust/issues/146941>). An ordinary read ahead of time is no
//! substitute: the processor has to wait for its result before it can finish it.
#![allow(unsafe_code, reason = "a prefetch has no safe form in stable Rust yet")]

/// Starts fetching `slice[index]` into the cache, if it exists. A hint: it changes no data and
/// no result. Does nothing on processors other than x86-64 and aarch64.
#[inline(always)]
pub(super) fn prefetch<T>(slice: &[T], index: usize) {
    let Some(item) = slice.get(index) else {
        return;
    };
    #[cfg(target_arch = "x86_64")]
    // SAFETY: SSE, which this needs, is part of every x86-64 processor, and `item` is a
    // reference, so its address is valid. (A prefetch of any other would do no harm either.)
    unsafe {
        use core::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        _mm_prefetch::<_MM_HINT_T0>(core::ptr::from_ref(item).cast());
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: the instruction changes no register, flag, stack or memory, as the options say,
    // and `item` is a reference, so its address is valid. (As above, any other is harmless.)
    unsafe {
        core::arch::asm!(
            "prfm pldl1keep, [{0}]",
            in(reg) core::ptr::from_ref(item),
            options(nostack, preserves_flags, readonly)
        );
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let _ = item;
}

#[cfg(test)]
mod tests {
    use super::prefetch;

    #[test]
    fn outside_the_slice_is_fine() {
        let items = [1u32, 2, 3];
        for index in [0, 2, 3, 1 << 30, usize::MAX] {
            prefetch(&items, index);
        }
        prefetch::<u8>(&[], 0);
        assert_eq!(items, [1, 2, 3]);
    }
}
