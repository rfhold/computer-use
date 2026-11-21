#![cfg(target_os = "linux")]

use std::{
    fs,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::Path,
    process::Stdio,
    time::Duration,
};

use computer_use_protocol::{
    RUNTIME_DIR_ENV, SOCKET_FILENAME,
    v1::{StatusRequest, backend_client::BackendClient},
};
use rustix::process::{Pid, Signal, kill_process};
use tempfile::{Builder, TempDir};
use tokio::{
    process::{Child, Command},
    time::{sleep, timeout},
};

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

fn runtime_dir() -> TempDir {
    Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .expect("create private runtime directory")
}

fn backend(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_computer-use-native"));
    command
        .env(RUNTIME_DIR_ENV, dir)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", dir.join("absent-bus").display()),
        )
        .env("XDG_CONFIG_DIRS", dir.join("xdg-system"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn start_backend(dir: &Path) -> Child {
    let socket = dir.join(SOCKET_FILENAME);
    let mut child = backend(dir).spawn().expect("spawn native backend");
    timeout(TEST_TIMEOUT, async {
        loop {
            assert!(child.try_wait().unwrap().is_none(), "backend exited early");
            if let Ok(metadata) = fs::symlink_metadata(&socket) {
                assert!(metadata.file_type().is_socket());
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("native backend did not bind its socket");
    assert_backend_responds(&socket).await;
    child
}

async fn assert_backend_responds(socket: &Path) {
    timeout(TEST_TIMEOUT, async {
        let endpoint = format!("unix://{}", socket.to_str().unwrap());
        let mut client = BackendClient::connect(endpoint).await.unwrap();
        let status = client.status(StatusRequest {}).await.unwrap().into_inner();
        assert_eq!(status.platform, "linux");
    })
    .await
    .expect("native backend did not answer gRPC over its socket");
}

async fn stop_backend(child: Child, signal: Signal) {
    let pid = Pid::from_raw(child.id().unwrap().try_into().unwrap()).unwrap();
    kill_process(pid, signal).unwrap();
    let output = timeout(TEST_TIMEOUT, child.wait_with_output())
        .await
        .expect("native backend did not exit after signal")
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .all(|line| line.starts_with("computer-use: could not register tray icon: ")),
        "{output:?}"
    );
}

async fn assert_bind_conflict(dir: &Path) {
    let output = timeout(TEST_TIMEOUT, backend(dir).output())
        .await
        .expect("native backend did not reject bind conflict")
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(SOCKET_FILENAME), "{stderr}");
    assert!(stderr.contains("refusing to replace"), "{stderr}");
}

#[tokio::test]
async fn second_backend_cannot_replace_live_socket_and_sigterm_cleans_up() {
    let dir = runtime_dir();
    let socket = dir.path().join(SOCKET_FILENAME);
    let child = start_backend(dir.path()).await;
    let original = fs::symlink_metadata(&socket).unwrap();

    assert_bind_conflict(dir.path()).await;
    let unchanged = fs::symlink_metadata(&socket).unwrap();
    assert_eq!(
        (unchanged.dev(), unchanged.ino()),
        (original.dev(), original.ino())
    );

    stop_backend(child, Signal::TERM).await;
    assert_eq!(
        fs::symlink_metadata(&socket).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[tokio::test]
async fn sigterm_cleans_up_even_with_an_idle_connection() {
    let dir = runtime_dir();
    let socket = dir.path().join(SOCKET_FILENAME);
    let child = start_backend(dir.path()).await;
    let _idle = UnixStream::connect(&socket).unwrap();
    // A later RPC proves the server accepted the idle connection first.
    assert_backend_responds(&socket).await;

    stop_backend(child, Signal::TERM).await;
    assert!(!socket.exists());
}

#[tokio::test]
async fn stale_socket_and_non_socket_are_not_replaced() {
    let dir = runtime_dir();
    let socket = dir.path().join(SOCKET_FILENAME);
    drop(UnixListener::bind(&socket).unwrap());
    let stale = fs::symlink_metadata(&socket).unwrap();
    assert_bind_conflict(dir.path()).await;
    let unchanged = fs::symlink_metadata(&socket).unwrap();
    assert!(unchanged.file_type().is_socket());
    assert_eq!(
        (unchanged.dev(), unchanged.ino()),
        (stale.dev(), stale.ino())
    );

    fs::remove_file(&socket).unwrap();
    fs::write(&socket, b"keep me").unwrap();
    assert_bind_conflict(dir.path()).await;
    assert_eq!(fs::read(&socket).unwrap(), b"keep me");
}

#[tokio::test]
async fn sigint_leaves_replacement_socket_alone() {
    let dir = runtime_dir();
    let socket = dir.path().join(SOCKET_FILENAME);
    let child = start_backend(dir.path()).await;
    fs::remove_file(&socket).unwrap();
    let _replacement = UnixListener::bind(&socket).unwrap();
    let original = fs::symlink_metadata(&socket).unwrap();
    stop_backend(child, Signal::INT).await;
    let unchanged = fs::symlink_metadata(&socket).unwrap();
    assert_eq!(
        (unchanged.dev(), unchanged.ino()),
        (original.dev(), original.ino())
    );
}
