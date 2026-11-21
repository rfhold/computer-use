#[cfg(target_os = "linux")]
mod autostart;
#[cfg(target_os = "linux")]
mod socket;
#[cfg(target_os = "linux")]
mod tray;

#[cfg(target_os = "linux")]
use computer_use_native::NativeBackend;
#[cfg(target_os = "linux")]
use computer_use_protocol::{
    MAX_SCREENSHOT_MESSAGE_BYTES, local_socket_path, v1::backend_server::BackendServer,
};
#[cfg(target_os = "linux")]
use std::time::Duration;
#[cfg(target_os = "linux")]
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::{mpsc, oneshot},
    time::timeout,
};
#[cfg(target_os = "linux")]
use tonic::transport::Server;

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let socket = local_socket_path()?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let (incoming, _cleanup) = socket::bind(socket)?;
    let (quit, mut quit_requested) = mpsc::channel(1);
    let _tray = tokio::spawn(tray::register(quit));
    let (shutdown, notified) = oneshot::channel();
    let server = Server::builder()
        .add_service(
            BackendServer::new(NativeBackend)
                .max_encoding_message_size(MAX_SCREENSHOT_MESSAGE_BYTES),
        )
        .serve_with_incoming_shutdown(incoming, async move {
            let _ = notified.await;
        });
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => return Ok(result?),
        _ = sigint.recv() => {}
        _ = sigterm.recv() => {}
        Some(()) = quit_requested.recv() => {}
    }
    let _ = shutdown.send(());
    if let Ok(result) = timeout(Duration::from_secs(2), server).await {
        result?;
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("computer-use-native only supports Linux");
    std::process::ExitCode::FAILURE
}
