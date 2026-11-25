use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};

use computer_use_protocol::v1::ScreenshotTarget;
use rustix::fs::{Access, access};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::OwnedSemaphorePermit,
    time::{Instant, timeout_at},
};
use tokio_stream::StreamExt;
use tonic::Status;
use zbus::{
    Address, Connection, MatchRule, Message, MessageStream, Proxy, connection::Builder,
    fdo::DBusProxy, message::Type, names::OwnedUniqueName,
};

use super::{ProcessGroup, capture_file, runtime_dir};

const SCREENSHOT_SERVICE: &str = "org.kde.KWin.ScreenShot2";
const SCREENSHOT_PATH: &str = "/org/kde/KWin/ScreenShot2";
const BUS_DRIVER: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const MIN_KWIN_API: u32 = 2;
const MAX_VERSION_OUTPUT: u64 = 128;
const MAX_DIMENSION: u32 = 16_384;
const MAX_PIXELS: u64 = 32 * 1024 * 1024;
const MAX_DECODE_BYTES: usize = 128 * 1024 * 1024;

pub(crate) struct Spectacle {
    path: PathBuf,
    watch: KwinWatch,
    owner: OwnedUniqueName,
}

struct KwinWatch {
    address: String,
    bus: Connection,
    messages: MessageStream,
    rule: MatchRule<'static>,
}

impl KwinWatch {
    async fn start() -> zbus::Result<Self> {
        let address = Address::session()?;
        let bus = Builder::address(address.clone())?.build().await?;
        let messages = MessageStream::from(&bus);
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(BUS_DRIVER)?
            .interface(BUS_DRIVER)?
            .path(BUS_PATH)?
            .member("NameOwnerChanged")?
            .arg(0, SCREENSHOT_SERVICE)?
            .build();
        DBusProxy::new(&bus)
            .await?
            .add_match_rule(rule.clone())
            .await?;
        Ok(Self {
            address: address.set_guid(bus.server_guid().clone())?.to_string(),
            bus,
            messages,
            rule,
        })
    }

    async fn next(&mut self) -> Result<Message, Status> {
        let message = self
            .messages
            .next()
            .await
            .and_then(Result::ok)
            .ok_or_else(watcher_lost)?;
        let driver = message
            .header()
            .sender()
            .is_some_and(|name| name.as_str() == BUS_DRIVER);
        if driver && self.rule.matches(&message).map_err(|_| watcher_lost())? {
            return Err(owner_changed());
        }
        Ok(message)
    }

    async fn until_changed(&mut self) -> Status {
        loop {
            if let Err(status) = self.next().await {
                return status;
            }
        }
    }

    async fn owner(&mut self) -> Result<OwnedUniqueName, Status> {
        let request = Message::method_call(BUS_PATH, "GetNameOwner")
            .and_then(|builder| builder.destination(BUS_DRIVER)?.interface(BUS_DRIVER))
            .and_then(|builder| builder.build(&SCREENSHOT_SERVICE))
            .map_err(|_| watcher_lost())?;
        let serial = request.primary_header().serial_num();
        self.bus.send(&request).await.map_err(|_| watcher_lost())?;
        // The reply is a bus barrier on the same stream as NameOwnerChanged.
        // Every preceding transition, including loss and reacquisition, wins.
        loop {
            let message = self.next().await?;
            let header = message.header();
            if header.reply_serial() == Some(serial)
                && header
                    .sender()
                    .is_some_and(|name| name.as_str() == BUS_DRIVER)
            {
                return match message.message_type() {
                    Type::MethodReturn if !self.bus.is_closed() => {
                        message.body().deserialize().map_err(|_| watcher_lost())
                    }
                    Type::Error => Err(owner_changed()),
                    _ => Err(watcher_lost()),
                };
            }
        }
    }
}

fn owner_changed() -> Status {
    Status::unavailable("KWin screenshot service ownership changed")
}

fn watcher_lost() -> Status {
    Status::unavailable("KWin screenshot service ownership watcher was lost")
}

struct PrivateConfig(tempfile::TempDir);

impl PrivateConfig {
    fn new(runtime: &Path) -> std::io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("computer-use-spectacle-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(runtime)?;
        fs::write(
            dir.path().join("spectaclerc"),
            "[General]\nclipboardGroup=PostScreenshotDoNothing\n",
        )?;
        Ok(Self(dir))
    }

    fn apply(&self, command: &mut Command) {
        let path = self.0.path();
        // Keep both user settings and the system KConfig cascade out of this instance.
        command
            .env("XDG_CONFIG_HOME", path)
            .env("XDG_CONFIG_DIRS", path)
            .env("KDE_SKIP_KDERC", "1")
            .env("TMPDIR", path);
    }
}

