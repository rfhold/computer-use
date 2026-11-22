#[cfg(unix)]
mod input;
#[cfg(unix)]
mod server;

#[cfg(unix)]
use computer_use_protocol::local_socket_path;
#[cfg(unix)]
use rmcp::{ServiceExt, transport::stdio};
#[cfg(unix)]
use server::ComputerUse;

#[cfg(unix)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let service = ComputerUse::new(local_socket_path()?)?
        .serve(stdio())
        .await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("computer-use-mcp requires Unix domain sockets");
    std::process::ExitCode::FAILURE
}
