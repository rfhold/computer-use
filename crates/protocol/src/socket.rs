use std::{
    env, fs, io,
    os::unix::{fs::MetadataExt, net::SocketAddr},
    path::PathBuf,
};

pub const RUNTIME_DIR_ENV: &str = "XDG_RUNTIME_DIR";
pub const SOCKET_FILENAME: &str = "computer-use.sock";

pub fn local_socket_path() -> io::Result<PathBuf> {
    let dir =
        PathBuf::from(env::var_os(RUNTIME_DIR_ENV).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "XDG_RUNTIME_DIR is not set")
        })?);
    if !dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "XDG_RUNTIME_DIR must be an absolute path",
        ));
    }

    // Strip trailing slashes and `.` so symlink_metadata checks the final entry itself.
    let dir: PathBuf = dir.components().collect();
    let metadata = fs::symlink_metadata(&dir).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("cannot inspect XDG_RUNTIME_DIR {}: {err}", dir.display()),
        )
    })?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o7777 != 0o700
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "XDG_RUNTIME_DIR {} must be a real directory (not a symlink) owned by the current user with mode 0700",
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
