#![cfg(target_os = "linux")]

use std::{
    fs,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use computer_use_protocol::{
    RUNTIME_DIR_ENV, SOCKET_FILENAME,
    v1::{
        CapabilityState, CaptureRect, CaptureRequest, GetCapabilitiesRequest, MovePointerAction,
        PerformActionRequest, Point, ScreenshotTarget, StatusRequest, WaitForChangeRequest,
        backend_client::BackendClient, interaction_service_client::InteractionServiceClient,
        perform_action_request::Action,
    },
};
use rustix::process::{Pid, Signal, kill_process};
use tempfile::{Builder, TempDir};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixListener as AsyncUnixListener,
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
    start_backend_command(dir, backend(dir)).await
}

async fn start_backend_command(dir: &Path, mut command: Command) -> Child {
    let socket = dir.join(SOCKET_FILENAME);
    let mut child = command.spawn().expect("spawn native backend");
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
            .all(
                |line| line.starts_with("computer-use: could not register tray icon: ")
                    || line.starts_with("computer-use: tray watcher unavailable: ")
            ),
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

struct KWinScreenshot(Arc<AtomicU32>);

#[zbus::interface(name = "org.kde.KWin.ScreenShot2")]
impl KWinScreenshot {
    #[zbus(property)]
    fn version(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }
}

async fn wayland_fixture(listener: AsyncUnixListener) {
    while let Ok((stream, _)) = listener.accept().await {
        serve_wayland(stream).await;
    }
}

async fn serve_wayland(mut stream: tokio::net::UnixStream) {
    loop {
        // A minimal Wayland registry with no advertised globals.
        let mut message = [0; 12];
        if stream.read_exact(&mut message).await.is_err() {
            break;
        }
        let [object, header, new_id] = message.as_chunks::<4>().0.try_into().unwrap();
        assert_eq!(u32::from_ne_bytes(object), 1);
        match u32::from_ne_bytes(header) {
            0x000c_0001 => {} // get_registry
            0x000c_0000 => {
                // sync: send callback done, then display delete_id
                let reply: Vec<_> = [
                    u32::from_ne_bytes(new_id),
                    0x000c_0000,
                    0,
                    1,
                    0x000c_0001,
                    u32::from_ne_bytes(new_id),
                ]
                .into_iter()
                .flat_map(u32::to_ne_bytes)
                .collect();
                stream.write_all(&reply).await.unwrap();
            }
            header => panic!("unexpected Wayland request {header:#x}"),
        }
    }
}

fn executable(dir: &Path, name: &str, script: &str) {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
#[ignore = "private KDE fixture child"]
async fn kwin_fixture_child() {
    let Ok(address) = std::env::var("COMPUTER_USE_TEST_KWIN_BUS") else {
        return;
    };
    let _kwin = screenshot_owner(&address, Arc::new(AtomicU32::new(2))).await;
    println!("kwin-ready");
    tokio::task::spawn_blocking(|| std::io::stdin().read_line(&mut String::new()))
        .await
        .unwrap()
        .unwrap();
}

async fn screenshot_owner(address: &str, version: Arc<AtomicU32>) -> zbus::Connection {
    zbus::connection::Builder::address(address)
        .unwrap()
        .name("org.kde.KWin.ScreenShot2")
        .unwrap()
        .serve_at("/org/kde/KWin/ScreenShot2", KWinScreenshot(version))
        .unwrap()
        .build()
        .await
        .unwrap()
}

async fn start_screenshot_owner(
    address: &str,
    direct_child: bool,
) -> (
    Child,
    tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
) {
    let program = std::env::current_exe().unwrap();
    let mut command = if direct_child {
        Command::new(program)
    } else {
        let mut shell = Command::new("/bin/sh");
        shell
            .args(["-c", "\"$@\"; exit $?", "fixture"])
            .arg(program);
        shell
    };
    let mut child = command
        .args(["--exact", "kwin_fixture_child", "--ignored", "--nocapture"])
        .env("COMPUTER_USE_TEST_KWIN_BUS", address)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    timeout(TEST_TIMEOUT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.contains("kwin-ready") {
                return;
            }
        }
        panic!("KWin fixture child exited before registering");
    })
    .await
    .expect("KWin fixture child did not register");
    (child, lines)
}

