//! Where the helper keeps its state, and the single-instance socket.

use std::{
    fs::File,
    io,
    os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, PermissionsExt},
        net::UnixListener,
    },
    path::{Path, PathBuf},
};

/// The home directory comes from the user database, not `$HOME`: `open --env`
/// could otherwise point the helper at someone else's trust file.
pub fn state_dir() -> io::Result<PathBuf> {
    // SAFETY: `getpwuid` returns null or a record valid until the next call;
    // this runs before any other thread looks users up.
    let home = unsafe {
        let user = libc::getpwuid(libc::getuid());
        if user.is_null() || (*user).pw_dir.is_null() {
            return Err(io::Error::other("this user has no home directory"));
        }
        std::ffi::CStr::from_ptr((*user).pw_dir).to_bytes().to_vec()
    };
    let home = PathBuf::from(std::ffi::OsString::from_vec(home));
    Ok(home.join("Library/Application Support/Ladder AI Helper"))
}

/// The listening socket and the lock that keeps this the only daemon. Keep
/// both for the life of the process.
pub struct Instance {
    pub listener: UnixListener,
    _lock: File,
}

/// `sockaddr_un.sun_path` on macOS, including the terminating NUL.
const SUN_PATH_LEN: usize = 104;

/// Fails with `AddrInUse` when another daemon already serves `path`.
pub fn prepare_socket(path: &Path) -> io::Result<Instance> {
    if path.as_os_str().len() >= SUN_PATH_LEN {
        return Err(io::Error::other(format!(
            "socket path is longer than {SUN_PATH_LEN} bytes: {}",
            path.display()
        )));
    }
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    // Two daemons starting together would both see a stale file and both bind;
    // the lock decides which one may touch it.
    let lock = File::create(path.with_extension("lock"))?;
    lock.try_lock().map_err(|_| {
        io::Error::new(
            io::ErrorKind::AddrInUse,
            "another helper is already running",
        )
    })?;
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(Instance {
        listener,
        _lock: lock,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ld-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn prepare_socket_replaces_stale_file_sets_0600_and_rejects_long_path() {
        let d = dir("stale");
        std::fs::create_dir_all(&d).unwrap();
        let path = d.join("s.sock");
        drop(UnixListener::bind(&path).unwrap()); // leaves a dead socket file
        let _instance = prepare_socket(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let long = d.join("x".repeat(120));
        let error = prepare_socket(&long).map(|_| ()).unwrap_err();
        assert!(error.to_string().contains("104"), "{error}");
    }

    #[test]
    fn second_server_on_a_live_socket_exits_instead_of_stealing_it() {
        let path = dir("live").join("s.sock");
        let first = prepare_socket(&path).unwrap();
        let error = prepare_socket(&path).map(|_| ()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());
        drop(first);
        assert!(prepare_socket(&path).is_ok());
    }
}
