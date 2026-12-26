//! avmm — run latest AOSP Android on Cuttlefish (crosvm) and drive it over HTTP.
//!
//! The crate is split into:
//! - [`util`]: time, hashing, temp workspaces and path helpers
//! - [`error`]: API error variants mapped to HTTP responses
//! - [`command`]: subprocess runner with timeouts and captured output

pub mod command;
pub mod error;
pub mod util;
