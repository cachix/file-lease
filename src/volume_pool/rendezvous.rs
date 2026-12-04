use super::{Pool, READY, helper};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io,
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
        net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(target_os = "macos")]
pub(super) fn runtime_root() -> io::Result<std::path::PathBuf> {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt, path::PathBuf};
    // Use the OS-selected per-user directory across different launchers,
    // including shells with a custom TMPDIR.
    let mut buffer = vec![0u8; libc::PATH_MAX as usize];
    let length = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if length <= 1 || length > buffer.len() {
        return Err(io::Error::other(
            "Cannot locate the private file lease pool directory",
        ));
    }
    buffer.truncate(length - 1);
    Ok(PathBuf::from(OsString::from_vec(buffer)).join("flp"))
}

pub(super) fn connect(executable: &Path, root: &Path, name: &str) -> io::Result<Arc<Pool>> {
    match DirBuilder::new().mode(0o700).create(root) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(root)?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::other(
            "File lease pool directory must be private and user-owned",
        ));
    }

    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(root.join("registry.lock"))?;
    let endpoint = root.join(name);
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(error) => return Err(error.into()),
        }
        let stream = match UnixStream::connect(&endpoint) {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                ) =>
            {
                match fs::symlink_metadata(&endpoint) {
                    Ok(metadata) if metadata.file_type().is_socket() => {
                        match fs::remove_file(&endpoint) {
                            Ok(()) => {}
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => return Err(error),
                        }
                    }
                    Ok(_) => return Err(error),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                let listener = UnixListener::bind(&endpoint)?;
                let pool = Pool::spawn(executable, Some((listener, &endpoint)));
                if pool.is_err() {
                    let _ = fs::remove_file(&endpoint);
                }
                return pool;
            }
            Err(error) => return Err(error),
        };
        lock.unlock()?;
        let mut stream = stream;
        helper::configure_channel(&stream)?;
        match helper::read_ready(&mut stream, READY, STARTUP_TIMEOUT) {
            Ok(()) => {
                return Ok(Arc::new(Pool {
                    control: Mutex::new(Some(stream)),
                    child: Mutex::new(None),
                    detached: AtomicBool::new(false),
                }));
            }
            // The final scope may have closed while we were connecting.
            Err(error)
                if error.kind() == io::ErrorKind::UnexpectedEof && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
}