pub(crate) fn session_candidate() -> bool {
    env::var_os("NIRI_SOCKET").is_none_or(|socket| socket.is_empty())
        && env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktops| {
            desktops
                .split(':')
                .any(|desktop| desktop.eq_ignore_ascii_case("KDE"))
        })
        && env::var_os("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty())
        && env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind == "wayland")
        && env::var_os("WAYLAND_SOCKET").is_none()
}

fn command(program: &Path, target: ScreenshotTarget, path: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .args([
            "--background",
            "--new-instance",
            "--nonotify",
            if target == ScreenshotTarget::FocusedScreen {
                "--current"
            } else {
                "--activewindow"
            },
            "--output",
        ])
        .arg(path);
    command
}

impl Spectacle {
    pub(crate) async fn probe(peer_pid: u32, deadline: Instant) -> Option<Self> {
        timeout_at(deadline, async {
            let path = executable(&env::var_os("PATH")?)?;
            let mut watch = KwinWatch::start().await.ok()?;
            let owner = watch.owner().await.ok()?;
            let bus = watch.bus.clone();
            let check = async {
                let version = kwin_version(&bus, &owner, peer_pid).await?;
                Self::check(&path, version, &runtime_dir().ok()?).await
            };
            tokio::select! {
                biased;
                _ = watch.until_changed() => return None,
                checked = check => checked?,
            }
            if watch.owner().await.ok()? != owner {
                return None;
            }
            Some(Self { path, watch, owner })
        })
        .await
        .ok()
        .flatten()
    }

    async fn check(path: &Path, kwin_api: u32, runtime: &Path) -> Option<()> {
        // Below API v2, Spectacle's --current opens an interactive picker.
        if kwin_api < MIN_KWIN_API {
            return None;
        }
        let config = PrivateConfig::new(runtime).ok()?;
        if !supported_version(&read_version(path, &config).await?) {
            return None;
        }
        Some(())
    }

    pub(crate) async fn capture(
        mut self,
        target: ScreenshotTarget,
        deadline: Instant,
        permit: Arc<OwnedSemaphorePermit>,
    ) -> Result<(Vec<u8>, u32, u32), Status> {
        let runtime = runtime_dir()?;
        let bus_address = self.watch.address.clone();
        let image = tokio::select! {
            biased;
            error = self.watch.until_changed() => return Err(error),
            result = Self::capture_at(&self.path, &runtime, &bus_address, target, deadline, permit) => result?,
        };
        if timeout_at(deadline, self.watch.owner())
            .await
            .map_err(|_| Status::deadline_exceeded("KWin ownership verification took too long"))??
            != self.owner
        {
            return Err(owner_changed());
        }
        Ok(image)
    }

    async fn capture_at(
        program: &Path,
        runtime: &Path,
        bus_address: &str,
        target: ScreenshotTarget,
        deadline: Instant,
        permit: Arc<OwnedSemaphorePermit>,
    ) -> Result<(Vec<u8>, u32, u32), Status> {
        let config = PrivateConfig::new(runtime)
            .map_err(|_| Status::internal("Could not isolate Spectacle configuration"))?;
        let png = capture_file(
            runtime,
            |path| {
                let mut command = command(program, target, path);
                config.apply(&mut command);
                command
                    .env("DBUS_SESSION_BUS_ADDRESS", bus_address)
                    .env("QT_QPA_PLATFORM", "wayland")
                    .env_remove("SPECTACLE_IMAGE_PLATFORM");
                command
            },
            deadline,
        )
        .await?;
        timeout_at(
            deadline,
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let (width, height) = dimensions(&png)?;
                Ok((png, width, height))
            }),
        )
        .await
        .map_err(|_| Status::deadline_exceeded("Spectacle PNG validation took too long"))?
        .map_err(|_| Status::internal("Could not validate the Spectacle PNG"))?
    }
}

fn executable(path: &std::ffi::OsStr) -> Option<PathBuf> {
    env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("spectacle"))
        .find(|file| file.is_file() && access(file, Access::EXEC_OK).is_ok())
}

async fn kwin_version(bus: &Connection, owner: &OwnedUniqueName, peer_pid: u32) -> Option<u32> {
    let dbus = DBusProxy::new(bus).await.ok()?;
    let owner_pid = dbus
        .get_connection_unix_process_id(owner.as_ref().into())
        .await
        .ok()?;
    if owner_pid != peer_pid {
        // kwin_wayland_wrapper creates the listen socket and starts KWin directly.
        let wrapper = dbus
            .get_name_owner("org.kde.KWinWrapper".try_into().ok()?)
            .await
            .ok()?;
        if dbus
            .get_connection_unix_process_id(wrapper.as_ref().into())
            .await
            .ok()?
            != peer_pid
            || parent_pid(owner_pid).await? != peer_pid
        {
            return None;
        }
    }
    Proxy::new(bus, owner.as_ref(), SCREENSHOT_PATH, SCREENSHOT_SERVICE)
        .await
        .ok()?
        .get_property("Version")
        .await
        .ok()
}

