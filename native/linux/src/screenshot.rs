pub(crate) mod spectacle;

use std::{
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
};

use computer_use_protocol::{MAX_SCREENSHOT_BYTES, local_socket_path};
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::{
    fs::OpenOptions,
    io::{AsyncReadExt, AsyncSeekExt},
    process::Command,
    time::{Instant, timeout_at},
};
use tonic::Status;

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const PNG_END: &[u8] = b"\x00\x00\x00\x00IEND\xae\x42\x60\x82";

fn runtime_dir() -> Result<PathBuf, Status> {
    let socket = local_socket_path()
        .map_err(|_| Status::failed_precondition("A private runtime directory is required"))?;
    Ok(socket
        .parent()
        .expect("socket path has a parent")
        .to_owned())
}

async fn capture_file(
    runtime: &Path,
    command: impl FnOnce(&Path) -> Command,
    deadline: Instant,
) -> Result<Vec<u8>, Status> {
    let temporary = tempfile::Builder::new()
        .prefix("computer-use-screenshot-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(runtime)
        .map_err(|_| Status::internal("Could not create private screenshot directory"))?;
    let path = temporary.path().join("capture.png");
    run(command(&path), deadline).await?;
    timeout_at(deadline, read_png(&path)).await.map_err(|_| {
        Status::deadline_exceeded(
            "No complete screenshot PNG arrived; check window or monitor focus",
        )
    })?
}

async fn run(mut command: Command, deadline: Instant) -> Result<(), Status> {
    let expired = || Status::deadline_exceeded("spectacle did not finish in time");
    let failed = || {
        Status::failed_precondition(
            "Spectacle capture failed; check window or monitor focus and KWin screenshot permissions",
        )
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    if Instant::now() >= deadline {
        return Err(expired());
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Status::failed_precondition(
                "Required executable spectacle was not found in the backend's PATH",
            ));
        }
        Err(_) => return Err(failed()),
    };
    // Declared after `child` so cancellation signals the group before Tokio drops the leader.
    let mut group = ProcessGroup(child.id().and_then(|pid| Pid::from_raw(pid as i32)));
    match timeout_at(deadline, child.wait()).await {
        Ok(Ok(exit)) if exit.success() => {
            group.0 = None;
            Ok(())
        }
        Err(_) => {
            drop(group);
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(expired())
        }
        _ => Err(failed()),
    }
}

struct ProcessGroup(Option<Pid>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

async fn read_png(path: &Path) -> Result<Vec<u8>, Status> {
    let unreadable = || Status::internal("Could not read the screenshot output");
    let incomplete = || Status::failed_precondition("Spectacle did not produce a complete PNG");
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .await
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(incomplete()),
        Err(_) => return Err(unreadable()),
    };
    let metadata = file.metadata().await.map_err(|_| unreadable())?;
    if !metadata.is_file() {
        return Err(unreadable());
    }
    let size = metadata.len();
    let oversized = || {
        Status::resource_exhausted(format!(
            "Screenshot PNG exceeds the {} MiB limit",
            MAX_SCREENSHOT_BYTES / (1024 * 1024)
        ))
    };
    if size > MAX_SCREENSHOT_BYTES as u64 {
        return Err(oversized());
    }
    if size < (PNG_SIGNATURE.len() + PNG_END.len()) as u64 {
        return Err(incomplete());
    }
    let mut end = [0; PNG_END.len()];
    file.seek(io::SeekFrom::Start(size - PNG_END.len() as u64))
        .await
        .map_err(|_| unreadable())?;
    file.read_exact(&mut end).await.map_err(|_| unreadable())?;
    if end != PNG_END {
        return Err(incomplete());
    }

    file.rewind().await.map_err(|_| unreadable())?;
    let mut png = Vec::with_capacity(size as usize);
    file.take(MAX_SCREENSHOT_BYTES as u64 + 1)
        .read_to_end(&mut png)
        .await
        .map_err(|_| unreadable())?;
    if png.len() > MAX_SCREENSHOT_BYTES {
        return Err(oversized());
    }
    if !png.starts_with(PNG_SIGNATURE) || !png.ends_with(PNG_END) {
        return Err(Status::failed_precondition(
            "Screenshot output was not a complete PNG",
        ));
    }
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::sleep;
    use tonic::Code;

    fn helper(dir: &Path, mode: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                r#"
                    (/bin/sleep 0.5; : > "$2") &
                    echo "$$" > "$1"
                    case "$3" in
                        wait) wait ;;
                        fail) exit 1 ;;
                    esac
                "#,
                "fake-helper",
            ])
            .arg(dir.join("leader"))
            .arg(dir.join("descendant"))
            .arg(mode);
        command
    }

    #[tokio::test]
    async fn timed_out_helper_group_is_killed_and_leader_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let status = run(
            helper(dir.path(), "wait"),
            Instant::now() + Duration::from_millis(250),
        )
        .await
        .unwrap_err();
        assert_eq!(status.code(), Code::DeadlineExceeded);
        let pid = std::fs::read_to_string(dir.path().join("leader")).unwrap();
        assert!(!Path::new("/proc").join(pid.trim()).exists());
        sleep(Duration::from_millis(500)).await;
        assert!(!dir.path().join("descendant").exists());
    }

    #[tokio::test]
    async fn helper_groups_follow_failure_cancellation_and_success() {
        for mode in ["fail", "wait", "success", "expired"] {
            let dir = tempfile::tempdir().unwrap();
            let deadline = if mode == "expired" {
                Instant::now()
            } else {
                Instant::now() + Duration::from_secs(3)
            };
            let process = run(helper(dir.path(), mode), deadline);
            if mode == "wait" {
                tokio::select! {
                    result = process => panic!("helper stopped before cancellation: {result:?}"),
                    _ = async {
                        while !dir.path().join("leader").exists() {
                            sleep(Duration::from_millis(5)).await;
                        }
                    } => {}
                }
            } else {
                let result = process.await.map_err(|status| status.code());
                assert_eq!(
                    result,
                    match mode {
                        "success" => Ok(()),
                        "expired" => Err(Code::DeadlineExceeded),
                        _ => Err(Code::FailedPrecondition),
                    }
                );
            }
            if mode == "expired" {
                assert!(!dir.path().join("leader").exists());
            }
            sleep(Duration::from_millis(650)).await;
            assert_eq!(
                dir.path().join("descendant").exists(),
                mode == "success",
                "{mode}"
            );
        }
    }
}
