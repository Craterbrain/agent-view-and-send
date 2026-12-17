//! Direct Linux chat and terminal children. Transfer descriptors to the
//! event loop. The pidfd identifies one process even after PID reuse.
use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::{ffi::OsStrExt, process::CommandExt};
use std::process::{Child, Command, Stdio};

fn invalid() -> io::Error {
    io::Error::from_raw_os_error(libc::EINVAL)
}

// argv, cwd and environment are byte strings. No shell, path expansion or
// UTF-8 conversion. The caller supplies the exact environment for each chat.
fn command(spec: &[u8]) -> io::Result<Command> {
    let mut fields = spec.split(|b| *b == 0);
    let cwd = fields.next().ok_or_else(invalid)?;
    let argc = std::str::from_utf8(fields.next().ok_or_else(invalid)?)
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .ok_or_else(invalid)?;
    let binary = fields
        .next()
        .filter(|b| !b.is_empty())
        .ok_or_else(invalid)?;
    let mut cmd = Command::new(OsStr::from_bytes(binary));
    for _ in 1..argc {
        cmd.arg(OsStr::from_bytes(fields.next().ok_or_else(invalid)?));
    }
    if !cwd.is_empty() {
        cmd.current_dir(OsStr::from_bytes(cwd));
    }
    cmd.env_clear();
    for field in fields {
        let i = field
            .iter()
            .position(|b| *b == b'=')
            .filter(|i| *i > 0)
            .ok_or_else(invalid)?;
        cmd.env(
            OsStr::from_bytes(&field[..i]),
            OsStr::from_bytes(&field[i + 1..]),
        );
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Like Python close_fds=True, including explicitly inheritable descriptors.
    // Only an async-signal-safe syscall is made between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(cmd)
}

fn watch(child: &mut Child) -> io::Result<OwnedFd> {
    let pid = child.id() as i32;
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) } as i32;
    if fd < 0 {
        let error = io::Error::last_os_error();
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn start(mut cmd: Command) -> io::Result<[i32; 4]> {
    let mut child = cmd.spawn()?;
    let watcher = watch(&mut child)?;
    let pid = child.id() as i32;
    // Both handles are guaranteed by Stdio::piped. Child's Drop does not
    // wait. The host must watch and reap the pidfd exactly once.
    Ok([
        pid,
        child.stdin.take().unwrap().into_raw_fd(),
        child.stdout.take().unwrap().into_raw_fd(),
        watcher.into_raw_fd(),
    ])
}

fn terminal(mut cmd: Command, size: &libc::winsize) -> io::Result<[i32; 3]> {
    let flags = libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_RDWR;
    // Open the matching slave atomically, without looking up a device path.
    let master = unsafe { libc::posix_openpt(flags | libc::O_NONBLOCK) };
    if master < 0 {
        return Err(io::Error::last_os_error());
    }
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    let fd = master.as_raw_fd();
    let slave = unsafe {
        if libc::grantpt(fd) < 0
            || libc::unlockpt(fd) < 0
            || libc::ioctl(fd, libc::TIOCSWINSZ, size) < 0
        {
            return Err(io::Error::last_os_error());
        }
        let peer = libc::ioctl(fd, libc::TIOCGPTPEER, flags);
        if peer < 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(peer)
    };
    cmd.stdin(slave.try_clone()?)
        .stdout(slave.try_clone()?)
        .stderr(slave);
    // Stdio is installed before pre_exec. Set up job control in the child
    // without a setsid wrapper or any allocation between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let watcher = watch(&mut child)?;
    Ok([
        child.id() as i32,
        master.into_raw_fd(),
        watcher.into_raw_fd(),
    ])
}

/// # Safety
/// Input is readable for len bytes, size points to a winsize. A non-null
/// output receives pid, owned PTY master and owned pidfd. Null validates only.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_terminal_v1(
    data: *const u8,
    len: usize,
    size: *const libc::winsize,
    out: *mut i32,
) -> i32 {
    if data.is_null() || size.is_null() || len > isize::MAX as usize {
        return libc::EINVAL;
    }
    let spec = unsafe { std::slice::from_raw_parts(data, len) };
    std::panic::catch_unwind(|| {
        let result = command(spec).and_then(|cmd| {
            if !out.is_null() {
                let handles = terminal(cmd, unsafe { &*size })?;
                unsafe { std::ptr::copy_nonoverlapping(handles.as_ptr(), out, 3) };
            }
            Ok(())
        });
        result
            .err()
            .map_or(0, |e| e.raw_os_error().unwrap_or(libc::EIO))
    })
    .unwrap_or(libc::EIO)
}

/// # Safety
/// The input is readable for len bytes. out must be null (validate only)
/// or writable for four ints. Successful launch transfers all three fds.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_launch_v1(data: *const u8, len: usize, out: *mut i32) -> i32 {
    if data.is_null() || len > isize::MAX as usize {
        return libc::EINVAL;
    }
    let spec = unsafe { std::slice::from_raw_parts(data, len) };
    std::panic::catch_unwind(|| {
        let result = command(spec).and_then(|cmd| {
            if !out.is_null() {
                let handles = start(cmd)?;
                unsafe { std::ptr::copy_nonoverlapping(handles.as_ptr(), out, 4) };
            }
            Ok(())
        });
        result
            .err()
            .map_or(0, |e| e.raw_os_error().unwrap_or(libc::EIO))
    })
    .unwrap_or(libc::EIO)
}

#[unsafe(no_mangle)]
pub extern "C" fn avs_stop_v1(fd: i32, force: bool) -> i32 {
    let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    if unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd,
            sig,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    } < 0
    {
        return io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
    }
    0
}

/// # Safety
/// code must point to a writable int. Call from the pidfd readiness handler.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_reap_v1(fd: i32, code: *mut i32) -> i32 {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        if unsafe {
            libc::waitid(
                libc::P_PIDFD,
                fd as _,
                &mut info,
                libc::WEXITED | libc::WNOHANG,
            )
        } == 0
        {
            break;
        }
        let err = io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if err != libc::EINTR {
            return err;
        }
    }
    if unsafe { info.si_pid() } == 0 {
        return libc::EAGAIN;
    }
    let status = unsafe { info.si_status() };
    unsafe {
        *code = if info.si_code == libc::CLD_EXITED {
            status
        } else {
            -status
        }
    };
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_incomplete_launch() {
        for spec in [
            b"".as_slice(),
            b"\x000\x00cmd",
            b"\x002\x00cmd",
            b"\x001\x00cmd\x00bad",
        ] {
            assert!(command(spec).is_err());
        }
    }
    #[test]
    fn preserves_boundaries() {
        let cmd = command(b"/tmp\x003\x00/bin/echo\x00\x00a b\x00X=a=b").unwrap();
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["", "a b"]);
        assert_eq!(cmd.get_envs().next().unwrap().1.unwrap(), "a=b");
    }
}
