#[cfg(unix)]
mod socket;

#[cfg(unix)]
pub use socket::{RUNTIME_DIR_ENV, SOCKET_FILENAME, local_socket_path};

// Keep the base64 image and JSON overhead below rmcp's 16 MiB stdio line limit.
pub const MAX_SCREENSHOT_BYTES: usize = 11 * 1024 * 1024;
// Leave room for the protobuf bytes field tag and length.
pub const MAX_SCREENSHOT_MESSAGE_BYTES: usize = MAX_SCREENSHOT_BYTES + 16;
// Capture includes the PNG plus a reusable ID and dimensions.
pub const MAX_CAPTURE_MESSAGE_BYTES: usize = MAX_SCREENSHOT_BYTES + 1024;

#[allow(clippy::empty_docs)] // protoc-gen-tonic v0.5.0 emits empty doc comments.
pub mod v1 {
    include!("generated/computer_use/v1/computer_use.v1.rs");
    include!("generated/computer_use/v1/computer_use.v1.tonic.rs");
}
