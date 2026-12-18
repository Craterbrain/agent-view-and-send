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

/// A nonblocking read into buf: the count, or a negative errno.
pub fn read(fd: i32, buf: &mut [u8]) -> isize {
    transfer(|| unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) })
}

/// Set the window size: (rows, cols, x pixels, y pixels).
pub fn resize(fd: i32, size: [u16; 4]) -> isize {
    let mut ws = libc::winsize {
        ws_row: size[0],
        ws_col: size[1],
        ws_xpixel: size[2],
        ws_ypixel: size[3],
    };
    transfer(|| unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &mut ws) as isize })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn errors_are_negative_errno() {
        let mut buf = [0; 8];
        assert_eq!(read(-1, &mut buf), -(libc::EBADF as isize));
        assert_eq!(resize(-1, [24, 80, 0, 0]), -(libc::EBADF as isize));
    }
}