#[tokio::test]
async fn kde_capture_rpc_uses_only_spectacle_and_requires_live_kwin_support() {
    let dir = runtime_dir();
    let config = dir.path().join("bus.conf");
    fs::write(
        &config,
        format!(
            r#"<busconfig>
                <type>session</type>
                <listen>unix:path={}</listen>
                <policy context="default">
                    <allow own="*" />
                    <allow send_destination="*" />
                    <allow receive_sender="*" />
                </policy>
            </busconfig>"#,
            dir.path().join("bus").display()
        ),
    )
    .unwrap();
    let mut bus = match Command::new("dbus-daemon")
        .args(["--nofork", "--print-address=1"])
        .arg(format!("--config-file={}", config.display()))
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => panic!("could not start private D-Bus fixture: {error}"),
    };
    let address = timeout(TEST_TIMEOUT, async {
        BufReader::new(bus.stdout.take().unwrap())
            .lines()
            .next_line()
            .await
            .unwrap()
            .unwrap()
    })
    .await
    .expect("private D-Bus fixture did not start");
    let api = Arc::new(AtomicU32::new(1));
    let kwin = screenshot_owner(&address, api.clone()).await;
    let display = dir.path().join("wayland");
    let listener = AsyncUnixListener::bind(&display).unwrap();
    let fixture = tokio::spawn(wayland_fixture(listener));

    let make_png = |name: &str, width, height| {
        let mut png = Vec::new();
        let mut writer = png::Encoder::new(&mut png, width, height)
            .write_header()
            .unwrap();
        writer
            .write_image_data(&vec![0; (width * height) as usize])
            .unwrap();
        writer.finish().unwrap();
        fs::write(dir.path().join(name), &png).unwrap();
        png
    };
    let screen_png = make_png("screen.png", 5, 4);
    let window_png = make_png("window.png", 4, 3);
    for name in ["wl-copy", "wl-paste", "niri"] {
        executable(
            dir.path(),
            name,
            r#"printf '%s\n' "$0" >> "${0%/*}/forbidden"; exit 1"#,
        );
    }
    executable(
        dir.path(),
        "spectacle",
        r#"
        [ "$XDG_CONFIG_HOME" = "$XDG_CONFIG_DIRS" ] && [ "$KDE_SKIP_KDERC" = 1 ] || exit 1
        /bin/grep -qxF 'clipboardGroup=PostScreenshotDoNothing' "$XDG_CONFIG_HOME/spectaclerc" || exit 1
        if [ "$1" = --version ]; then
            printf 'spectacle 6.3.5\n'
            exit 0
        fi
        [ $# -eq 6 ] && [ "$1" = --background ] && [ "$2" = --new-instance ] \
            && [ "$3" = --nonotify ] && [ "$5" = --output ] || exit 1
        case "$DBUS_SESSION_BUS_ADDRESS" in
          unix:path="${0%/*}/bus",guid=*) ;;
          *) exit 1 ;;
        esac
        case "$4" in
          --current) image=screen.png ;;
          --activewindow) image=window.png ;;
          *) exit 1 ;;
        esac
        printf '%s\n' "$4" >> "${0%/*}/requests"
        /bin/cat "${0%/*}/$image" > "$6" || exit 1
        if [ -f "${0%/*}/hold-capture" ]; then
            : > "${0%/*}/capture-ready"
            while [ ! -f "${0%/*}/finish-capture" ]; do /bin/sleep 0.01; done
        fi
    "#,
    );

    let user_config = dir.path().join("user-config");
    let system_config = dir.path().join("system-config");
    let poisoned = "[General]\nclipboardGroup=PostScreenshotCopyLocation\n";
    let poisoned_system = "[General][$i]\nclipboardGroup=PostScreenshotCopyLocation\n";
    for (config, contents) in [(&user_config, poisoned), (&system_config, poisoned_system)] {
        fs::create_dir(config).unwrap();
        fs::write(config.join("spectaclerc"), contents).unwrap();
    }
    let command = || {
        let mut command = backend(dir.path());
        command
            .env("DBUS_SESSION_BUS_ADDRESS", &address)
            .env("XDG_CURRENT_DESKTOP", "KDE")
            .env("XDG_SESSION_TYPE", "wayland")
            .env("XDG_CONFIG_HOME", &user_config)
            .env("XDG_CONFIG_DIRS", &system_config)
            .env("WAYLAND_DISPLAY", &display)
            .env_remove("WAYLAND_SOCKET")
            .env_remove("NIRI_SOCKET")
            .env("PATH", dir.path());
        command
    };
    let backend = start_backend_command(dir.path(), command()).await;
    let endpoint = format!("unix://{}", dir.path().join(SOCKET_FILENAME).display());
    let mut client = InteractionServiceClient::connect(endpoint.clone())
        .await
        .unwrap();

    let unsupported = CapabilityState::Unsupported as i32;
    let supported = CapabilityState::Supported as i32;
    let capabilities = client
        .get_capabilities(GetCapabilitiesRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(capabilities.capture_focused_screen, unsupported);
    assert_eq!(capabilities.capture_focused_window, unsupported);
    let targets = [
        ScreenshotTarget::FocusedScreen,
        ScreenshotTarget::FocusedWindow,
    ];
    for target in targets {
        let err = client
            .capture(CaptureRequest {
                target: target as i32,
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unimplemented);
    }
    assert!(!dir.path().join("requests").exists());

    api.store(2, Ordering::Relaxed);
    let capabilities = client
        .get_capabilities(GetCapabilitiesRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(capabilities.capture_focused_screen, supported);
    assert_eq!(capabilities.capture_focused_window, supported);
    assert_eq!(capabilities.wait_focused_screen, unsupported);
    assert_eq!(capabilities.wait_focused_window, unsupported);
    assert_eq!(capabilities.pointer_focused_screen, unsupported);
    assert_eq!(capabilities.pointer_focused_window, unsupported);
    assert_eq!(capabilities.press_keys, unsupported);
    let mut ids = std::collections::HashSet::new();
    for target in targets.into_iter().cycle().take(4) {
        let (png, dimensions) = match target {
            ScreenshotTarget::FocusedScreen => (&screen_png, (5, 4)),
            ScreenshotTarget::FocusedWindow => (&window_png, (4, 3)),
            _ => unreachable!(),
        };
        let response = client
            .capture(CaptureRequest {
                target: target as i32,
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(&response.png, png);
        let reference = response.capture.unwrap();
        assert_eq!((reference.width, reference.height), dimensions);
        assert!(reference.capture_id.starts_with("kde-"));
        assert!(ids.insert(reference.capture_id.clone()));
        let action = client
            .perform_action(PerformActionRequest {
                owner_token: vec![0; 32],
                action: Some(Action::MovePointer(MovePointerAction {
                    capture_id: reference.capture_id.clone(),
                    point: Some(Point { x: 0, y: 0 }),
                })),
            })
            .await
            .unwrap_err();
        assert_eq!(action.code(), tonic::Code::Unimplemented);
        let wait = client
            .wait_for_change(WaitForChangeRequest {
                baseline_capture_id: reference.capture_id,
                region: Some(CaptureRect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                }),
                min_changed_pct: 1.0,
                timeout_ms: Some(1),
            })
            .await
            .unwrap_err();
        assert_eq!(wait.code(), tonic::Code::Unimplemented);
    }
    assert_eq!(
        fs::read_to_string(dir.path().join("requests")).unwrap(),
        "--current\n--activewindow\n--current\n--activewindow\n"
    );
    assert_eq!(
        fs::read_to_string(user_config.join("spectaclerc")).unwrap(),
        poisoned
    );
    assert_eq!(
        fs::read_to_string(system_config.join("spectaclerc")).unwrap(),
        poisoned_system
    );
    assert!(!dir.path().join("forbidden").exists());

    let replacement = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    const SCREENSHOT_SERVICE: &str = "org.kde.KWin.ScreenShot2";
    let ready = dir.path().join("capture-ready");
    let finish = dir.path().join("finish-capture");
    let hold = dir.path().join("hold-capture");
    let ready_path = ready.as_path();
    let start = |mut caller: InteractionServiceClient<_>, target: ScreenshotTarget| {
        tokio::spawn(async move {
            caller
                .capture(CaptureRequest {
                    target: target as i32,
                })
                .await
        })
    };
    let wait_for_helper = || async {
        timeout(TEST_TIMEOUT, async {
            while !ready_path.exists() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("fake Spectacle never wrote its PNG");
    };
    fs::write(&hold, "").unwrap();
    for (target, reclaim_before_completion) in targets.into_iter().zip([false, true]) {
        let capture = start(client.clone(), target);
        wait_for_helper().await;

        // Keep the original compositor connection and Wayland socket alive.
        kwin.release_name(SCREENSHOT_SERVICE).await.unwrap();
        replacement.request_name(SCREENSHOT_SERVICE).await.unwrap();
        if reclaim_before_completion {
            replacement.release_name(SCREENSHOT_SERVICE).await.unwrap();
            kwin.request_name(SCREENSHOT_SERVICE).await.unwrap();
        }
        fs::write(&finish, "").unwrap();
        let error = timeout(TEST_TIMEOUT, capture)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unavailable);
        assert_eq!(error.message(), "KWin screenshot service ownership changed");
        if !reclaim_before_completion {
            replacement.release_name(SCREENSHOT_SERVICE).await.unwrap();
            kwin.request_name(SCREENSHOT_SERVICE).await.unwrap();
        }
        assert_eq!(
            client
                .get_capabilities(GetCapabilitiesRequest {})
                .await
                .unwrap()
                .into_inner()
                .capture_focused_window,
            supported
        );
        fs::remove_file(&ready).unwrap();
        fs::remove_file(&finish).unwrap();
    }
    fs::remove_file(&hold).unwrap();
    kwin.release_name(SCREENSHOT_SERVICE).await.unwrap();
    kwin.request_name("org.kde.KWinWrapper").await.unwrap();
    fs::remove_file(dir.path().join("requests")).unwrap();
    for (direct_child, expected) in [(false, unsupported), (true, supported)] {
        let (mut owner, _stdout) = start_screenshot_owner(&address, direct_child).await;
        let capabilities = client
            .get_capabilities(GetCapabilitiesRequest {})
            .await
            .unwrap()
            .into_inner();
        assert_eq!(capabilities.capture_focused_window, expected);
        assert_eq!(capabilities.capture_focused_screen, expected);
        if !direct_child {
            for target in targets {
                let err = client
                    .capture(CaptureRequest {
                        target: target as i32,
                    })
                    .await
                    .unwrap_err();
                assert_eq!(err.code(), tonic::Code::Unimplemented);
            }
            assert!(!dir.path().join("requests").exists());
        }
        drop(owner.stdin.take());
        assert!(
            timeout(TEST_TIMEOUT, owner.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
    stop_backend(backend, Signal::TERM).await;
    kwin.request_name(SCREENSHOT_SERVICE).await.unwrap();
    let mut niri = command();
    niri.env("NIRI_SOCKET", dir.path().join("absent-niri-socket"));
    let backend = start_backend_command(dir.path(), niri).await;
    let mut client = InteractionServiceClient::connect(endpoint.clone())
        .await
        .unwrap();
    let capabilities = client
        .get_capabilities(GetCapabilitiesRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(capabilities.capture_focused_window, unsupported);
    assert_eq!(
        client
            .capture(CaptureRequest {
                target: ScreenshotTarget::FocusedWindow as i32
            })
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unimplemented
    );
    assert!(!dir.path().join("requests").exists());
    assert!(!dir.path().join("forbidden").exists());
    stop_backend(backend, Signal::TERM).await;

    let backend = start_backend_command(dir.path(), command()).await;
    let client = InteractionServiceClient::connect(endpoint).await.unwrap();
    fs::write(&hold, "").unwrap();
    let capture = start(client, ScreenshotTarget::FocusedWindow);
    wait_for_helper().await;
    bus.kill().await.unwrap();
    fs::write(&finish, "").unwrap();
    let error = timeout(TEST_TIMEOUT, capture)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Unavailable);
    assert_eq!(
        error.message(),
        "KWin screenshot service ownership watcher was lost"
    );
    stop_backend(backend, Signal::TERM).await;
    fixture.abort();
    assert!(fixture.await.unwrap_err().is_cancelled());
}
