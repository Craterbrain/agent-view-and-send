//! Single nonblocking PTY operations on borrowed descriptors. The event loop
//! owns readiness and the descriptors. Negative results are Linux errno values.
fn transfer(mut op: impl FnMut() -> isize) -> isize {
    loop {
        let count = op();
        if count >= 0 {
            return count;
        }
        let err = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if err != libc::EINTR {
            return -(err as isize);
        }
    }
}

/// # Safety
/// dest is exclusively writable for len bytes during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_pty_read_v1(fd: i32, dest: *mut u8, len: usize) -> isize {
    transfer(|| unsafe { libc::read(fd, dest.cast(), len) })
}

/// # Safety
/// data is readable for len bytes. A short write consumes only that prefix.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_pty_write_v1(fd: i32, data: *const u8, len: usize) -> isize {
    transfer(|| unsafe { libc::write(fd, data.cast(), len) })
}

/// # Safety
/// size points to one initialized, writable winsize structure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_pty_size_v1(fd: i32, size: *mut libc::winsize, set: bool) -> isize {
    let op = if set {
        libc::TIOCSWINSZ
    } else {
        libc::TIOCGWINSZ
    };
    transfer(|| unsafe { libc::ioctl(fd, op, size) as isize })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn errors_are_negative_errno() {
        let mut buf = [0; 8];
        assert_eq!(
            unsafe { avs_pty_read_v1(-1, buf.as_mut_ptr(), 8) },
            -(libc::EBADF as isize)
        );
        assert_eq!(
            unsafe { avs_pty_write_v1(-1, buf.as_ptr(), 8) },
            -(libc::EBADF as isize)
        );
    }
}
