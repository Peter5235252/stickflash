use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use std::ptr::NonNull;

/// A zeroed, page-aligned buffer for unbuffered (direct) disk I/O.
///
/// Windows `FILE_FLAG_NO_BUFFERING` and Linux/macOS `O_DIRECT` require buffer
/// addresses, file offsets, and transfer lengths to be aligned to the device
/// sector size. 4096-byte alignment and 4096-byte rounding satisfy every
/// commonly supported sector size (512, 512e, and 4Kn).
pub(crate) struct AlignedBuffer {
    ptr: NonNull<u8>,
    len: usize,
    layout: Layout,
}

// The buffer is exclusively owned and contains plain bytes.
unsafe impl Send for AlignedBuffer {}

impl AlignedBuffer {
    pub(crate) const ALIGN: usize = 4096;

    pub(crate) fn new(len: usize) -> Self {
        let alloc_len = len.max(1);
        let layout =
            Layout::from_size_align(alloc_len, Self::ALIGN).expect("valid aligned buffer layout");
        // SAFETY: layout has non-zero size and a power-of-two alignment.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).unwrap_or_else(|| handle_alloc_error(layout));
        Self {
            ptr,
            len: alloc_len,
            layout,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn as_mut_ptr(&mut self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        // SAFETY: the allocation is valid for `len` initialized bytes.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    /// Mutable slice view, used by the Linux O_DIRECT read-back path.
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: the allocation is valid for `len` initialized bytes.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        // SAFETY: allocated with the same layout in `new`.
        unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
    }
}