async fn parent_pid(pid: u32) -> Option<u32> {
    tokio::fs::read_to_string(format!("/proc/{pid}/status"))
        .await
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))?
        .trim()
        .parse()
        .ok()
}

async fn read_version(path: &Path, config: &PrivateConfig) -> Option<Vec<u8>> {
    let mut command = Command::new(path);
    config.apply(&mut command);
    let mut child = command
        .arg("--version")
        .env("LC_ALL", "C")
        .env("QT_QPA_PLATFORM", "offscreen")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let _group = ProcessGroup(
        child
            .id()
            .and_then(|pid| rustix::process::Pid::from_raw(pid as i32)),
    );
    let mut version = Vec::new();
    child
        .stdout
        .take()?
        .take(MAX_VERSION_OUTPUT + 1)
        .read_to_end(&mut version)
        .await
        .ok()?;
    if version.len() as u64 > MAX_VERSION_OUTPUT || !child.wait().await.ok()?.success() {
        return None;
    }
    Some(version)
}

fn supported_version(output: &[u8]) -> bool {
    let Ok(output) = std::str::from_utf8(output) else {
        return false;
    };
    let Some((app, version)) = output.trim().split_once(' ') else {
        return false;
    };
    let mut fields = version.split('.');
    let number = |s: &str| s.parse::<u32>().ok();
    // These releases use ScreenShot2 and pass the CLI mode directly to the KWin backend.
    app.eq_ignore_ascii_case("spectacle")
        && matches!(
            (
                fields.next().and_then(number),
                fields.next().and_then(number)
            ),
            (Some(24), Some(2 | 5 | 8 | 12)) | (Some(6), Some(3..=8))
        )
        && fields.next().and_then(number).is_some()
        && fields.next().is_none()
}

