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

/// Launch without a shell, with an explicit environment and no unrelated descriptors.
pub fn build(
    argv: &[std::ffi::OsString],
    cwd: Option<&std::path::Path>,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
) -> io::Result<Command> {
    let (binary, args) = argv
        .split_first()
        .filter(|(b, _)| !b.is_empty())
        .ok_or_else(invalid)?;
    let invalid_field = |s: &OsStr| s.as_bytes().contains(&0);
    if argv.iter().any(|s| invalid_field(s))
        || cwd.is_some_and(|p| invalid_field(p.as_os_str()))
        || env.iter().any(|(k, v)| {
            k.is_empty() || k.as_bytes().contains(&b'=') || invalid_field(k) || invalid_field(v)
        })
    {
        return Err(invalid());
    }
    let mut cmd = Command::new(binary);
    cmd.args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)));
    if let Some(dir) = cwd.filter(|p| !p.as_os_str().is_empty()) {
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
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

pub struct Spawned {
    pub pid: i32,
    pub stdin: OwnedFd,
    pub stdout: OwnedFd,
    pub pidfd: OwnedFd,
}

/// Start a provider with stdin and stdout pipes and a pidfd. Never retried: it may have executed.
pub fn spawn(cmd: Command) -> io::Result<Spawned> {
    let [pid, stdin, stdout, pidfd] = start(cmd)?;
    unsafe {
        Ok(Spawned {
            pid,
            stdin: OwnedFd::from_raw_fd(stdin),
            stdout: OwnedFd::from_raw_fd(stdout),
            pidfd: OwnedFd::from_raw_fd(pidfd),
        })
    }
}

/// Start a program on a new PTY as its session leader: (pid, nonblocking master, pidfd).
pub fn spawn_pty(cmd: Command, size: &libc::winsize) -> io::Result<(i32, OwnedFd, OwnedFd)> {
    let [pid, master, pidfd] = terminal(cmd, size)?;
    unsafe {
        Ok((
            pid,
            OwnedFd::from_raw_fd(master),
            OwnedFd::from_raw_fd(pidfd),
        ))
    }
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

/// Signal the process identified by its pidfd, even if the PID has been reused.
pub fn stop(pidfd: &OwnedFd, force: bool) -> io::Result<()> {
    let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    if unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            sig,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Return the exit code, negative terminating signal, or None while running.
pub fn reap(pidfd: &OwnedFd) -> io::Result<Option<i32>> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        if unsafe {
            libc::waitid(
                libc::P_PIDFD,
                pidfd.as_raw_fd() as _,
                &mut info,
                libc::WEXITED | libc::WNOHANG,
            )
        } == 0
        {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    if unsafe { info.si_pid() } == 0 {
        return Ok(None);
    }
    let status = unsafe { info.si_status() };
    Ok(Some(if info.si_code == libc::CLD_EXITED {
        status
    } else {
        -status
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_invalid_launch() {
        assert!(build(&[], None, &[]).is_err());
        let argv = ["cmd".into()];
        assert!(build(&argv, None, &[("a=b".into(), "".into())]).is_err());
        assert!(build(&argv, Some(std::path::Path::new("a\0b")), &[]).is_err());
        assert!(build(&["cmd".into(), "a\0b".into()], None, &[]).is_err());
    }
    #[test]
    fn preserves_boundaries() {
        let cmd = build(
            &["/bin/echo".into(), "".into(), "a b".into()],
            Some(std::path::Path::new("/tmp")),
            &[("X".into(), "a=b".into())],
        )
        .unwrap();
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["", "a b"]);
        assert_eq!(cmd.get_envs().next().unwrap().1.unwrap(), "a=b");
    }
}
