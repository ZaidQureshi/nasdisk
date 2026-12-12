//! Heap buffers aligned for unbuffered I/O, and a pool of them.
//!
//! Windows requires the buffers of unbuffered file and raw disk I/O to be
//! aligned to the sector size; Linux O_DIRECT does too. Every buffer here
//! starts on a 4 KiB boundary.

use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::sync::Mutex;

/// Alignment of every [`AlignedBuf`].
pub const ALIGN: usize = 4096;

/// A byte buffer whose start is aligned to [`ALIGN`] bytes.
///
/// The allocation is zeroed when it is made, so every byte of the capacity is
/// always initialized: changing the length within the capacity is safe and
/// costs nothing.
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    len: usize,
    cap: usize,
}

// SAFETY: an AlignedBuf owns its allocation exclusively, like a Vec<u8>.
unsafe impl Send for AlignedBuf {}
// SAFETY: shared references only allow reads.
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    /// An empty buffer that has allocated nothing yet.
    pub const fn new() -> Self {
        // SAFETY: not null. The pointer is aligned like an allocation, and
        // never read or written through, since the capacity is 0.
        AlignedBuf { ptr: unsafe { NonNull::new_unchecked(ALIGN as *mut u8) }, len: 0, cap: 0 }
    }

    /// An empty buffer with room for at least `cap` bytes. A capacity of 0
    /// allocates nothing.
    pub fn with_capacity(cap: usize) -> Self {
        if cap == 0 {
            return Self::new();
        }
        let cap = cap.next_multiple_of(ALIGN);
        let layout = Layout::from_size_align(cap, ALIGN).expect("buffer size overflows");
        // SAFETY: the layout has a nonzero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(ptr).unwrap_or_else(|| handle_alloc_error(layout));
        AlignedBuf { ptr, len: 0, cap }
    }

    /// A buffer of `len` zero bytes.
    pub fn zeroed(len: usize) -> Self {
        let mut b = Self::with_capacity(len);
        b.len = len;
        b
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Sets the length, growing the allocation if needed. Bytes beyond the
    /// old length hold whatever they last held (zeros if never written).
    pub fn set_len(&mut self, len: usize) {
        if len > self.cap {
            self.grow(len);
        }
        self.len = len;
    }

    /// Like `Vec::resize(len, 0)`: new bytes are zero.
    pub fn resize_zeroed(&mut self, len: usize) {
        let old = self.len;
        self.set_len(len);
        if len > old {
            self[old..].fill(0);
        }
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn extend_from_slice(&mut self, s: &[u8]) {
        let old = self.len;
        self.set_len(old + s.len());
        self[old..].copy_from_slice(s);
    }

    fn grow(&mut self, min: usize) {
        let mut n = Self::with_capacity(min.max(self.cap.saturating_mul(2)));
        n.len = self.len;
        n.copy_from_slice(self);
        *self = n;
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        if self.cap == 0 {
            return; // nothing was allocated
        }
        // SAFETY: the pointer came from alloc_zeroed with this layout.
        unsafe { dealloc(self.ptr.as_ptr(), Layout::from_size_align_unchecked(self.cap, ALIGN)) }
    }
}

impl Deref for AlignedBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: len <= cap and the whole capacity is initialized.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as for deref, and we hold the only reference.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Default for AlignedBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for AlignedBuf {
    fn clone(&self) -> Self {
        let mut b = Self::zeroed(self.len);
        b.copy_from_slice(self);
        b
    }
}

impl fmt::Debug for AlignedBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AlignedBuf {{ len: {}, cap: {} }}", self.len, self.cap)
    }
}

/// Reuses aligned scratch buffers, so that large reads don't pay for fresh
/// allocations and page faults every time.
pub struct BufPool {
    free: Mutex<Vec<AlignedBuf>>,
    keep: usize,
    max_bytes: usize,
}

impl BufPool {
    /// Keeps up to `keep` returned buffers of at most `max_bytes` each.
    pub fn new(keep: usize, max_bytes: usize) -> Self {
        BufPool { free: Mutex::new(Vec::new()), keep, max_bytes }
    }

    /// A buffer of `len` bytes with unspecified contents.
    pub fn get(&self, len: usize) -> PoolBuf<'_> {
        PoolBuf { pool: self, buf: Some(self.take(len)) }
    }

    /// A buffer of `len` bytes (contents unspecified) that the caller owns;
    /// [`BufPool::put`] returns it.
    pub fn take(&self, len: usize) -> AlignedBuf {
        let mut b = {
            let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
            match free.iter().position(|b| b.capacity() >= len) {
                Some(i) => free.swap_remove(i),
                None => free.pop().unwrap_or_default(),
            }
        };
        b.clear();
        b.set_len(len);
        b
    }

    /// Keeps a buffer for later [`BufPool::take`]s.
    pub fn put(&self, b: AlignedBuf) {
        if b.capacity() <= self.max_bytes {
            let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
            if free.len() < self.keep {
                free.push(b);
            }
        }
    }
}

/// A buffer borrowed from a [`BufPool`]; it goes back when dropped.
pub struct PoolBuf<'a> {
    pool: &'a BufPool,
    buf: Option<AlignedBuf>,
}

impl Deref for PoolBuf<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.buf.as_deref().unwrap_or_default()
    }
}

impl DerefMut for PoolBuf<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.buf.as_deref_mut().unwrap_or_default()
    }
}

impl Drop for PoolBuf<'_> {
    fn drop(&mut self) {
        if let Some(b) = self.buf.take() {
            self.pool.put(b);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_and_zeroed() {
        let mut b = AlignedBuf::zeroed(10_000);
        assert_eq!(b.as_ptr() as usize % ALIGN, 0);
        assert!(b.iter().all(|&x| x == 0));
        b[9_999] = 7;
        b.set_len(100_000);
        assert_eq!(b.as_ptr() as usize % ALIGN, 0);
        assert_eq!(b[9_999], 7);
        assert!(b[10_000..].iter().all(|&x| x == 0));
        b.resize_zeroed(5);
        b.resize_zeroed(10_000);
        assert_eq!(b[9_999], 0);
        b.clear();
        b.extend_from_slice(&[1, 2, 3]);
        assert_eq!(&b[..], &[1, 2, 3]);
        assert_eq!(b.clone()[..], b[..]);
    }

    #[test]
    fn an_empty_buffer_allocates_nothing() {
        let mut b = AlignedBuf::default();
        assert_eq!((b.len(), b.capacity()), (0, 0));
        assert_eq!(b.as_ptr() as usize % ALIGN, 0);
        assert!(b.is_empty());
        assert_eq!(b.clone().capacity(), 0);
        b.extend_from_slice(&[5; 10]);
        assert_eq!(b.as_ptr() as usize % ALIGN, 0);
        assert_eq!(&b[..], &[5; 10]);
        assert_eq!(b.capacity(), ALIGN);
        assert_eq!(AlignedBuf::with_capacity(0).capacity(), 0);
        assert_eq!(AlignedBuf::zeroed(0).capacity(), 0);
    }

    #[test]
    fn pool_reuses_buffers() {
        let pool = BufPool::new(2, 1 << 20);
        let p = {
            let mut a = pool.get(8192);
            a[0] = 1;
            a.as_ptr()
        };
        let b = pool.get(4096);
        assert_eq!(b.as_ptr(), p);
        assert_eq!(b.len(), 4096);
        assert_eq!(b.as_ptr() as usize % ALIGN, 0);
        let big = pool.get(2 << 20);
        assert_eq!(big.len(), 2 << 20);
    }
}
