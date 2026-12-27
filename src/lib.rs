//! avmm — run latest AOSP Android on Cuttlefish (crosvm) and drive it over HTTP.
//!
//! The crate is split into:
//! - [`config`]: CLI/env configuration
//! - [`cuttlefish`]: `cvd` CLI invocation builders + status JSON parsing
//! - [`adb`]: adb operations (wait for boot, install APKs, screencap, packages)
//! - [`apk`]: minimal Android binary XML manifest parser + APK grouping
//! - [`device`]: persisted device model, API request/report shapes and validation
//! - [`gms`]: GApps/GMS bundle extraction, ordering and detection
//! - [`manager`]: device lifecycle + persisted state
//! - [`api`]: axum HTTP API
//! - [`prereqs`]: host prerequisite checks (`avmm doctor`)

pub mod adb;
pub mod api;
pub mod apk;
pub mod command;
pub mod config;
pub mod cuttlefish;
pub mod device;
pub mod error;
pub mod gms;
pub mod host;
pub mod manager;
pub mod prereqs;
pub mod upload;
pub mod util;
