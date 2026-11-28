#[cfg(unix)]
mod events;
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
    let computer_use = ComputerUse::new(local_socket_path()?)?;
    let output_failed = computer_use.output_failed();
    let service = computer_use.serve(stdio()).await?;
    tokio::select! {
        biased;
        _ = output_failed.notified() => {
            // Tokio stdout can be stuck in a blocking write during runtime teardown.
            std::process::exit(1);
        }
        result = service.waiting() => { result?; }
    }
    Ok(())
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("computer-use-mcp requires Unix domain sockets");
    std::process::ExitCode::FAILURE
}
