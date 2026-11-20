use std::{
    env, fs, io,
    os::unix::{fs::MetadataExt, net::SocketAddr},
    path::PathBuf,
};

pub const RUNTIME_DIR_ENV: &str = "XDG_RUNTIME_DIR";
pub const SOCKET_FILENAME: &str = "computer-use.sock";

pub fn local_socket_path() -> io::Result<PathBuf> {
    let dir = match env::var_os(RUNTIME_DIR_ENV) {
        Some(dir) => PathBuf::from(dir),
        None => default_runtime_dir()?,
    };
    if !dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "runtime directory (XDG_RUNTIME_DIR or system default) must be an absolute path",
        ));
    }

    // Strip trailing slashes and `.` so symlink_metadata checks the final entry itself.
    let dir: PathBuf = dir.components().collect();
    let metadata = fs::symlink_metadata(&dir).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("cannot inspect runtime directory {}: {err}", dir.display()),
        )
    })?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o7777 != 0o700
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "runtime directory {} (XDG_RUNTIME_DIR or system default) must be a real directory (not a symlink) owned by the current user with mode 0700",
                dir.display()
            ),
        ));
    }

    let socket = dir.join(SOCKET_FILENAME);
    SocketAddr::from_pathname(&socket).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("invalid Unix socket path {}: {err}", socket.display()),
        )
    })?;
    Ok(socket)
}

#[cfg(target_os = "macos")]
fn default_runtime_dir() -> io::Result<PathBuf> {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt, ptr};

    let unavailable = || {
        io::Error::new(
            io::ErrorKind::NotFound,
            "could not determine the macOS per-user temp directory",
        )
    };
    // SAFETY: A null buffer with length zero queries the required size.
    let size = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, ptr::null_mut(), 0) };
    if size < 2 {
        return Err(unavailable());
    }
    let mut bytes = vec![0u8; size];
    // SAFETY: The buffer can hold `size` bytes and remains live for this call.
    let written = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if !(2..=size).contains(&written) || bytes[written - 1] != 0 {
        return Err(unavailable());
    }
    bytes.truncate(written - 1);
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(target_os = "linux")]
fn default_runtime_dir() -> io::Result<PathBuf> {
    Ok(PathBuf::from("/run/user").join(rustix::process::geteuid().as_raw().to_string()))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn default_runtime_dir() -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "XDG_RUNTIME_DIR is not set",
    ))
}
