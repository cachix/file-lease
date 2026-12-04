//! Process lifecycle shared by the lease helper and volume manager.

use std::{
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

pub(crate) fn close_on_exec(fd: RawFd) -> io::Result<()> {
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Adopt an inherited descriptor and prevent it from reaching subprocesses.
///
/// # Safety
/// If `fd` is open and above stdio, the caller must exclusively own it and
/// relinquish ownership on success. Invalid descriptors are rejected before
/// constructing an owned handle.
pub(crate) unsafe fn take_inherited(fd: RawFd) -> io::Result<OwnedFd> {
    if fd < 3 {
        return Err(io::Error::other("Invalid inherited helper descriptor"));
    }
    close_on_exec(fd)?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

// Descriptors inherited through exec must not collide with child stdio setup.
pub(crate) fn above_stdio<T: Into<OwnedFd> + From<OwnedFd>>(descriptor: T) -> io::Result<T> {
    let descriptor = descriptor.into();
    if descriptor.as_raw_fd() >= 3 {
        return Ok(descriptor.into());
    }
    let duplicate = unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if duplicate < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(duplicate) }.into())
}

/// Keep inherited descriptors alive through spawn, then close the parent's
/// copies before waiting for the version handshake or EOF. Callers relocate
/// inherited descriptors above stdio before passing them here.
pub(crate) fn spawn(
    command: &mut Command,
    inherited: Vec<OwnedFd>,
    stream: &mut UnixStream,
    expected: &[u8; 4],
) -> io::Result<Child> {
    configure_channel(stream)?;
    spawn_with_timeout(
        command,
        inherited,
        stream,
        expected,
        Duration::from_secs(10),
    )
}

pub(crate) fn configure_channel(stream: &UnixStream) -> io::Result<()> {
    // Operations on macOS can wait for RAM-disk setup and recovery.
    let timeout = Duration::from_secs(if cfg!(target_os = "macos") { 150 } else { 10 });
    stream.set_write_timeout(Some(timeout))?;
    stream.set_read_timeout(Some(timeout))
}

pub(crate) fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    )
}

pub(crate) fn kill_and_reap(mut child: Child) {
    let _ = child.kill();
    reap_when_exited(child);
}

