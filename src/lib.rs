//! Reconnectable local IPC shared by the Windows controller and desktop client.
pub mod deployment;
pub mod hyperv_desktop;
#[cfg(windows)]
pub mod installer;
pub mod ipc;
pub mod paths;
pub mod update;
