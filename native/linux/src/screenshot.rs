use std::{env, io, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration};

use computer_use_protocol::{MAX_SCREENSHOT_BYTES, local_socket_path, v1::ScreenshotTarget};
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::{
    fs::{File, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt},
    process::Command,
    time::{Instant, sleep, timeout_at},
};
use tonic::Status;

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(8);
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const PNG_END: &[u8] = b"\x00\x00\x00\x00IEND\xae\x42\x60\x82";

#[derive(Clone, Copy)]
enum Desktop {
    Niri,
    Kde,
}

impl Desktop {
    fn detect() -> Result<Self, Status> {
        if env::var_os("NIRI_SOCKET").is_some_and(|socket| !socket.is_empty()) {
            return Ok(Self::Niri);
        }
        let kde = env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktops| {
            desktops
                .split(':')
                .any(|desktop| desktop.eq_ignore_ascii_case("KDE"))
        });
        if kde && env::var_os("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty()) {
            return Ok(Self::Kde);
        }
        Err(Status::failed_precondition(
            "Screenshots require Niri or a KDE Plasma Wayland session; start the backend from that session",
        ))
    }

    fn command(self, target: ScreenshotTarget, path: &Path) -> Command {
        let screen = target == ScreenshotTarget::FocusedScreen;
        match self {
            Self::Niri => {
                let mut command = Command::new("niri");
                command.args(["msg", "action"]);
                if screen {
                    command.args(["screenshot-screen", "--show-pointer", "false"]);
                } else {
                    command.arg("screenshot-window");
                }
                command.arg("--path").arg(path);
                command
            }
            Self::Kde => {
                let mut command = Command::new("spectacle");
                command
                    .args([
                        "--background",
                        "--new-instance",
                        "--nonotify",
                        if screen {
                            "--current"
                        } else {
                            "--activewindow"
                        },
                        "--output",
                    ])
                    .arg(path);
                command
            }
        }
    }
}

pub(crate) async fn capture(target: ScreenshotTarget) -> Result<Vec<u8>, Status> {
    let deadline = Instant::now() + CAPTURE_TIMEOUT;
    let desktop = Desktop::detect()?;
    let socket = local_socket_path()
        .map_err(|_| Status::failed_precondition("A private runtime directory is required"))?;
    let temporary = tempfile::Builder::new()
        .prefix("computer-use-screenshot-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(socket.parent().expect("socket path has a parent"))
        .map_err(|_| Status::internal("Could not create private screenshot directory"))?;
    let path = temporary.path().join("capture.png");
    let (program, failure) = match desktop {
        Desktop::Niri => (
            "niri",
            "Niri capture failed; check window or monitor focus and use a Niri version that supports --path",
        ),
        Desktop::Kde => (
            "spectacle",
            "Spectacle capture failed; check window or monitor focus and KWin screenshot permissions",
        ),
    };
    let mut command = desktop.command(target, &path);
    command.stdin(Stdio::null());
    run(command, program, failure, deadline).await?;
    let (png, mut file) = timeout_at(deadline, async {
        loop {
            if let Some(image) = read_png(&path).await? {
                return Ok::<_, Status>(image);
            }
            if matches!(desktop, Desktop::Kde) {
                return Err(Status::failed_precondition(
                    "Spectacle did not produce a complete PNG",
                ));
            }
            // Niri's IPC acknowledges the action before its encoding/writing thread finishes.
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| {
        Status::deadline_exceeded(
            "No complete screenshot PNG arrived; check window or monitor focus",
        )
    })??;

    if matches!(desktop, Desktop::Kde) {
        let input = timeout_at(deadline, async {
            file.rewind().await?;
            Ok::<_, io::Error>(file.into_std().await)
        })
        .await
        .map_err(|_| Status::deadline_exceeded("Preparing clipboard data took too long"))?
        .map_err(|_| Status::internal("Could not read screenshot for the clipboard"))?;
        let mut command = Command::new("wl-copy");
        command
            .args(["--type", "image/png"])
            .env("TMPDIR", temporary.path())
            .stdin(input);
        run(
            command,
            "wl-copy",
            "Could not replace the clipboard with the screenshot; check Wayland access for wl-copy",
            deadline,
        )
        .await?;
    }
    Ok(png)
}

async fn run(
    mut command: Command,
    program: &str,
    failure: &'static str,
    deadline: Instant,
) -> Result<(), Status> {
    let expired = || Status::deadline_exceeded(format!("{program} did not finish in time"));
    command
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
            return Err(Status::failed_precondition(format!(
                "Required executable {program} was not found in the backend's PATH"
            )));
        }
        Err(_) => return Err(Status::failed_precondition(failure)),
    };
    // Declared after `child` so cancellation signals the group before Tokio drops the leader.
    let mut group = ProcessGroup(child.id().and_then(|pid| Pid::from_raw(pid as i32)));
    match timeout_at(deadline, child.wait()).await {
        Ok(Ok(exit)) if exit.success() => {
            // wl-copy intentionally forks a clipboard owner on success.
            group.0 = None;
            Ok(())
        }
        Err(_) => {
            drop(group);
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(expired())
        }
        _ => Err(Status::failed_precondition(failure)),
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

async fn read_png(path: &Path) -> Result<Option<(Vec<u8>, File)>, Status> {
    let unreadable = || Status::internal("Could not read the screenshot output");
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .await
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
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
        return Ok(None);
    }
    // Read only the tail until the trusted helper has written its terminal chunk.
    let mut end = [0; PNG_END.len()];
    file.seek(io::SeekFrom::Start(size - PNG_END.len() as u64))
        .await
        .map_err(|_| unreadable())?;
    file.read_exact(&mut end).await.map_err(|_| unreadable())?;
    if end != PNG_END {
        return Ok(None);
    }

    file.rewind().await.map_err(|_| unreadable())?;
    let mut png = Vec::with_capacity(size as usize);
    (&mut file)
        .take(MAX_SCREENSHOT_BYTES as u64 + 1)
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
    Ok(Some((png, file)))
}

#[cfg(test)]
mod tests {
    use super::*;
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
            "fake",
            "fake failure",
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
            let process = run(helper(dir.path(), mode), "fake", "fake failure", deadline);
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