fn dimensions(png: &[u8]) -> Result<(u32, u32), Status> {
    let invalid = || Status::failed_precondition("Spectacle output was not a valid still PNG");
    let too_large =
        || Status::resource_exhausted("Spectacle image exceeds the decoded image limit");
    let decode_error = |error| match error {
        png::DecodingError::LimitsExceeded => too_large(),
        _ => invalid(),
    };
    let mut input = std::io::Cursor::new(png);
    let mut decoder = png::Decoder::new_with_limits(
        &mut input,
        png::Limits {
            bytes: MAX_DECODE_BYTES,
        },
    );
    decoder.ignore_checksums(false);
    let mut reader = decoder.read_info().map_err(decode_error)?;
    let (width, height) = reader.info().size();
    if width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
        || reader
            .output_buffer_size()
            .is_none_or(|bytes| bytes > MAX_DECODE_BYTES)
    {
        return Err(too_large());
    }
    if reader.info().animation_control.is_some() {
        return Err(invalid());
    }
    while reader.next_row().map_err(decode_error)?.is_some() {}
    reader.finish().map_err(decode_error)?;
    drop(reader);
    if input.position() != png.len() as u64 {
        return Err(invalid());
    }
    Ok((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, time::Duration};
    use tokio::sync::Semaphore;
    use tonic::Code;

    fn fake(dir: &Path, script: &str) -> PathBuf {
        let path = dir.join("spectacle");
        fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn png() -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 3, 2);
        encoder.set_color(png::ColorType::Rgba);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[128; 24]).unwrap();
        writer.finish().unwrap();
        bytes
    }

    #[tokio::test]
    async fn capability_requires_a_supported_kwin_api_and_spectacle_executable() {
        let dir = tempfile::tempdir().unwrap();
        let path = fake(
            dir.path(),
            r#"
            [ $# -eq 1 ] && [ "$1" = --version ] && [ "$QT_QPA_PLATFORM" = offscreen ] || exit 1
            printf 'spectacle 6.3.6\n'
            "#,
        );
        assert_eq!(executable(dir.path().as_os_str()), Some(path.clone()));
        assert!(Spectacle::check(&path, 1, dir.path()).await.is_none());
        assert!(Spectacle::check(&path, 2, dir.path()).await.is_some());
        assert!(executable(dir.path().join("missing").as_os_str()).is_none());
        for supported in [
            "spectacle 24.02.0",
            "spectacle 24.05.0",
            "spectacle 24.08.0",
            "spectacle 24.12.0",
            "spectacle 6.8.3",
        ] {
            assert!(supported_version(supported.as_bytes()), "{supported}");
        }
        for unsupported in [
            "spectacle 23.08.4",
            "spectacle 24.06.0",
            "spectacle 6.9.0",
            "spectacle 6.6",
            "fake 6.6.0",
        ] {
            assert!(!supported_version(unsupported.as_bytes()), "{unsupported}");
        }
    }

    #[tokio::test]
    async fn version_probe_caps_output_and_does_not_leave_background_helpers() {
        let dir = tempfile::tempdir().unwrap();
        let config = PrivateConfig::new(dir.path()).unwrap();
        let path = fake(
            dir.path(),
            r#"
            (/bin/sleep 0.25; : > "${0%/*}/descendant") >/dev/null 2>&1 &
            printf 'spectacle 6.3.6\n'
            "#,
        );
        assert_eq!(
            read_version(&path, &config).await.as_deref(),
            Some(b"spectacle 6.3.6\n".as_slice())
        );
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!dir.path().join("descendant").exists());

        let path = fake(dir.path(), "/bin/head -c 129 /dev/zero");
        assert!(read_version(&path, &config).await.is_none());
    }

    #[tokio::test]
    async fn both_capture_modes_use_file_only_flags_and_private_settings() {
        let dir = tempfile::tempdir().unwrap();
        let png = png();
        fs::write(dir.path().join("image.png"), &png).unwrap();
        for (target, flag) in [
            (ScreenshotTarget::FocusedScreen, "--current"),
            (ScreenshotTarget::FocusedWindow, "--activewindow"),
        ] {
            let path = fake(
                dir.path(),
                &format!(
                    r#"
                    [ $# -eq 6 ] && [ "$1" = --background ] && [ "$2" = --new-instance ] \
                        && [ "$3" = --nonotify ] && [ "$4" = {flag} ] && [ "$5" = --output ] \
                        && [ "$QT_QPA_PLATFORM" = wayland ] || exit 1
                    [ "$XDG_CONFIG_HOME" = "$XDG_CONFIG_DIRS" ] && [ "$KDE_SKIP_KDERC" = 1 ] || exit 1
                    /bin/grep -qxF 'clipboardGroup=PostScreenshotDoNothing' "$XDG_CONFIG_HOME/spectaclerc" || exit 1
                    /bin/cat "${{0%/*}}/image.png" > "$6"
                    "#,
                ),
            );
            let permit = Arc::new(Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap());
            let (captured, width, height) = Spectacle::capture_at(
                &path,
                dir.path(),
                "unix:path=/nonexistent",
                target,
                Instant::now() + Duration::from_secs(2),
                permit,
            )
            .await
            .unwrap();
            assert_eq!((width, height), (3, 2));
            assert_eq!(captured, png);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        }
    }

    #[tokio::test]
    async fn capture_rejects_helper_failure_missing_output_corrupt_png_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let mut bad = png();
        bad[45] ^= 1; // Damage IDAT without changing the signature or terminal chunk.
        fs::write(dir.path().join("bad.png"), bad).unwrap();
        for (script, expected, duration) in [
            ("exit 3", Code::FailedPrecondition, 2_000),
            ("exit 0", Code::FailedPrecondition, 2_000),
            (
                r#"/bin/cat "${0%/*}/bad.png" > "$6""#,
                Code::FailedPrecondition,
                2_000,
            ),
            (
                r#"/bin/truncate -s 128M "$6""#,
                Code::ResourceExhausted,
                2_000,
            ),
            ("/bin/sleep 20", Code::DeadlineExceeded, 60),
        ] {
            let path = fake(dir.path(), script);
            let permit = Arc::new(Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap());
            let err = Spectacle::capture_at(
                &path,
                dir.path(),
                "unix:path=/nonexistent",
                ScreenshotTarget::FocusedWindow,
                Instant::now() + Duration::from_millis(duration),
                permit,
            )
            .await
            .unwrap_err();
            assert_eq!(err.code(), expected, "{script}: {err}");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        }
    }

    #[test]
    fn rejects_png_dimensions_before_decoding_pixels() {
        let mut bytes = Vec::new();
        let encoder = png::Encoder::new(&mut bytes, MAX_DIMENSION + 1, 1);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&vec![0; MAX_DIMENSION as usize + 1])
            .unwrap();
        writer.finish().unwrap();
        assert_eq!(
            dimensions(&bytes).unwrap_err().code(),
            Code::ResourceExhausted
        );
    }

    #[test]
    fn rejects_payload_after_terminal_png_chunk() {
        let mut bytes = png();
        bytes.extend_from_slice(super::super::PNG_END);
        assert_eq!(
            dimensions(&bytes).unwrap_err().code(),
            Code::FailedPrecondition
        );
    }
}
