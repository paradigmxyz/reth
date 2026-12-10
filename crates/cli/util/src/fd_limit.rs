//! Raising the file descriptor limit of the process.

use std::io;

/// The soft file descriptor limit before and after [`raise_fd_limit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RaisedFdLimit {
    /// The soft limit before the call.
    pub from: u64,
    /// The soft limit after the call.
    pub to: u64,
}

/// Raises the soft file descriptor limit of the process to its hard limit, or on macOS to
/// `kern.maxfilesperproc` if that is lower. A soft limit that is already higher is left as it is.
///
/// Returns the soft limit before and after the call, or `None` on platforms other than Linux and
/// macOS, where this does nothing.
///
/// # Errors
///
/// Returns the OS error if the limit can't be read or set.
pub fn raise_fd_limit() -> io::Result<Option<RaisedFdLimit>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: `limit` is a valid `rlimit` to write to.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
            return Err(io::Error::last_os_error())
        }
        let from = limit.rlim_cur;

        let max = limit.rlim_max;
        // macOS rejects a soft limit above `kern.maxfilesperproc`, which the hard limit can exceed.
        #[cfg(target_os = "macos")]
        let max = max.min(max_files_per_proc()?);

        if max > from {
            limit.rlim_cur = max;
            // SAFETY: `limit` is a valid `rlimit` to read from.
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) } != 0 {
                return Err(io::Error::last_os_error())
            }
        }

        #[cfg_attr(
            target_pointer_width = "64",
            expect(clippy::useless_conversion, reason = "`rlim_t` is `u64` on 64-bit targets.")
        )]
        Ok(Some(RaisedFdLimit { from: from.into(), to: limit.rlim_cur.into() }))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    Ok(None)
}

/// Returns `kern.maxfilesperproc`, the highest soft file descriptor limit macOS accepts.
#[cfg(target_os = "macos")]
fn max_files_per_proc() -> io::Result<libc::rlim_t> {
    let mut name = [libc::CTL_KERN, libc::KERN_MAXFILESPERPROC];
    let mut max_files: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>();
    // SAFETY: `name` holds the two elements passed as its length, and `max_files` is a buffer of
    // `len` bytes for the integer this sysctl returns.
    let res = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            2,
            (&raw mut max_files).cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if res != 0 {
        return Err(io::Error::last_os_error())
    }
    libc::rlim_t::try_from(max_files).map_err(io::Error::other)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn raise_fd_limit_never_lowers_the_limit() {
        let raised = raise_fd_limit().unwrap().unwrap();
        assert!(raised.to >= raised.from);

        // The limit is at its maximum now, so another call leaves it there.
        assert_eq!(
            raise_fd_limit().unwrap(),
            Some(RaisedFdLimit { from: raised.to, to: raised.to })
        );
    }
}
