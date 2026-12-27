//! definerc-core — the pieces shared by the camera pipeline components
//! (device MFT, virtual camera): black-frame synthesis, a panic-free file
//! logger and the named-pipe state reporter that feeds the tray application.

pub mod attrs;
pub mod black;
pub mod blur;
pub mod config;
pub mod downscale;
pub mod log;
pub mod report;
pub mod sys;

/// How long a camera session shows black before the real picture is passed.
pub const BLACKOUT: std::time::Duration = std::time::Duration::from_secs(5);
