//! Test-only global allocator that makes every byte-aligned allocation start on an odd address.
//!
//! The system allocator returns memory aligned well beyond one byte even for a one-byte-aligned
//! layout, so a `Vec<u8>` handed to code that needs wider alignment would pass a test by luck. In
//! the `iso22900` test binary this allocator shifts every layout whose alignment is 1 by one byte,
//! so such a buffer is misaligned for any wider type; layouts with a greater alignment are passed
//! through unchanged.

use std::alloc::{GlobalAlloc, Layout, System};

pub(crate) struct MisalignedBytes;

/// The layout actually requested from the system for a one-byte-aligned `layout`: one spare byte
/// in front, and an alignment of 2 so that `base + 1` is odd.
fn shifted(layout: Layout) -> Layout {
    Layout::from_size_align(layout.size() + 1, 2)
        .expect("a size that fits a layout plus one byte still fits the maximum layout size")
}

// SAFETY: every method forwards to `System`. For an alignment of 1 the block is allocated with
// one more byte and alignment 2, the caller gets `base + 1` (valid for `layout.size()` bytes and
// trivially 1-aligned), and the same shift is undone before the block goes back to `System` with
// the layout it was allocated with. Other layouts are not touched.
unsafe impl GlobalAlloc for MisalignedBytes {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.align() != 1 {
            // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
            return unsafe { System.alloc(layout) };
        }
        // SAFETY: `shifted(layout)` has a nonzero size, as `alloc` requires.
        let base = unsafe { System.alloc(shifted(layout)) };
        if base.is_null() {
            base
        } else {
            // SAFETY: the block is `layout.size() + 1` bytes long, so `base + 1` is inside it.
            unsafe { base.add(1) }
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if layout.align() != 1 {
            // SAFETY: the caller upholds `GlobalAlloc::alloc_zeroed`'s contract for `layout`.
            return unsafe { System.alloc_zeroed(layout) };
        }
        // SAFETY: `shifted(layout)` has a nonzero size, as `alloc_zeroed` requires.
        let base = unsafe { System.alloc_zeroed(shifted(layout)) };
        if base.is_null() {
            base
        } else {
            // SAFETY: the block is `layout.size() + 1` bytes long, so `base + 1` is inside it.
            unsafe { base.add(1) }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if layout.align() != 1 {
            // SAFETY: `ptr` came from `alloc` with this `layout`, so from `System` with it.
            return unsafe { System.dealloc(ptr, layout) };
        }
        // SAFETY: `ptr` came from `alloc` with this `layout`, so it is `base + 1` of a block
        // `System` allocated with `shifted(layout)`.
        unsafe { System.dealloc(ptr.sub(1), shifted(layout)) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if layout.align() != 1 {
            // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract, passed on unchanged.
            return unsafe { System.realloc(ptr, layout, new_size) };
        }
        // SAFETY: `ptr` is `base + 1` of a block `System` allocated with `shifted(layout)`, and
        // the caller guarantees `new_size` is nonzero and does not overflow when rounded up.
        let base = unsafe { System.realloc(ptr.sub(1), shifted(layout), new_size + 1) };
        if base.is_null() {
            base
        } else {
            // SAFETY: the block is `new_size + 1` bytes long, so `base + 1` is inside it. The
            // reallocation kept the contents of the old block (the shifted prefix too), and the
            // data stays at an offset of one byte from the block start.
            unsafe { base.add(1) }
        }
    }
}
