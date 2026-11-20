use std::{
    fs::{self, File},
    io,
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixListener as StdUnixListener,
    },
    path::{Path, PathBuf},
};

use rustix::fs::{Mode, OFlags, open};
use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;

pub(super) fn bind(socket: PathBuf) -> io::Result<(UnixListenerStream, SocketCleanup)> {
    // bind fails on any existing entry; do not attempt cleanup on that path.
    let listener = StdUnixListener::bind(&socket).map_err(|err| {
        let hint = if err.kind() == io::ErrorKind::AddrInUse {
            "; refusing to replace the existing path"
        } else {
            ""
        };
        socket_error("bind", &socket, err, hint)
    })?;
    let cleanup = SocketCleanup::new(socket)?;
    listener.set_nonblocking(true)?;
    let listener = UnixListener::from_std(listener)?;
    Ok((UnixListenerStream::new(listener), cleanup))
}

pub(super) struct SocketCleanup {
    path: PathBuf,
    // Keep the filesystem socket inode alive so its number cannot be reused.
    node: File,
}

impl SocketCleanup {
    fn new(path: PathBuf) -> io::Result<Self> {
        let node = File::from(
            open(
                &path,
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|err| socket_error("open", &path, err.into(), ""))?,
        );
        if !node.metadata()?.file_type().is_socket() {
            return Err(io::Error::other(format!(
                "bound Unix socket path {} no longer contains a socket",
                path.display()
            )));
        }
        Ok(Self { path, node })
    }

    fn remove_own_socket(&self) -> io::Result<()> {
        let own = self.node.metadata()?;
        let current = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        if (current.dev(), current.ino()) == (own.dev(), own.ino()) {
            fs::remove_file(&self.path)?;
        }
        Ok(())
    }
}

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        if let Err(err) = self.remove_own_socket() {
            eprintln!("{}", socket_error("remove", &self.path, err, ""));
        }
    }
}

fn socket_error(action: &str, path: &Path, err: io::Error, hint: &str) -> io::Error {
    io::Error::new(
        err.kind(),
        format!(
            "cannot {action} Unix socket {}: {err}{hint}",
            path.display()
        ),
    )
}
