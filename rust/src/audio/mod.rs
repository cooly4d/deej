//! Platform audio backends.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::new_backend;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::new_backend;
