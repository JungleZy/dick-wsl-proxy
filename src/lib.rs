//! Reconnectable local IPC shared by the Windows controller and desktop client.
#[cfg(windows)]
pub mod installer;
pub mod ipc;
pub mod paths;
pub mod update;