pub(crate) fn wait_for_cleanup(mut child: Child) {
    let timeout = Duration::from_secs(if cfg!(target_os = "macos") { 60 } else { 2 });
    let deadline = Instant::now() + timeout;
    while let Ok(None) = child.try_wait() {
        if Instant::now() >= deadline {
            kill_and_reap(child);
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn spawn_with_timeout(
    command: &mut Command,
    inherited: Vec<OwnedFd>,
    stream: &mut UnixStream,
    expected: &[u8; 4],
    timeout: Duration,
) -> io::Result<Child> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let descriptors: Vec<_> = inherited.iter().map(AsRawFd::as_raw_fd).collect();
    unsafe {
        command.pre_exec(move || {
            for fd in &descriptors {
                if libc::fcntl(*fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    #[cfg(test)]
    command
        .args(["--exact", "tests::keeper_entry", "--nocapture"])
        .stderr(Stdio::inherit());
    let child = command.spawn()?;
    drop(inherited);
    if let Err(error) = read_ready(stream, expected, timeout) {
        kill_and_reap(child);
        return Err(error);
    }
    Ok(child)
}

/// Identifies the build on both sides of a handshake. The wire protocol and
/// recovery format are internal, so only an identical build is compatible.
const BUILD: &str = concat!("file-lease ", env!("CARGO_PKG_VERSION"));

/// Announce readiness: the protocol tag, then this build's identity.
pub(crate) fn write_ready(stream: &mut impl Write, tag: &[u8; 4]) -> io::Result<()> {
    let mut ready = tag.to_vec();
    ready.push(BUILD.len() as u8);
    ready.extend_from_slice(BUILD.as_bytes());
    stream.write_all(&ready)
}

pub(crate) fn read_ready(
    stream: &mut UnixStream,
    expected: &[u8; 4],
    timeout: Duration,
) -> io::Result<()> {
    let previous_timeout = stream.read_timeout()?;
    let deadline = Instant::now() + timeout;
    let handshake = (|| {
        // Check the tag before reading further: older helpers send only a tag.
        let mut tag = [0; 4];
        read_until(stream, &mut tag, deadline)?;
        if &tag != expected {
            return Err(incompatible(&String::from_utf8_lossy(&tag)));
        }
        let mut length = [0];
        read_until(stream, &mut length, deadline)?;
        let mut build = vec![0; length[0].into()];
        read_until(stream, &mut build, deadline)?;
        if build != BUILD.as_bytes() {
            return Err(incompatible(&String::from_utf8_lossy(&build)));
        }
        Ok(())
    })();
    // Startup's timeout must not change subsequent allocation or cleanup IO.
    let restored = set_read_timeout(stream, previous_timeout);
    handshake.and(restored)
}

/// macOS rejects socket options with EINVAL once the peer has closed. Reads
/// on such a socket return immediately, so no timeout is needed to bound them.
fn set_read_timeout(stream: &UnixStream, timeout: Option<Duration>) -> io::Result<()> {
    match stream.set_read_timeout(timeout) {
        Err(error) if cfg!(target_os = "macos") && error.raw_os_error() == Some(libc::EINVAL) => {
            Ok(())
        }
        result => result,
    }
}

fn incompatible(found: &str) -> io::Error {
    crate::error::tagged(
        crate::error::ErrorKind::Helper,
        format!("Incompatible file lease helper: expected {BUILD}, found {found:?}"),
    )
}

fn read_until(stream: &mut UnixStream, buffer: &mut [u8], deadline: Instant) -> io::Result<()> {
    let mut received = 0;
    while received < buffer.len() {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(startup_timeout)?;
        set_read_timeout(stream, Some(remaining))?;
        match stream.read(&mut buffer[received..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "File lease keeper exited before readiness",
                ));
            }
            Ok(count) => received += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(startup_timeout());
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn startup_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "File lease keeper startup timed out",
    )
}

pub(crate) fn disable_core_dumps() -> io::Result<()> {
    let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut limit) } < 0 {
        return Err(io::Error::last_os_error());
    }
    limit.rlim_cur = 0;
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &limit) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn reap_when_exited(child: Child) {
    use std::sync::{OnceLock, mpsc};
    static REAPER: OnceLock<mpsc::Sender<Child>> = OnceLock::new();
    let sender = REAPER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<Child>();
        std::thread::spawn(move || {
            let mut children = Vec::new();
            loop {
                match receiver.recv_timeout(std::time::Duration::from_millis(100)) {
                    Ok(child) => children.push(child),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
                children.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
            }
        });
        sender
    });
    let _ = sender.send(child);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::fd::IntoRawFd, time::Duration};

    #[test]
    fn silent_helper_startup_times_out_without_waiting_for_its_exit() {
        let (mut stream, remote) = UnixStream::pair().unwrap();
        // Bound the final read before the helper can exit: macOS rejects
        // socket options once the peer has closed.
        let original = Some(Duration::from_secs(2));
        stream.set_read_timeout(original).unwrap();
        let remote = above_stdio(remote).unwrap();
        let start = Instant::now();
        let error = spawn_with_timeout(
            Command::new("sh").args(["-c", "exec sleep 60"]),
            vec![remote.into()],
            &mut stream,
            b"TEST",
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(stream.read_timeout().unwrap(), original);
        // The killed helper must close its inherited channel as it exits.
        assert_eq!(
            stream.read_exact(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn closed_peers_accept_timeouts_and_report_eof() {
        let (mut stream, peer) = UnixStream::pair().unwrap();
        drop(peer);
        set_read_timeout(&stream, Some(Duration::from_secs(2))).unwrap();
        set_read_timeout(&stream, None).unwrap();
        assert_eq!(
            read_ready(&mut stream, b"TEST", Duration::from_secs(2))
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn partial_readiness_times_out_and_restores_the_socket_timeout() {
        let (mut stream, mut peer) = UnixStream::pair().unwrap();
        let original = Some(Duration::from_secs(2));
        stream.set_read_timeout(original).unwrap();
        peer.write_all(b"T").unwrap();
        let error = read_ready(&mut stream, b"TEST", Duration::from_millis(50)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(stream.read_timeout().unwrap(), original);
    }

    #[test]
    fn successful_readiness_restores_the_socket_timeout() {
        let (mut stream, mut peer) = UnixStream::pair().unwrap();
        write_ready(&mut peer, b"TEST").unwrap();
        peer.write_all(b"next").unwrap();
        read_ready(&mut stream, b"TEST", Duration::from_secs(2)).unwrap();
        assert_eq!(stream.read_timeout().unwrap(), None);
        let mut next = [0; 4];
        stream.read_exact(&mut next).unwrap();
        assert_eq!(&next, b"next");
    }

    #[test]
    fn other_protocols_and_builds_are_incompatible() {
        let mut other_build = b"TEST".to_vec();
        other_build.push(16);
        other_build.extend_from_slice(b"file-lease 0.0.0");
        // An older helper sends only its tag and then waits for requests.
        for ready in [&b"OLD!"[..], &other_build] {
            let (mut stream, mut peer) = UnixStream::pair().unwrap();
            peer.write_all(ready).unwrap();
            let error = read_ready(&mut stream, b"TEST", Duration::from_secs(2)).unwrap_err();
            assert_eq!(
                crate::Error::from_io(error, crate::ErrorKind::Io).kind(),
                crate::ErrorKind::Helper
            );
        }
    }

    #[test]
    fn inherited_channels_restore_close_on_exec_and_transfer_ownership() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let fd = stream.into_raw_fd();
        // Model a descriptor whose close-on-exec flag was cleared for startup.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }, 0);
        let mut inherited = UnixStream::from(unsafe { take_inherited(fd) }.unwrap());
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(flags >= 0);
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
        peer.write_all(b"owned").unwrap();
        let mut bytes = [0; 5];
        inherited.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"owned");
        drop(inherited);
        assert_eq!(peer.read(&mut bytes).unwrap(), 0);
    }

    #[test]
    fn invalid_inherited_descriptors_are_rejected() {
        for fd in [-1, 0, 1, 2, i32::MAX] {
            assert!(unsafe { take_inherited(fd) }.is_err());
        }
    }

    #[test]
    fn helper_exit_before_handshake_reports_eof() {
        let (mut stream, remote) = UnixStream::pair().unwrap();
        // A leaked parent copy would keep the socket open after the helper
        // exits. Bound the read so that regression fails instead of hanging.
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let remote = above_stdio(remote).unwrap();
        let error = spawn(
            &mut Command::new("true"),
            vec![remote.into()],
            &mut stream,
            b"TEST",
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }
}
