//! Device domain model: persisted records, API request/report shapes and shared
//! validation used by device creation, forking and ADB-operation guards.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cuttlefish;
use crate::error::ApiError;
use crate::gms::{self, GmsStatus};
use crate::util;

/// Maximum characters accepted for a device or fork name.
pub const MAX_NAME_CHARS: usize = 120;

/// Default GPU mode required by crosvm snapshot compatibility.
pub const SNAPSHOT_GPU_MODE: &str = "guest_swiftshader";

/// Bounds for per-device resources, matching the CLI ranges.
pub const MIN_CPUS: u32 = 1;
pub const MAX_CPUS: u32 = 64;
pub const MIN_MEMORY_MB: u32 = 256;
pub const MAX_MEMORY_MB: u32 = 262_144;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    /// Fetching artifacts, running `cvd create`, or waiting for Android to boot.
    Creating,
    /// `sys.boot_completed=1` was observed over adb.
    Running,
    /// Suspended with `cvd suspend` (crosvm guest paused). ADB operations are rejected
    /// until `cvd resume` succeeds.
    Paused,
    /// Provisioning failed; `error` explains why. Delete the device to remove it.
    Failed,
}

impl DeviceState {
    pub fn as_str(&self) -> &'static str {
        match self {
            DeviceState::Creating => "creating",
            DeviceState::Running => "running",
            DeviceState::Paused => "paused",
            DeviceState::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Timings {
    /// `cvd fetch` duration (absent when using custom host/product paths or a cache hit).
    pub fetch_ms: Option<u64>,
    /// `cvd create` duration.
    pub create_ms: Option<u64>,
    /// Time from `cvd create` completion until `sys.boot_completed=1`.
    pub boot_ms: Option<u64>,
    /// Time from device record creation until `sys.boot_completed=1`.
    pub total_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    /// Cuttlefish instance group name, `avmm_<32 hex>`, passed as `--group_name` to cvd.
    pub group_name: String,
    pub state: DeviceState,
    /// `cvd fetch --default_build` value (`<branch>/<target>`).
    pub build: String,
    /// Resolved `--host_path` passed to `cvd create` (available once provisioning starts).
    #[serde(default)]
    pub host_path: Option<String>,
    /// Resolved `--product_path` passed to `cvd create`.
    #[serde(default)]
    pub product_path: Option<String>,
    /// Cached artifacts directory for `build` (absent for custom host/product paths).
    #[serde(default)]
    pub artifacts_dir: Option<String>,
    pub gpu_mode: String,
    pub cpus: u32,
    pub memory_mb: u32,
    #[serde(default)]
    pub snapshot_compatible: bool,
    /// ADB serial from `cvd status --print` (`adb -s <serial>`).
    #[serde(default)]
    pub adb_serial: Option<String>,
    #[serde(default)]
    pub boot_completed: bool,
    /// True once `cvd create` succeeded and the cvd group is believed to exist.
    #[serde(default)]
    pub group_created: bool,
    /// Last GMS bundle install result (or failure to start one).
    #[serde(default)]
    pub gms: Option<GmsStatus>,
    /// Source device id when this device was created with `POST /v1/devices/{id}/fork`.
    #[serde(default)]
    pub forked_from: Option<String>,
    /// Server-local GMS bundle path this device was configured with at create/fork time.
    #[serde(default)]
    pub gms_bundle: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub ready_at: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub timings: Timings,
}

impl DeviceRecord {
    /// A device is ready for adb operations only after `Running` with a known serial.
    pub fn require_running(&self) -> Result<String, ApiError> {
        if self.state == DeviceState::Paused {
            return Err(ApiError::Conflict(format!(
                "device '{}' is paused; resume it first",
                self.id
            )));
        }
        if self.state != DeviceState::Running || !self.boot_completed {
            return Err(ApiError::Conflict(format!(
                "device '{}' is not running (state: {})",
                self.id,
                self.state.as_str()
            )));
        }
        self.adb_serial
            .clone()
            .filter(|serial| !serial.trim().is_empty())
            .ok_or_else(|| {
                ApiError::Conflict(format!("device '{}' has no ADB serial yet", self.id))
            })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteReport {
    pub device_id: String,
    pub deleted: bool,
    pub group_name: String,
    pub warnings: Vec<String>,
}

/// Request body for `POST /v1/devices`. All fields optional; defaults come from `Settings`.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct CreateDeviceRequest {
    pub name: Option<String>,
    /// `<branch>/<target>` Cuttlefish build; default from server settings.
    pub build: Option<String>,
    pub cpus: Option<u32>,
    pub memory_mb: Option<u32>,
    pub gpu_mode: Option<String>,
    /// Enable the crosvm snapshot-compatible launch flags (requires gpu_mode=guest_swiftshader).
    pub snapshot_compatible: bool,
    /// Re-run `cvd fetch` even if the artifacts cache is present.
    pub refresh: bool,
    /// Server-local directory with Cuttlefish host tools (bring-your-own image, e.g. GMS-baked).
    pub host_path: Option<String>,
    /// Server-local directory with Cuttlefish guest images; defaults to host_path.
    pub product_path: Option<String>,
    /// Optional GMS/GApps bundle (server-local zip or directory) installed after boot.
    pub gms_bundle: Option<String>,
    /// Wait for the device to boot before responding (default true). When false, the
    /// request returns 202 immediately and provisioning continues in the background.
    pub wait: Option<bool>,
}

/// Request body for `POST /v1/devices/{id}/fork`. All fields optional.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct ForkDeviceRequest {
    /// Name for the forked device; defaults to `"<source name> fork"`.
    pub name: Option<String>,
    /// Wait for the fork to boot before responding (default true). When false the
    /// request returns 202 and provisioning continues in the background.
    pub wait: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApkInstallReport {
    pub device_id: String,
    pub grant_permissions: bool,
    pub all_ok: bool,
    pub outcomes: Vec<gms::InstallOutcome>,
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// Validation helpers shared by create and fork
// ---------------------------------------------------------------------------

/// Trim a user-supplied name and reject names over [`MAX_NAME_CHARS`].
pub fn normalize_name(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(trimmed) = raw.map(str::trim).filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(ApiError::BadRequest(format!(
            "name must be at most {MAX_NAME_CHARS} characters"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

pub fn validate_cpus(cpus: u32) -> Result<(), ApiError> {
    if (MIN_CPUS..=MAX_CPUS).contains(&cpus) {
        Ok(())
    } else {
        Err(ApiError::BadRequest(format!(
            "cpus must be between {MIN_CPUS} and {MAX_CPUS}"
        )))
    }
}

pub fn validate_memory_mb(memory_mb: u32) -> Result<(), ApiError> {
    if (MIN_MEMORY_MB..=MAX_MEMORY_MB).contains(&memory_mb) {
        Ok(())
    } else {
        Err(ApiError::BadRequest(format!(
            "memory_mb must be between {MIN_MEMORY_MB} and {MAX_MEMORY_MB}"
        )))
    }
}

pub fn validate_gpu_mode(gpu_mode: &str) -> Result<(), ApiError> {
    if cuttlefish::is_valid_gpu_mode(gpu_mode) {
        Ok(())
    } else {
        Err(ApiError::BadRequest(format!(
            "invalid gpu_mode '{gpu_mode}'; valid modes: {}",
            cuttlefish::GPU_MODES.join(", ")
        )))
    }
}

/// Resolve the effective GPU mode for a new device, applying the snapshot-compatible
/// default and its `guest_swiftshader` requirement.
pub fn resolve_gpu_mode(
    requested: Option<&str>,
    snapshot_compatible: bool,
    default_mode: &str,
) -> Result<String, ApiError> {
    let gpu_mode = match requested.map(str::trim).filter(|mode| !mode.is_empty()) {
        Some(mode) => mode.to_string(),
        None if snapshot_compatible => SNAPSHOT_GPU_MODE.to_string(),
        None => default_mode.to_string(),
    };
    validate_gpu_mode(&gpu_mode)?;
    if snapshot_compatible && gpu_mode != SNAPSHOT_GPU_MODE {
        return Err(ApiError::BadRequest(format!(
            "snapshot_compatible requires gpu_mode={SNAPSHOT_GPU_MODE} (crosvm snapshot requirement)"
        )));
    }
    Ok(gpu_mode)
}

/// Validated, absolute `host_path` / `product_path` pair for custom images.
#[derive(Debug, Clone)]
pub struct CustomPaths {
    pub host: PathBuf,
    pub product: PathBuf,
}

impl CustomPaths {
    fn resolve(
        host_raw: &str,
        product_raw: Option<&str>,
        message: impl Fn(&str, &Path) -> String,
    ) -> Result<Self, ApiError> {
        let host = util::absolutize(Path::new(host_raw));
        let product = product_raw
            .map(|path| util::absolutize(Path::new(path)))
            .unwrap_or_else(|| host.clone());
        if !host.is_dir() {
            return Err(ApiError::BadRequest(message("host_path", &host)));
        }
        if !product.is_dir() {
            return Err(ApiError::BadRequest(message("product_path", &product)));
        }
        Ok(Self { host, product })
    }

    /// Resolve custom paths from a create request. `product_path` defaults to `host_path`
    /// and requires `host_path`.
    pub fn from_request(
        host: Option<&str>,
        product: Option<&str>,
    ) -> Result<Option<Self>, ApiError> {
        let host = host.map(str::trim).filter(|path| !path.is_empty());
        let product = product.map(str::trim).filter(|path| !path.is_empty());
        let Some(host_raw) = host else {
            if product.is_some() {
                return Err(ApiError::BadRequest(
                    "product_path requires host_path".to_string(),
                ));
            }
            return Ok(None);
        };
        Self::resolve(host_raw, product, |label, path| {
            format!(
                "{label} '{}' does not exist or is not a directory on the server",
                path.display()
            )
        })
        .map(Some)
    }

    /// Re-resolve paths recorded on a source device before forking it. Devices created
    /// from fetched artifacts (`artifacts_dir` present) have no custom paths.
    pub fn from_source(source_id: &str, source: &DeviceRecord) -> Result<Option<Self>, ApiError> {
        if source.artifacts_dir.is_some() {
            return Ok(None);
        }
        let host_raw = source.host_path.as_deref().ok_or_else(|| {
            ApiError::Conflict(format!(
                "source device '{source_id}' has no recorded host_path to fork from"
            ))
        })?;
        Self::resolve(host_raw, source.product_path.as_deref(), |label, path| {
            format!(
                "source device {label} '{}' no longer exists or is not a directory on the server",
                path.display()
            )
        })
        .map(Some)
    }
}

fn validate_bundle_path(bundle: &Path, label: &str, access_error: &str) -> Result<(), ApiError> {
    let meta = std::fs::metadata(bundle).map_err(|e| {
        ApiError::BadRequest(format!(
            "{label} '{}' {access_error}: {e}",
            bundle.display()
        ))
    })?;
    if meta.is_dir() || (meta.is_file() && gms::is_zip_path(bundle)) {
        Ok(())
    } else {
        Err(ApiError::BadRequest(format!(
            "{label} '{}' must be a directory or a .zip file",
            bundle.display()
        )))
    }
}

/// Resolve an optional request GMS bundle, falling back to the server default.
pub fn gms_bundle_from_request(
    raw: Option<&str>,
    default: Option<&Path>,
) -> Result<Option<PathBuf>, ApiError> {
    let bundle = raw
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(|path| util::absolutize(Path::new(path)))
        .or_else(|| default.map(Path::to_path_buf));
    if let Some(path) = &bundle {
        validate_bundle_path(path, "gms_bundle", "is not accessible")?;
    }
    Ok(bundle)
}

/// Validate the bundle recorded on a source device before forking it.
pub fn gms_bundle_from_source(source: &DeviceRecord) -> Result<Option<PathBuf>, ApiError> {
    let bundle = source.gms_bundle.as_deref().map(PathBuf::from);
    if let Some(path) = &bundle {
        validate_bundle_path(path, "source device gms_bundle", "is no longer accessible")?;
    }
    Ok(bundle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(state: DeviceState, boot_completed: bool, serial: Option<&str>) -> DeviceRecord {
        DeviceRecord {
            id: "id1".into(),
            name: None,
            group_name: "avmm_1".into(),
            state,
            build: "b/t".into(),
            host_path: None,
            product_path: None,
            artifacts_dir: None,
            gpu_mode: "guest_swiftshader".into(),
            cpus: 2,
            memory_mb: 2048,
            snapshot_compatible: false,
            adb_serial: serial.map(str::to_string),
            boot_completed,
            group_created: false,
            gms: None,
            forked_from: None,
            gms_bundle: None,
            created_at: "t".into(),
            updated_at: "t".into(),
            ready_at: None,
            error: None,
            timings: Timings::default(),
        }
    }

    #[test]
    fn require_running_checks_state_and_serial() {
        assert!(matches!(
            record(DeviceState::Creating, false, None).require_running(),
            Err(ApiError::Conflict(_))
        ));
        assert!(matches!(
            record(DeviceState::Running, true, None).require_running(),
            Err(ApiError::Conflict(_))
        ));
        assert_eq!(
            record(DeviceState::Running, true, Some("127.0.0.1:6521"))
                .require_running()
                .unwrap(),
            "127.0.0.1:6521"
        );

        let paused = record(DeviceState::Paused, true, Some("127.0.0.1:6521"))
            .require_running()
            .unwrap_err();
        assert!(matches!(paused, ApiError::Conflict(_)));
        assert!(paused.to_string().contains("paused"));

        assert!(matches!(
            record(DeviceState::Failed, true, Some("127.0.0.1:6521")).require_running(),
            Err(ApiError::Conflict(_))
        ));
        assert_eq!(DeviceState::Paused.as_str(), "paused");
    }

    #[test]
    fn name_validation_trims_and_bounds_length() {
        assert_eq!(normalize_name(None).unwrap(), None);
        assert_eq!(normalize_name(Some("   ")).unwrap(), None);
        assert_eq!(
            normalize_name(Some("  primary  ")).unwrap(),
            Some("primary".to_string())
        );
        let too_long = "x".repeat(MAX_NAME_CHARS + 1);
        let err = normalize_name(Some(&too_long)).unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(_)));
        assert_eq!(
            normalize_name(Some(&"x".repeat(MAX_NAME_CHARS))).unwrap(),
            Some("x".repeat(MAX_NAME_CHARS))
        );
    }

    #[test]
    fn gpu_mode_resolution_applies_snapshot_rules() {
        assert_eq!(
            resolve_gpu_mode(None, false, "gfxstream").unwrap(),
            "gfxstream"
        );
        assert_eq!(
            resolve_gpu_mode(None, true, "gfxstream").unwrap(),
            SNAPSHOT_GPU_MODE
        );
        assert_eq!(
            resolve_gpu_mode(Some("gfxstream"), true, "guest_swiftshader").unwrap_err().to_string(),
            format!(
                "snapshot_compatible requires gpu_mode={SNAPSHOT_GPU_MODE} (crosvm snapshot requirement)"
            )
        );
        assert!(resolve_gpu_mode(Some("bogus"), false, "guest_swiftshader")
            .unwrap_err()
            .to_string()
            .contains("invalid gpu_mode"));
    }

    #[test]
    fn resource_validation_uses_explicit_bounds() {
        assert!(validate_cpus(MIN_CPUS).is_ok());
        assert!(validate_cpus(MAX_CPUS).is_ok());
        assert!(validate_cpus(0).is_err());
        assert!(validate_memory_mb(MIN_MEMORY_MB).is_ok());
        assert!(validate_memory_mb(MAX_MEMORY_MB).is_ok());
        assert!(validate_memory_mb(1).is_err());
    }

    #[test]
    fn custom_paths_require_host_and_existing_directories() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().to_str().unwrap();
        assert!(CustomPaths::from_request(None, None).unwrap().is_none());
        let err = CustomPaths::from_request(None, Some(host)).unwrap_err();
        assert!(err.to_string().contains("product_path requires host_path"));

        let paths = CustomPaths::from_request(Some(host), None)
            .unwrap()
            .expect("custom paths");
        assert_eq!(paths.host, paths.product);
        assert_eq!(paths.host, util::absolutize(dir.path()));

        let missing = dir.path().join("missing");
        let err = CustomPaths::from_request(Some(missing.to_str().unwrap()), None).unwrap_err();
        assert!(err.to_string().contains("host_path"));
    }
}
