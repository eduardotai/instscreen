//! Platform-neutral media building blocks. The per-OS modules (`capture`, `encoder`, `playback`,
//! ...) `pub use` these, so `crate::encoder::nals`, `crate::playback::mix` etc. resolve on both
//! Windows and Linux without duplicating logic.

pub mod apps;
pub mod audio;
pub mod capture;
pub mod clip;
pub mod clipboard_img;
pub mod decoder;
pub mod e2ee;
pub mod encoder;
#[cfg(target_os = "linux")]
pub mod frames;
pub mod gpu;
#[cfg(target_os = "linux")]
pub mod h264;
pub mod hybrid;
pub mod pipeline;
pub mod playback;
#[cfg(target_os = "linux")]
pub mod pwmatch;
pub mod thumb;
#[cfg(target_os = "linux")]
pub mod vdec;
#[cfg(target_os = "linux")]
pub mod venc;
pub mod webcam;
