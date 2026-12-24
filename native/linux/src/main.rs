#[cfg(target_os = "linux")]
mod autostart;
#[cfg(target_os = "linux")]
mod socket;
#[cfg(target_os = "linux")]
mod tray;

#[cfg(target_os = "linux")]
use computer_use_native::{NativeBackend, NativeDesktop, NativeInteraction, NativeShortcuts};
#[cfg(target_os = "linux")]
use computer_use_protocol::{
    MAX_CAPTURE_MESSAGE_BYTES, local_socket_path,
    v1::{
        annotation_service_server::AnnotationServiceServer, backend_server::BackendServer,
        desktop_service_server::DesktopServiceServer,
        interaction_service_server::InteractionServiceServer,
        shortcut_service_server::ShortcutServiceServer,
    },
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
    let interaction = NativeInteraction::new().await;
    let desktop = NativeDesktop::new(&interaction);
    let shortcuts = NativeShortcuts::new();
    let server = Server::builder()
        .add_service(BackendServer::new(NativeBackend))
        .add_service(DesktopServiceServer::new(desktop))
        .add_service(
            AnnotationServiceServer::new(interaction.clone()).max_decoding_message_size(4096),
        )
        .add_service(
            ShortcutServiceServer::new(shortcuts.clone())
                .max_decoding_message_size(4096)
                .max_encoding_message_size(4096),
        )
        .add_service(
            InteractionServiceServer::new(interaction.clone())
                .max_encoding_message_size(MAX_CAPTURE_MESSAGE_BYTES)
                .max_decoding_message_size(MAX_CAPTURE_MESSAGE_BYTES),
        )
        .serve_with_incoming_shutdown(incoming, async move {
            let _ = notified.await;
        });
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => {
            tokio::join!(interaction.shutdown(), shortcuts.shutdown());
            return Ok(result?);
        }
        _ = sigint.recv() => {}
        _ = sigterm.recv() => {}
        Some(()) = quit_requested.recv() => {}
    }
    let _ = shutdown.send(());
    tokio::join!(interaction.shutdown(), shortcuts.shutdown());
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
