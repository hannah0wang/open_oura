//! `oura-link` — the *fetch* layer: how bytes get off the ring.
//!
//! BLE transport (btleplug) behind a [`transport::Transport`] trait, the
//! connection + app-auth handshake, and the high-level [`OuraClient`] (device
//! info, battery, the history-event sync drain, live HR/ACM, features, RData).
//! With the `sim` feature, [`sim::SimRing`] is a simulated ring for testing
//! without hardware.
#[cfg(feature = "ble")]
pub mod ble;
pub mod client;
pub mod error;
mod history;
#[cfg(feature = "sim")]
pub mod sim;
pub mod supervisor;
pub mod transport;
#[cfg(all(windows, feature = "ble"))]
mod windows_bond;

pub use client::{CaptureFeature, ExerciseStart, OuraClient};
pub use error::{Error, Result};
pub use supervisor::{retry, RetryNotice, RetryPolicy};
