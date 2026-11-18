//! Memory helpers of `src/system/core/utils.c`: heap figures and
//! page-lifetime buffers.

/// `heap_usage`: bytes the C heap has handed out, and holds from the system.
/// Zeros where the C library does not say (anything but glibc).
pub fn heap_usage() -> (usize, usize) {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // mallinfo2 is glibc 2.33+, the R1 has 2.22: the int-based one, read
        // as unsigned (wraps only past 4 GB on a 56 MB machine).
        #[allow(deprecated)]
        let info = unsafe { libc::mallinfo() };
        let u = |v: libc::c_int| v as libc::c_uint as usize;
        (u(info.uordblks), u(info.arena) + u(info.hblkhd))
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        (0, 0)
    }
}

/// `big_alloc`/`big_free`: a zeroed buffer for one page's lifetime, straight
/// from the kernel. malloc'd blocks under the mmap threshold never go back to
/// the system, so a page's megabyte would stay resident after the page closes.
/// Freed on drop. On non-Unix hosts an ordinary allocation stands in.
pub struct BigBuf {
    #[cfg(unix)]
    ptr: std::ptr::NonNull<u8>,
    #[cfg(not(unix))]
    buf: Vec<u8>,
    len: usize,
}

// The mapping is owned exclusively, like a Vec.
unsafe impl Send for BigBuf {}
unsafe impl Sync for BigBuf {}

#[cfg(unix)]
fn whole_pages(size: usize) -> usize {
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let unit = if page > 0 { page as usize } else { 4096 };
    size.div_ceil(unit) * unit
}

impl BigBuf {
    /// `None` for size 0 or when the kernel refuses.
    pub fn new(len: usize) -> Option<Self> {
        if len == 0 {
            return None;
        }
        #[cfg(unix)]
        {
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    whole_pages(len),
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                return None;
            }
            Some(Self { ptr: std::ptr::NonNull::new(p.cast())?, len })
        }
        #[cfg(not(unix))]
        {
            Some(Self { buf: vec![0; len], len })
        }
    }
}

impl std::ops::Deref for BigBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        #[cfg(unix)]
        return unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) };
        #[cfg(not(unix))]
        return &self.buf[..self.len];
    }
}

impl std::ops::DerefMut for BigBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        #[cfg(unix)]
        return unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) };
        #[cfg(not(unix))]
        return &mut self.buf[..self.len];
    }
}

#[cfg(unix)]
impl Drop for BigBuf {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.ptr.as_ptr().cast(), whole_pages(self.len)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn big_buf_is_zeroed_and_writable() {
        assert!(BigBuf::new(0).is_none());
        let mut b = BigBuf::new(88 * 1024).unwrap();
        assert_eq!(b.len(), 88 * 1024);
        assert!(b.iter().all(|&x| x == 0));
        b[88 * 1024 - 1] = 7;
        assert_eq!(b[88 * 1024 - 1], 7);
    }

    #[test]
    fn heap_usage_does_not_crash() {
        let (used, total) = heap_usage();
        assert!(used <= total || total == 0);
    }
}
