use std::fs::File;
use std::io;
use std::path::Path;

pub const MADV_RANDOM: i32 = 1;
pub const MADV_SEQUENTIAL: i32 = 2;
pub const MADV_WILLNEED: i32 = 3;
pub const MADV_DONTNEED: i32 = 4;

#[cfg(unix)]
mod imp {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::ptr;

    const PROT_READ: i32 = 1;
    const MAP_SHARED: i32 = 1;
    const MAP_FAILED: *mut u8 = usize::MAX as *mut u8;
    #[cfg(target_os = "linux")]
    const POSIX_FADV_DONTNEED: i32 = 4;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;

    unsafe extern "C" {
        fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
        fn munmap(addr: *mut u8, len: usize) -> i32;
        fn madvise(addr: *mut u8, len: usize, advice: i32) -> i32;
        fn mincore(addr: *mut u8, len: usize, vec: *mut u8) -> i32;
        #[cfg(target_os = "linux")]
        fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
        fn flock(fd: i32, operation: i32) -> i32;
    }

    pub struct DirLock {
        _file: File,
    }

    impl DirLock {
        pub fn try_acquire(path: &Path) -> io::Result<Self> {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(path)?;
            let rc = unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                return Err(io::Error::new(
                    err.kind(),
                    format!("index lock {} busy: {err}", path.display()),
                ));
            }
            Ok(Self { _file: f })
        }
    }

    #[inline]
    fn os_page_size() -> usize {
        static PAGE_SZ: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *PAGE_SZ.get_or_init(|| {
            #[cfg(target_os = "macos")]
            const SC_PAGESIZE: Option<i32> = Some(29);
            #[cfg(target_os = "linux")]
            const SC_PAGESIZE: Option<i32> = Some(30);
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            const SC_PAGESIZE: Option<i32> = None;
            if let Some(code) = SC_PAGESIZE {
                unsafe extern "C" {
                    fn sysconf(name: i32) -> isize;
                }
                let sz = unsafe { sysconf(code) };
                if sz >= 4096 && (sz as usize).is_power_of_two() {
                    return sz as usize;
                }
            }
            4096
        })
    }

    #[inline]
    pub fn is_page_resident(slice: &[u8]) -> bool {
        if slice.is_empty() {
            return true;
        }
        let ps = os_page_size();
        let aligned = (slice.as_ptr() as usize) & !(ps - 1);
        let mut vec = 0u8;
        let rc = unsafe { mincore(aligned as *mut u8, ps, &mut vec) };
        rc == 0 && (vec & 1) != 0
    }

    #[inline]
    pub fn advise_willneed_slice(slice: &[u8]) {
        if slice.is_empty() {
            return;
        }
        let ps = os_page_size();
        let addr = slice.as_ptr() as usize;
        let aligned = addr & !(ps - 1);
        let len = (addr - aligned) + slice.len();
        unsafe {
            madvise(aligned as *mut u8, len, MADV_WILLNEED);
        }
    }

    #[inline]
    pub fn advise_dontneed_slice(slice: &[u8]) {
        let ps = os_page_size();
        if slice.len() < ps {
            return;
        }
        let mask = !(ps - 1);
        let start = (slice.as_ptr() as usize + (ps - 1)) & mask;
        let end = (slice.as_ptr() as usize + slice.len()) & mask;
        if end > start {
            unsafe {
                madvise(start as *mut u8, end - start, MADV_DONTNEED);
            }
        }
    }

    pub fn drop_file_cache(path: &Path) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            let f = File::open(path)?;
            let rc = unsafe { posix_fadvise(f.as_raw_fd(), 0, 0, POSIX_FADV_DONTNEED) };
            if rc != 0 {
                return Err(io::Error::from_raw_os_error(rc));
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = path;
        Ok(())
    }

    pub struct Mmap {
        ptr: *mut u8,
        len: usize,
    }

    unsafe impl Send for Mmap {}
    unsafe impl Sync for Mmap {}

    impl Mmap {
        pub fn open(path: &Path) -> io::Result<Self> {
            let f = File::open(path)?;
            let len = f.metadata()?.len() as usize;
            if len == 0 {
                return Ok(Self {
                    ptr: ptr::NonNull::dangling().as_ptr(),
                    len: 0,
                });
            }
            let p = unsafe {
                mmap(
                    ptr::null_mut(),
                    len,
                    PROT_READ,
                    MAP_SHARED,
                    f.as_raw_fd(),
                    0,
                )
            };
            if p == MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { ptr: p, len })
        }

        pub fn advise(&self, advice: i32) {
            if self.len > 0 {
                unsafe {
                    madvise(self.ptr, self.len, advice);
                }
            }
        }

        #[inline]
        pub fn as_slice(&self) -> &[u8] {
            if self.len == 0 {
                &[]
            } else {
                unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
            }
        }

        #[inline]
        pub fn len(&self) -> usize {
            self.len
        }
    }

    impl Drop for Mmap {
        fn drop(&mut self) {
            if self.len > 0 {
                unsafe {
                    munmap(self.ptr, self.len);
                }
            }
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::*;

    pub struct DirLock {
        _file: File,
    }

    impl DirLock {
        pub fn try_acquire(path: &Path) -> io::Result<Self> {
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).read(true).write(true).truncate(false);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                opts.share_mode(0);
            }
            let f = opts.open(path).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("index lock {} busy: {err}", path.display()),
                )
            })?;
            Ok(Self { _file: f })
        }
    }

    #[inline]
    pub fn is_page_resident(_slice: &[u8]) -> bool {
        true
    }

    #[inline]
    pub fn advise_willneed_slice(_slice: &[u8]) {}

    #[inline]
    pub fn advise_dontneed_slice(_slice: &[u8]) {}

    pub fn drop_file_cache(_path: &Path) -> io::Result<()> {
        Ok(())
    }

    pub struct Mmap {
        data: Box<[u8]>,
    }

    impl Mmap {
        pub fn open(path: &Path) -> io::Result<Self> {
            Ok(Self {
                data: std::fs::read(path)?.into_boxed_slice(),
            })
        }

        pub fn advise(&self, _advice: i32) {}

        #[inline]
        pub fn as_slice(&self) -> &[u8] {
            &self.data
        }

        #[inline]
        pub fn len(&self) -> usize {
            self.data.len()
        }
    }
}

pub use imp::{
    DirLock, Mmap, advise_dontneed_slice, advise_willneed_slice, drop_file_cache, is_page_resident,
};

impl std::ops::Deref for Mmap {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}
