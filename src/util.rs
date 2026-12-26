use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};

use crate::error::ApiError;

/// Current UTC time as RFC 3339 with milliseconds, e.g. `2026-12-26T01:02:03.456Z`.
pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn elapsed_ms(since: Instant) -> u64 {
    since.elapsed().as_millis().min(u64::MAX as u128) as u64
}

/// Keep the last `max` characters of `s` (for error messages / adb output).
pub fn tail(s: &str, max: usize) -> String {
    let trimmed = s.trim();
    let count = trimmed.chars().count();
    if count <= max {
        trimmed.to_string()
    } else {
        let skip = count - max;
        format!("…{}", trimmed.chars().skip(skip).collect::<String>())
    }
}

/// FNV-1a 64-bit hash. Stable across runs and Rust versions (used for cache dir names).
pub fn fnv1a64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Replace anything that is not `[A-Za-z0-9._-]` with `_`.
pub fn sanitize_component(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Directory name for a build string, e.g. `aosp-android-latest-release/aosp_cf_...` ->
/// `<sanitized, truncated>-<fnv1a64 hex>`.
pub fn build_dir_name(build: &str) -> String {
    let sanitized = sanitize_component(build);
    let truncated: String = sanitized.chars().take(64).collect();
    format!("{truncated}-{:016x}", fnv1a64(build.as_bytes()))
}

/// A temporary working directory under the server's tmp dir, removed on drop.
#[derive(Debug)]
pub struct TempWorkspace {
    path: PathBuf,
}

impl TempWorkspace {
    /// Create `<tmp_base>/<kind>-<uuid>`. `tmp_base` is created if needed.
    pub async fn create(tmp_base: &Path, kind: &str) -> Result<Self, ApiError> {
        tokio::fs::create_dir_all(tmp_base).await.map_err(|e| {
            ApiError::Internal(format!(
                "failed to create tmp dir {}: {e}",
                tmp_base.display()
            ))
        })?;
        let path = tmp_base.join(format!("{kind}-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&path).await.map_err(|e| {
            ApiError::Internal(format!(
                "failed to create workspace {}: {e}",
                path.display()
            ))
        })?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Make a path absolute against the current working directory (no filesystem access, so it
/// also works for paths that do not exist yet).
pub fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

/// Remaining time until `deadline`, or zero if already passed.
pub fn remaining(deadline: Instant, fallback: Duration) -> Duration {
    deadline
        .checked_duration_since(Instant::now())
        .unwrap_or(Duration::ZERO)
        .min(fallback)
}

/// Path -> String for JSON / CLI arguments. Non-UTF-8 paths are rejected by cvd anyway;
/// we use a lossy conversion so callers get a clear error from cvd rather than a panic.
pub fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_last_chars() {
        assert_eq!(tail("  hello world  ", 5), "…world");
        assert_eq!(tail("short", 10), "short");
    }

    #[test]
    fn build_dir_name_is_stable_and_safe() {
        let a = build_dir_name("aosp-android-latest-release/aosp_cf_x86_64_only_phone-userdebug");
        let b = build_dir_name("aosp-android-latest-release/aosp_cf_x86_64_only_phone-userdebug");
        assert_eq!(a, b);
        assert!(!a.contains('/'));
        assert!(a.contains('-'));
        assert_ne!(
            a,
            build_dir_name("aosp-android-latest-release/aosp_cf_arm64_only_phone-userdebug")
        );
    }
}
