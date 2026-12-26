//! avmm — run latest AOSP Android on Cuttlefish (crosvm) and drive it over HTTP.
//!
//! The crate is split into:
//! - [`config`]: CLI/env configuration
//! - [`cuttlefish`]: `cvd` CLI invocation builders + status JSON parsing
//! - [`adb`]: adb operations (wait for boot, install APKs, screencap, packages)
//! - [`apk`]: minimal Android binary XML manifest parser + APK grouping
//! - [`gms`]: GApps/GMS bundle extraction, ordering and detection
//! - [`manager`]: device lifecycle + persisted state
//! - [`prereqs`]: host prerequisite checks (`avmm doctor`)
//! - [`command`]: subprocess runner with timeouts and captured output
//! - [`error`]: API error variants mapped to HTTP responses
//! - [`util`]: time, hashing, temp workspaces and path helpers

pub mod adb;
pub mod apk;
pub mod command;
pub mod config;
pub mod cuttlefish;
pub mod error;
pub mod gms;
pub mod manager;
pub mod prereqs;
pub mod util;
