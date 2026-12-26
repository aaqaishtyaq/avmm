//! Device lifecycle manager: provisions Cuttlefish devices, tracks their state in memory
//! and persists it to `<data_dir>/state.json`.
//!
//! Concurrency model:
//! - Creating a device is expensive (fetch + boot); multiple devices can be provisioned
//!   concurrently. `cvd fetch` for the same artifacts directory is serialized by a
//!   per-build async mutex, and the fetched marker lets later devices skip the download.
//! - Device-mutating operations on an existing device (APK/GMS installs, delete) are
//!   serialized by a per-device async mutex.
//! - State mutations go through `mutate()`, which saves a consistent snapshot.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock};

use crate::adb::Adb;
use crate::apk;
use crate::config::Settings;
use crate::cuttlefish::{self, Cvd, CvdCreateSpec};
use crate::error::ApiError;
use crate::gms::{self, GmsInstallResponse, GmsLiveStatus, GmsStatus, InstallOutcome};
use crate::util::{self, TempWorkspace};

/// Marker file written into an artifacts directory after a successful `cvd fetch`.
pub const FETCH_MARKER_FILE: &str = ".avmm-fetch.json";
const STATE_VERSION: u32 = 1;
const STATUS_POLL_INTERVAL: Duration = Duration::from_secs(1);
const BOOT_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Per-call timeout for lightweight adb/cvd queries (status, getprop, wait-for-device).
const QUICK_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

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
    pub outcomes: Vec<InstallOutcome>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    devices: Vec<DeviceRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FetchMarker {
    build: String,
    fetched_at: String,
}

/// Internal, fully validated description of a device to provision.
#[derive(Debug, Clone)]
struct ProvisionSpec {
    group_name: String,
    build: String,
    cpus: u32,
    memory_mb: u32,
    gpu_mode: String,
    snapshot_compatible: bool,
    refresh: bool,
    custom_paths: Option<(PathBuf, PathBuf)>,
    artifacts_dir: PathBuf,
    gms_bundle: Option<PathBuf>,
}

pub struct Manager {
    pub settings: Settings,
    cvd: Cvd,
    adb: Adb,
    devices: RwLock<HashMap<String, DeviceRecord>>,
    save_lock: Mutex<()>,
    fetch_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    device_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl Manager {
    /// Load persisted state (if any), clean stale temp files and build the manager.
    pub async fn init(settings: Settings) -> anyhow::Result<Arc<Self>> {
        settings
            .ensure_dirs()
            .with_context(|| format!("failed to create data dirs under {}", settings.data_dir.display()))?;

        // Upload/provisioning workspaces never survive a restart.
        let tmp_dir = settings.tmp_dir();
        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
        tokio::fs::create_dir_all(&tmp_dir)
            .await
            .with_context(|| format!("failed to create {}", tmp_dir.display()))?;

        let state_path = settings.state_file();
        let mut devices: HashMap<String, DeviceRecord> = HashMap::new();
        let mut dirty = false;

        if state_path.exists() {
            let bytes = tokio::fs::read(&state_path)
                .await
                .with_context(|| format!("failed to read {}", state_path.display()))?;
            if bytes.iter().any(|b| !b.is_ascii_whitespace()) {
                let state: PersistedState = serde_json::from_slice(&bytes)
                    .with_context(|| format!("failed to parse {}", state_path.display()))?;
                for mut record in state.devices {
                    if record.state == DeviceState::Creating {
                        // The provisioning task died with the previous server process.
                        record.state = DeviceState::Failed;
                        record.error = Some(
                            "service restarted while device was being provisioned; the device may be partially created"
                                .to_string(),
                        );
                        record.updated_at = util::now_rfc3339();
                        dirty = true;
                    }
                    devices.insert(record.id.clone(), record);
                }
            }
        }

        let manager = Arc::new(Self {
            cvd: Cvd::new(settings.cvd_bin.clone(), settings.cvd_home.clone()),
            adb: Adb::new(settings.adb_bin.clone(), settings.cvd_home.clone()),
            settings,
            devices: RwLock::new(devices),
            save_lock: Mutex::new(()),
            fetch_locks: Mutex::new(HashMap::new()),
            device_locks: Mutex::new(HashMap::new()),
        });

        if dirty {
            manager
                .save()
                .await
                .map_err(|e| anyhow::anyhow!(e.message()))?;
        }
        Ok(manager)
    }

    // ------------------------------------------------------------------
    // State helpers
    // ------------------------------------------------------------------

    async fn save(&self) -> Result<(), ApiError> {
        let _guard = self.save_lock.lock().await;
        let mut devices: Vec<DeviceRecord> = self.devices.read().await.values().cloned().collect();
        devices.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let state = PersistedState {
            version: STATE_VERSION,
            devices,
        };
        let bytes = serde_json::to_vec_pretty(&state)
            .map_err(|e| ApiError::Internal(format!("failed to serialize state: {e}")))?;
        let path = self.settings.state_file();
        let tmp = path.with_extension("json.tmp");
        tokio::fs::write(&tmp, &bytes).await.map_err(|e| {
            ApiError::Internal(format!("failed to write {}: {e}", tmp.display()))
        })?;
        tokio::fs::rename(&tmp, &path).await.map_err(|e| {
            ApiError::Internal(format!("failed to replace {}: {e}", path.display()))
        })?;
        Ok(())
    }

    /// Apply `f` to a device if it still exists, then persist. Returns false if the device
    /// was deleted concurrently. Persistence failures are logged (state is best-effort on
    /// disk, authoritative in memory).
    async fn mutate(&self, id: &str, f: impl FnOnce(&mut DeviceRecord)) -> bool {
        let changed = {
            let mut devices = self.devices.write().await;
            match devices.get_mut(id) {
                Some(record) => {
                    f(record);
                    record.updated_at = util::now_rfc3339();
                    true
                }
                None => false,
            }
        };
        if changed {
            if let Err(e) = self.save().await {
                tracing::error!(device = id, error = %e.message(), "failed to persist state");
            }
        }
        changed
    }

    async fn record_exists(&self, id: &str) -> bool {
        self.devices.read().await.contains_key(id)
    }

    pub async fn get(&self, id: &str) -> Option<DeviceRecord> {
        self.devices.read().await.get(id).cloned()
    }

    pub async fn list(&self) -> Vec<DeviceRecord> {
        let mut devices: Vec<DeviceRecord> = self.devices.read().await.values().cloned().collect();
        devices.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        devices
    }

    async fn fetch_lock(&self, artifacts_dir: &Path) -> Arc<Mutex<()>> {
        let key = util::path_string(artifacts_dir);
        let mut locks = self.fetch_locks.lock().await;
        Arc::clone(
            locks
                .entry(key)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    async fn device_lock(&self, id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.device_locks.lock().await;
        Arc::clone(
            locks
                .entry(id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    // ------------------------------------------------------------------
    // Create
    // ------------------------------------------------------------------

    /// Validate and create a device. With `wait` (the default) this runs provisioning to
    /// completion and returns `(record, true)`. With `wait=false` provisioning continues in
    /// a background task and `(record, false)` is returned immediately.
    pub async fn create_device(
        self: &Arc<Self>,
        req: CreateDeviceRequest,
    ) -> Result<(DeviceRecord, bool), ApiError> {
        let settings = &self.settings;

        let build = req
            .build
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| settings.default_build.clone());
        cuttlefish::validate_build_string(&build).map_err(ApiError::BadRequest)?;

        let gpu_mode = match req
            .gpu_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(mode) => mode.to_string(),
            // Snapshot-compatible crosvm instances require guest_swiftshader.
            None if req.snapshot_compatible => "guest_swiftshader".to_string(),
            None => settings.default_gpu_mode.clone(),
        };
        if !cuttlefish::is_valid_gpu_mode(&gpu_mode) {
            return Err(ApiError::BadRequest(format!(
                "invalid gpu_mode '{gpu_mode}'; valid modes: {}",
                cuttlefish::GPU_MODES.join(", ")
            )));
        }
        if req.snapshot_compatible && gpu_mode != "guest_swiftshader" {
            return Err(ApiError::BadRequest(
                "snapshot_compatible requires gpu_mode=guest_swiftshader (crosvm snapshot requirement)"
                    .to_string(),
            ));
        }

        let cpus = req.cpus.unwrap_or(settings.default_cpus);
        if !(1..=64).contains(&cpus) {
            return Err(ApiError::BadRequest(
                "cpus must be between 1 and 64".to_string(),
            ));
        }
        let memory_mb = req.memory_mb.unwrap_or(settings.default_memory_mb);
        if !(256..=262_144).contains(&memory_mb) {
            return Err(ApiError::BadRequest(
                "memory_mb must be between 256 and 262144".to_string(),
            ));
        }

        let name = match req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(n) if n.chars().count() > 120 => {
                return Err(ApiError::BadRequest(
                    "name must be at most 120 characters".to_string(),
                ));
            }
            Some(n) => Some(n.to_string()),
            None => None,
        };

        let custom_paths = match (
            req.host_path.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            req.product_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            (Some(host), product) => {
                let host = util::absolutize(Path::new(host));
                let product = product
                    .map(|p| util::absolutize(Path::new(p)))
                    .unwrap_or_else(|| host.clone());
                if !host.is_dir() {
                    return Err(ApiError::BadRequest(format!(
                        "host_path '{}' does not exist or is not a directory on the server",
                        host.display()
                    )));
                }
                if !product.is_dir() {
                    return Err(ApiError::BadRequest(format!(
                        "product_path '{}' does not exist or is not a directory on the server",
                        product.display()
                    )));
                }
                Some((host, product))
            }
            (None, Some(_)) => {
                return Err(ApiError::BadRequest(
                    "product_path requires host_path".to_string(),
                ));
            }
            (None, None) => None,
        };

        let gms_bundle_path = req
            .gms_bundle
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| util::absolutize(Path::new(s)))
            .or_else(|| settings.gms_bundle.clone());
        if let Some(bundle) = &gms_bundle_path {
            let meta = std::fs::metadata(bundle).map_err(|e| {
                ApiError::BadRequest(format!(
                    "gms_bundle '{}' is not accessible: {e}",
                    bundle.display()
                ))
            })?;
            if !(meta.is_dir() || (meta.is_file() && gms::is_zip_path(bundle))) {
                return Err(ApiError::BadRequest(format!(
                    "gms_bundle '{}' must be a directory or a .zip file",
                    bundle.display()
                )));
            }
        }

        let artifacts_dir = settings.artifacts_dir_for(&build);
        let id = uuid::Uuid::new_v4().to_string();
        let group_name = format!("avmm_{}", id.replace('-', ""));
        debug_assert!(cuttlefish::is_valid_group_name(&group_name));
        let now = util::now_rfc3339();

        let record = DeviceRecord {
            id: id.clone(),
            name,
            group_name: group_name.clone(),
            state: DeviceState::Creating,
            build: build.clone(),
            host_path: None,
            product_path: None,
            artifacts_dir: if custom_paths.is_none() {
                Some(util::path_string(&artifacts_dir))
            } else {
                None
            },
            gpu_mode: gpu_mode.clone(),
            cpus,
            memory_mb,
            snapshot_compatible: req.snapshot_compatible,
            adb_serial: None,
            boot_completed: false,
            group_created: false,
            gms: None,
            forked_from: None,
            gms_bundle: gms_bundle_path.as_ref().map(|p| util::path_string(p)),
            created_at: now.clone(),
            updated_at: now,
            ready_at: None,
            error: None,
            timings: Timings::default(),
        };

        let spec = ProvisionSpec {
            group_name,
            build,
            cpus,
            memory_mb,
            gpu_mode,
            snapshot_compatible: req.snapshot_compatible,
            refresh: req.refresh,
            custom_paths,
            artifacts_dir,
            gms_bundle: gms_bundle_path,
        };

        self.start_device(record, spec, req.wait.unwrap_or(true))
            .await
    }

    /// Insert a `creating` device record, persist it, then either provision it inline
    /// (`wait = true`) or continue in a background task (`wait = false`).
    async fn start_device(
        self: &Arc<Self>,
        record: DeviceRecord,
        spec: ProvisionSpec,
        wait: bool,
    ) -> Result<(DeviceRecord, bool), ApiError> {
        let id = record.id.clone();
        self.devices
            .write()
            .await
            .insert(id.clone(), record.clone());
        self.save().await?;

        if wait {
            let t0 = Instant::now();
            match self.run_provision(&id, &spec, t0).await {
                Ok(()) => match self.get(&id).await {
                    Some(record) => Ok((record, true)),
                    None => Err(ApiError::not_found(&id)),
                },
                Err(err) => {
                    if self.record_exists(&id).await {
                        Err(ApiError::ProvisionFailed {
                            device_id: id,
                            message: err.message(),
                        })
                    } else {
                        Err(err)
                    }
                }
            }
        } else {
            let manager = Arc::clone(self);
            let bg_id = id.clone();
            tokio::spawn(async move {
                let _ = manager.run_provision(&bg_id, &spec, Instant::now()).await;
            });
            Ok((record, false))
        }
    }

    /// Fork a device as a fresh, independent VM ("cold clone").
    ///
    /// Stock `cvd` can only restore a snapshot into the same instance group/instance id
    /// (snapshot metadata is tied to the source group), so a fork cannot inherit live RAM
    /// or on-disk app state. Instead the fork copies the build, resource limits, custom
    /// host/product paths and GMS bundle configuration into a new Cuttlefish group and
    /// boots it. `forked_from` records the source device id.
    pub async fn fork_device(
        self: &Arc<Self>,
        source_id: &str,
        req: ForkDeviceRequest,
    ) -> Result<(DeviceRecord, bool), ApiError> {
        let source = self
            .get(source_id)
            .await
            .ok_or_else(|| ApiError::not_found(source_id))?;
        match source.state {
            DeviceState::Running | DeviceState::Paused => {}
            DeviceState::Creating => {
                return Err(ApiError::Conflict(format!(
                    "device '{source_id}' is still being provisioned and cannot be forked yet"
                )))
            }
            DeviceState::Failed => {
                return Err(ApiError::Conflict(format!(
                    "device '{source_id}' failed provisioning and cannot be forked; delete it and start a new device"
                )))
            }
        }
        cuttlefish::validate_build_string(&source.build).map_err(ApiError::BadRequest)?;
        if !cuttlefish::is_valid_gpu_mode(&source.gpu_mode) {
            return Err(ApiError::BadRequest(format!(
                "source device has invalid gpu_mode '{}'",
                source.gpu_mode
            )));
        }

        // Devices created from custom host/product paths have `artifacts_dir == None`.
        let custom_paths = if source.artifacts_dir.is_none() {
            let host_raw = source.host_path.as_deref().ok_or_else(|| {
                ApiError::Conflict(format!(
                    "source device '{source_id}' has no recorded host_path to fork from"
                ))
            })?;
            let product_raw = source.product_path.as_deref().unwrap_or(host_raw);
            let host = util::absolutize(Path::new(host_raw));
            let product = util::absolutize(Path::new(product_raw));
            if !host.is_dir() {
                return Err(ApiError::BadRequest(format!(
                    "source device host_path '{}' no longer exists or is not a directory on the server",
                    host.display()
                )));
            }
            if !product.is_dir() {
                return Err(ApiError::BadRequest(format!(
                    "source device product_path '{}' no longer exists or is not a directory on the server",
                    product.display()
                )));
            }
            Some((host, product))
        } else {
            None
        };

        let gms_bundle_path = source.gms_bundle.as_deref().map(PathBuf::from);
        if let Some(bundle) = &gms_bundle_path {
            let meta = std::fs::metadata(bundle).map_err(|e| {
                ApiError::BadRequest(format!(
                    "source device gms_bundle '{}' is no longer accessible: {e}",
                    bundle.display()
                ))
            })?;
            if !(meta.is_dir() || (meta.is_file() && gms::is_zip_path(bundle))) {
                return Err(ApiError::BadRequest(format!(
                    "source device gms_bundle '{}' must be a directory or a .zip file",
                    bundle.display()
                )));
            }
        }

        let name = match req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(n) if n.chars().count() > 120 => {
                return Err(ApiError::BadRequest(
                    "name must be at most 120 characters".to_string(),
                ));
            }
            Some(n) => Some(n.to_string()),
            None => Some(default_fork_name(&source)),
        };

        let id = uuid::Uuid::new_v4().to_string();
        let group_name = format!("avmm_{}", id.replace('-', ""));
        debug_assert!(cuttlefish::is_valid_group_name(&group_name));
        let artifacts_dir = self.settings.artifacts_dir_for(&source.build);
        let now = util::now_rfc3339();

        let record = DeviceRecord {
            id: id.clone(),
            name,
            group_name: group_name.clone(),
            state: DeviceState::Creating,
            build: source.build.clone(),
            host_path: None,
            product_path: None,
            artifacts_dir: if custom_paths.is_none() {
                Some(util::path_string(&artifacts_dir))
            } else {
                None
            },
            gpu_mode: source.gpu_mode.clone(),
            cpus: source.cpus,
            memory_mb: source.memory_mb,
            snapshot_compatible: source.snapshot_compatible,
            adb_serial: None,
            boot_completed: false,
            group_created: false,
            gms: None,
            forked_from: Some(source.id.clone()),
            gms_bundle: gms_bundle_path.as_ref().map(|p| util::path_string(p)),
            created_at: now.clone(),
            updated_at: now,
            ready_at: None,
            error: None,
            timings: Timings::default(),
        };
        let spec = ProvisionSpec {
            group_name,
            build: source.build.clone(),
            cpus: source.cpus,
            memory_mb: source.memory_mb,
            gpu_mode: source.gpu_mode.clone(),
            snapshot_compatible: source.snapshot_compatible,
            refresh: false,
            custom_paths,
            artifacts_dir,
            gms_bundle: gms_bundle_path,
        };

        tracing::info!(
            device = id,
            source = source_id,
            group = %spec.group_name,
            "forking device as a fresh Cuttlefish instance group (cold clone)"
        );
        self.start_device(record, spec, req.wait.unwrap_or(true))
            .await
    }

    // ------------------------------------------------------------------
    // Pause / resume
    // ------------------------------------------------------------------

    /// Suspend a running device with `cvd --group_name=<group> suspend`. The guest is
    /// paused in crosvm; ADB operations are rejected until it is resumed. On failure the
    /// device stays `running` and an upstream error is returned.
    pub async fn pause_device(&self, id: &str) -> Result<DeviceRecord, ApiError> {
        let lock = self.device_lock(id).await;
        let _guard = lock.lock().await;
        let record = self
            .get(id)
            .await
            .ok_or_else(|| ApiError::not_found(id))?;
        match record.state {
            DeviceState::Running => {}
            DeviceState::Paused => {
                return Err(ApiError::Conflict(format!(
                    "device '{id}' is already paused"
                )))
            }
            other => {
                return Err(ApiError::Conflict(format!(
                    "device '{id}' cannot be paused (state: {}); only running devices can be paused",
                    other.as_str()
                )))
            }
        }

        self.cvd
            .suspend(&record.group_name, self.settings.command_timeout)
            .await
            .map_err(|e| {
                tracing::warn!(device = id, error = %e, "failed to suspend device");
                ApiError::Upstream(format!("failed to pause device '{id}': {e}"))
            })?;

        let updated = self
            .mutate(id, |record| {
                record.state = DeviceState::Paused;
                record.error = None;
            })
            .await;
        if !updated {
            return Err(ApiError::not_found(id));
        }
        tracing::info!(device = id, group = %record.group_name, "device paused");
        self.get(id).await.ok_or_else(|| ApiError::not_found(id))
    }

    /// Resume a paused device with `cvd --group_name=<group> resume`. On failure the
    /// device stays `paused` and an upstream error is returned.
    pub async fn resume_device(&self, id: &str) -> Result<DeviceRecord, ApiError> {
        let lock = self.device_lock(id).await;
        let _guard = lock.lock().await;
        let record = self
            .get(id)
            .await
            .ok_or_else(|| ApiError::not_found(id))?;
        match record.state {
            DeviceState::Paused => {}
            DeviceState::Running => {
                return Err(ApiError::Conflict(format!(
                    "device '{id}' is not paused"
                )))
            }
            other => {
                return Err(ApiError::Conflict(format!(
                    "device '{id}' cannot be resumed (state: {}); only paused devices can be resumed",
                    other.as_str()
                )))
            }
        }

        self.cvd
            .resume(&record.group_name, self.settings.command_timeout)
            .await
            .map_err(|e| {
                tracing::warn!(device = id, error = %e, "failed to resume device");
                ApiError::Upstream(format!("failed to resume device '{id}': {e}"))
            })?;

        let updated = self
            .mutate(id, |record| {
                record.state = DeviceState::Running;
                record.error = None;
            })
            .await;
        if !updated {
            return Err(ApiError::not_found(id));
        }
        tracing::info!(device = id, group = %record.group_name, "device resumed");
        self.get(id).await.ok_or_else(|| ApiError::not_found(id))
    }

    /// Run provisioning and, on failure, mark the device `failed` and clean up any
    /// Cuttlefish group that was created.
    async fn run_provision(
        self: &Arc<Self>,
        id: &str,
        spec: &ProvisionSpec,
        t0: Instant,
    ) -> Result<(), ApiError> {
        match self.provision_inner(id, spec, t0).await {
            Ok(()) => Ok(()),
            Err(err) => {
                let message = err.message();
                tracing::error!(
                    device = id,
                    group = %spec.group_name,
                    error = %message,
                    "device provisioning failed"
                );
                let mut needs_cleanup = false;
                let updated = self
                    .mutate(id, |record| {
                        if record.state != DeviceState::Running {
                            record.state = DeviceState::Failed;
                            record.error = Some(message.clone());
                            needs_cleanup = record.group_created;
                        }
                    })
                    .await;
                if updated && needs_cleanup {
                    match self
                        .cvd
                        .remove(&spec.group_name, self.settings.command_timeout)
                        .await
                    {
                        Ok(()) => {
                            self.mutate(id, |record| record.group_created = false)
                                .await;
                        }
                        Err(e) => tracing::warn!(
                            device = id,
                            error = %e,
                            "failed to remove Cuttlefish group of failed device; DELETE the device to retry"
                        ),
                    }
                }
                Err(err)
            }
        }
    }

    async fn provision_inner(
        &self,
        id: &str,
        spec: &ProvisionSpec,
        t0: Instant,
    ) -> Result<(), ApiError> {
        // ---------------- Phase 1: artifacts (cvd fetch or custom paths) ----------------
        let (host_path, product_path, fetch_ms) = match &spec.custom_paths {
            Some((host, product)) => (host.clone(), product.clone(), None),
            None => {
                let fetch_start = Instant::now();
                let lock = self.fetch_lock(&spec.artifacts_dir).await;
                let _fetch_guard = lock.lock().await;
                if spec.refresh || !fetch_marker_matches(&spec.artifacts_dir, &spec.build) {
                    let marker_path = spec.artifacts_dir.join(FETCH_MARKER_FILE);
                    // Drop the marker first so a failed refresh never looks like a cache hit.
                    let _ = std::fs::remove_file(&marker_path);
                    tracing::info!(
                        device = id,
                        build = %spec.build,
                        dir = %spec.artifacts_dir.display(),
                        "fetching Cuttlefish build with `cvd fetch` (this downloads a multi-GB image)"
                    );
                    self.cvd
                        .fetch(&spec.build, &spec.artifacts_dir, self.settings.fetch_timeout)
                        .await
                        .map_err(ApiError::Upstream)?;
                    let marker = FetchMarker {
                        build: spec.build.clone(),
                        fetched_at: util::now_rfc3339(),
                    };
                    let bytes = serde_json::to_vec_pretty(&marker)
                        .map_err(|e| ApiError::Internal(e.to_string()))?;
                    std::fs::write(&marker_path, bytes).map_err(|e| {
                        ApiError::Internal(format!(
                            "failed to write fetch marker {}: {e}",
                            marker_path.display()
                        ))
                    })?;
                }
                drop(_fetch_guard);
                let (host, product) = cuttlefish::resolve_cvd_paths(&spec.artifacts_dir);
                (host, product, Some(util::elapsed_ms(fetch_start)))
            }
        };
        if !self.record_exists(id).await {
            return Ok(());
        }
        let still = self
            .mutate(id, |record| {
                record.host_path = Some(util::path_string(&host_path));
                record.product_path = Some(util::path_string(&product_path));
                record.timings.fetch_ms = fetch_ms;
            })
            .await;
        if !still {
            return Ok(());
        }

        // ---------------- Phase 2: cvd create ----------------
        let create_start = Instant::now();
        let create_spec = CvdCreateSpec {
            host_path,
            product_path,
            cpus: spec.cpus,
            memory_mb: spec.memory_mb,
            gpu_mode: spec.gpu_mode.clone(),
            snapshot_compatible: spec.snapshot_compatible,
        };
        tracing::info!(
            device = id,
            group = %spec.group_name,
            "creating Cuttlefish device with `cvd create`"
        );
        self.cvd
            .create(&spec.group_name, &create_spec, self.settings.launch_timeout)
            .await
            .map_err(ApiError::Upstream)?;
        let create_ms = util::elapsed_ms(create_start);
        let still = self
            .mutate(id, |record| {
                record.group_created = true;
                record.timings.create_ms = Some(create_ms);
            })
            .await;
        if !still {
            // The device was deleted while `cvd create` was in flight: don't leak the group.
            let _ = self
                .cvd
                .remove(&spec.group_name, self.settings.command_timeout)
                .await;
            return Ok(());
        }

        // ---------------- Phase 3: wait for ADB serial + Android boot ----------------
        let boot_start = Instant::now();
        let boot_deadline = boot_start + self.settings.boot_timeout;
        let status_timeout = QUICK_COMMAND_TIMEOUT.min(self.settings.command_timeout);

        let serial = loop {
            if !self.record_exists(id).await {
                return Ok(());
            }
            match self.cvd.status(&spec.group_name, status_timeout).await {
                Ok(entries) => {
                    if let Some(serial) = cuttlefish::adb_serial_from_entries(&entries) {
                        break serial;
                    }
                    tracing::debug!(device = id, "`cvd status` has no adb_serial yet");
                }
                Err(e) => tracing::debug!(device = id, error = %e, "`cvd status` not ready yet"),
            }
            let left = util::remaining(boot_deadline, self.settings.boot_timeout);
            if left.is_zero() {
                return Err(ApiError::Upstream(format!(
                    "timed out after {}s waiting for `cvd status` to report an ADB serial for group {}",
                    self.settings.boot_timeout.as_secs(),
                    spec.group_name
                )));
            }
            tokio::time::sleep(STATUS_POLL_INTERVAL.min(left)).await;
        };

        if !self
            .mutate(id, |record| record.adb_serial = Some(serial.clone()))
            .await
        {
            return Ok(());
        }
        tracing::info!(device = id, serial = %serial, "ADB serial assigned; waiting for Android to boot");

        self.adb
            .wait_for_device(
                &serial,
                util::remaining(boot_deadline, self.settings.boot_timeout),
            )
            .await
            .map_err(ApiError::Upstream)?;

        loop {
            if !self.record_exists(id).await {
                return Ok(());
            }
            let left = util::remaining(boot_deadline, self.settings.boot_timeout);
            if left.is_zero() {
                return Err(ApiError::Upstream(format!(
                    "timed out after {}s waiting for sys.boot_completed=1 on {serial}",
                    self.settings.boot_timeout.as_secs()
                )));
            }
            match self
                .adb
                .is_boot_completed(&serial, QUICK_COMMAND_TIMEOUT.min(left))
                .await
            {
                Ok(true) => break,
                Ok(false) => {
                    tracing::debug!(device = id, "Android still booting (sys.boot_completed != 1)")
                }
                Err(e) => {
                    tracing::debug!(device = id, error = %e, "boot completion check failed; retrying")
                }
            }
            let left = util::remaining(boot_deadline, self.settings.boot_timeout);
            if !left.is_zero() {
                tokio::time::sleep(BOOT_POLL_INTERVAL.min(left)).await;
            }
        }

        let boot_ms = util::elapsed_ms(boot_start);
        let total_ms = util::elapsed_ms(t0);
        let still = self
            .mutate(id, |record| {
                record.boot_completed = true;
                record.state = DeviceState::Running;
                record.ready_at = Some(util::now_rfc3339());
                record.timings.boot_ms = Some(boot_ms);
                record.timings.total_ms = Some(total_ms);
                record.error = None;
            })
            .await;
        if !still {
            return Ok(());
        }
        tracing::info!(device = id, serial = %serial, boot_ms, total_ms, "Android device is running");

        // ---------------- Phase 4: optional GMS bundle from the create request ----------------
        if let Some(bundle) = &spec.gms_bundle {
            let source = format!("path:{}", bundle.display());
            // Reuse the same code path as POST /v1/devices/{id}/gms so state is persisted
            // identically. A GMS failure does not fail the already-running device.
            if let Err(e) = self.install_gms_from_path(id, bundle, source.clone()).await {
                let message = e.message();
                tracing::warn!(device = id, error = %message, "GMS bundle provisioning failed; device remains running");
                if !matches!(e, ApiError::NotFound(_)) {
                    self.mutate(id, |record| {
                        record.gms = Some(GmsStatus::failed(source.clone(), message.clone()));
                    })
                    .await;
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Delete
    // ------------------------------------------------------------------

    /// Remove a device record and stop/remove its Cuttlefish group. Cleanup failures are
    /// reported as warnings; the record is always removed so the caller can move on.
    pub async fn delete_device(&self, id: &str) -> Result<DeleteReport, ApiError> {
        let lock = self.device_lock(id).await;
        let _guard = lock.lock().await;

        let record = {
            let mut devices = self.devices.write().await;
            devices.remove(id).ok_or_else(|| ApiError::not_found(id))?
        };
        self.save().await?;

        let mut warnings = Vec::new();
        if record.group_created {
            if let Err(e) = self
                .cvd
                .stop(&record.group_name, self.settings.command_timeout)
                .await
            {
                warnings.push(e);
            }
            if let Err(e) = self
                .cvd
                .remove(&record.group_name, self.settings.command_timeout)
                .await
            {
                warnings.push(e);
            }
        }
        Ok(DeleteReport {
            device_id: id.to_string(),
            deleted: true,
            group_name: record.group_name,
            warnings,
        })
    }

    // ------------------------------------------------------------------
    // APK sideloading
    // ------------------------------------------------------------------

    /// Install one or more uploaded APK files on a running device. Files are grouped by
    /// manifest package; a package with several files (split APKs) is installed with
    /// `adb install-multiple`, single APKs with `adb install`.
    pub async fn install_apks(
        &self,
        id: &str,
        files: Vec<PathBuf>,
        grant_permissions: bool,
    ) -> Result<ApkInstallReport, ApiError> {
        if files.is_empty() {
            return Err(ApiError::BadRequest(
                "no APK files were uploaded (use multipart form field 'file')".to_string(),
            ));
        }
        let record = self.get(id).await.ok_or_else(|| ApiError::not_found(id))?;
        require_running(&record)?;

        let lock = self.device_lock(id).await;
        let _guard = lock.lock().await;
        let record = self.get(id).await.ok_or_else(|| ApiError::not_found(id))?;
        let serial = require_running(&record)?;

        let groups = apk::group_apks(&files);
        let outcomes = self
            .run_install_groups(&serial, &groups, grant_permissions)
            .await;
        let all_ok = outcomes.iter().all(|outcome| outcome.success);
        let error = outcomes.iter().find(|o| !o.success).map(|o| {
            format!(
                "failed to install {}: {}",
                o.package.as_deref().unwrap_or("<unknown package>"),
                o.output
            )
        });
        Ok(ApkInstallReport {
            device_id: id.to_string(),
            grant_permissions,
            all_ok,
            outcomes,
            error,
        })
    }

    async fn run_install_groups(
        &self,
        serial: &str,
        groups: &[apk::InstallGroup],
        grant_permissions: bool,
    ) -> Vec<InstallOutcome> {
        let mut outcomes = Vec::with_capacity(groups.len());
        for group in groups {
            let single = group.files.len() == 1;
            let method = if single { "install" } else { "install-multiple" };
            let result = if single {
                self.adb
                    .install(
                        serial,
                        &group.files[0],
                        grant_permissions,
                        self.settings.command_timeout,
                    )
                    .await
            } else {
                let refs: Vec<&Path> = group.files.iter().map(PathBuf::as_path).collect();
                self.adb
                    .install_multiple(serial, &refs, grant_permissions, self.settings.command_timeout)
                    .await
            };
            let (success, output) = match result {
                Ok(out) => (true, out),
                Err(e) => (false, e),
            };
            tracing::info!(
                serial,
                package = group.package.as_deref().unwrap_or("<unknown>"),
                method,
                success,
                "APK install finished"
            );
            outcomes.push(InstallOutcome {
                package: group.package.clone(),
                files: group
                    .files
                    .iter()
                    .map(|p| {
                        p.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| util::path_string(p))
                    })
                    .collect(),
                method: method.to_string(),
                success,
                output,
            });
        }
        outcomes
    }

    // ------------------------------------------------------------------
    // GMS bundle provisioning + status
    // ------------------------------------------------------------------

    /// Install a GMS bundle from a server-local directory or `.zip` file. Zips are
    /// extracted to a temporary workspace first (only `.apk` entries; safe paths).
    pub async fn install_gms_from_path(
        &self,
        id: &str,
        bundle_path: &Path,
        source: String,
    ) -> Result<GmsInstallResponse, ApiError> {
        let record = self.get(id).await.ok_or_else(|| ApiError::not_found(id))?;
        require_running(&record)?;

        let meta = std::fs::metadata(bundle_path).map_err(|e| {
            ApiError::BadRequest(format!(
                "GMS bundle '{}' is not accessible: {e}",
                bundle_path.display()
            ))
        })?;
        if meta.is_dir() {
            self.install_gms_from_dir(id, bundle_path, source).await
        } else if meta.is_file() && gms::is_zip_path(bundle_path) {
            let workspace = TempWorkspace::create(&self.settings.tmp_dir(), "gms").await?;
            gms::extract_gapps_zip(
                bundle_path,
                workspace.path(),
                gms::MAX_EXTRACTED_APK_BYTES,
            )?;
            self.install_gms_from_dir(id, workspace.path(), source).await
        } else {
            Err(ApiError::BadRequest(format!(
                "GMS bundle '{}' must be a directory or a .zip file",
                bundle_path.display()
            )))
        }
    }

    /// Extract APKs from `bundle_dir`, order GMS core -> GSF -> Play Store first, install
    /// them (granting runtime permissions), then query `pm list packages` for readiness.
    pub async fn install_gms_from_dir(
        &self,
        id: &str,
        bundle_dir: &Path,
        source: String,
    ) -> Result<GmsInstallResponse, ApiError> {
        let record = self.get(id).await.ok_or_else(|| ApiError::not_found(id))?;
        require_running(&record)?;

        let lock = self.device_lock(id).await;
        let _guard = lock.lock().await;
        let record = self.get(id).await.ok_or_else(|| ApiError::not_found(id))?;
        let serial = require_running(&record)?;

        let apks = gms::collect_apk_files(bundle_dir);
        if apks.is_empty() {
            return Err(ApiError::BadRequest(format!(
                "no .apk files found in GMS bundle at {}",
                bundle_dir.display()
            )));
        }
        let mut groups = apk::group_apks(&apks);
        gms::sort_groups_for_gms(&mut groups);

        tracing::info!(
            device = id,
            apk_files = apks.len(),
            packages = groups.len(),
            "installing GMS bundle"
        );
        let outcomes = self.run_install_groups(&serial, &groups, true).await;
        let installed = outcomes.iter().all(|o| o.success);
        let error = outcomes.iter().find(|o| !o.success).map(|o| {
            format!(
                "failed to install {}: {}",
                o.package.as_deref().unwrap_or("<unknown package>"),
                o.output
            )
        });

        let mut status = GmsStatus {
            installed,
            ready: false,
            source: Some(source),
            updated_at: util::now_rfc3339(),
            expected_packages: gms::expected_packages(),
            detected_packages: Vec::new(),
            missing_packages: gms::expected_packages(),
            outcomes,
            error,
            note: gms::GMS_NOTE.to_string(),
        };

        match self
            .adb
            .list_packages(&serial, self.settings.command_timeout)
            .await
        {
            Ok(packages) => {
                let (detected, missing) = gms::evaluate_expected(&packages);
                status.detected_packages = detected;
                status.ready = missing.is_empty();
                status.missing_packages = missing;
            }
            Err(e) => {
                tracing::warn!(device = id, error = %e, "could not query packages after GMS install")
            }
        }

        self.mutate(id, |record| record.gms = Some(status.clone()))
            .await;
        Ok(GmsInstallResponse {
            device_id: id.to_string(),
            status,
        })
    }

    /// Live GMS readiness check (`pm list packages`), plus the last stored install result.
    pub async fn gms_status(&self, id: &str) -> Result<GmsLiveStatus, ApiError> {
        let record = self.get(id).await.ok_or_else(|| ApiError::not_found(id))?;
        require_running(&record)?;

        let lock = self.device_lock(id).await;
        let _guard = lock.lock().await;
        let record = self.get(id).await.ok_or_else(|| ApiError::not_found(id))?;
        let serial = require_running(&record)?;

        let packages = self
            .adb
            .list_packages(&serial, self.settings.command_timeout)
            .await
            .map_err(|e| {
                ApiError::Upstream(format!("failed to list packages on device '{id}': {e}"))
            })?;
        let (detected, missing) = gms::evaluate_expected(&packages);
        Ok(GmsLiveStatus {
            device_id: id.to_string(),
            ready: missing.is_empty(),
            expected_packages: gms::expected_packages(),
            detected_packages: detected,
            missing_packages: missing,
            total_packages_on_device: packages.len(),
            stored: record.gms.clone(),
            note: gms::GMS_NOTE.to_string(),
        })
    }

    // ------------------------------------------------------------------
    // Screenshot
    // ------------------------------------------------------------------

    pub async fn screenshot(&self, id: &str, timeout: Duration) -> Result<Vec<u8>, ApiError> {
        let record = self.get(id).await.ok_or_else(|| ApiError::not_found(id))?;
        let serial = require_running(&record)?;
        self.adb
            .screenshot(&serial, timeout)
            .await
            .map_err(ApiError::Upstream)
    }
}

/// A device is ready for adb operations only after `Running` with a known serial.
fn require_running(record: &DeviceRecord) -> Result<String, ApiError> {
    if record.state == DeviceState::Paused {
        return Err(ApiError::Conflict(format!(
            "device '{}' is paused; resume it first",
            record.id
        )));
    }
    if record.state != DeviceState::Running || !record.boot_completed {
        return Err(ApiError::Conflict(format!(
            "device '{}' is not running (state: {})",
            record.id,
            record.state.as_str()
        )));
    }
    record
        .adb_serial
        .clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            ApiError::Conflict(format!("device '{}' has no ADB serial yet", record.id))
        })
}

fn default_fork_name(source: &DeviceRecord) -> String {
    let base = source
        .name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| {
            let short: String = source.id.chars().take(8).collect();
            format!("VM {short}")
        });
    let suffix = " fork";
    let max_base = 120usize.saturating_sub(suffix.chars().count());
    let base: String = base.trim().chars().take(max_base).collect();
    format!("{base}{suffix}")
}

fn fetch_marker_matches(artifacts_dir: &Path, build: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(artifacts_dir.join(FETCH_MARKER_FILE)) else {
        return false;
    };
    match serde_json::from_str::<FetchMarker>(&text) {
        Ok(marker) => marker.build == build,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_running_checks_state_and_serial() {
        let mut record = DeviceRecord {
            id: "id1".into(),
            name: None,
            group_name: "avmm_1".into(),
            state: DeviceState::Creating,
            build: "b/t".into(),
            host_path: None,
            product_path: None,
            artifacts_dir: None,
            gpu_mode: "guest_swiftshader".into(),
            cpus: 2,
            memory_mb: 2048,
            snapshot_compatible: false,
            adb_serial: None,
            boot_completed: false,
            group_created: false,
            gms: None,
            forked_from: None,
            gms_bundle: None,
            created_at: "t".into(),
            updated_at: "t".into(),
            ready_at: None,
            error: None,
            timings: Timings::default(),
        };
        assert!(matches!(require_running(&record), Err(ApiError::Conflict(_))));

        record.state = DeviceState::Running;
        record.boot_completed = true;
        assert!(matches!(require_running(&record), Err(ApiError::Conflict(_))));

        record.adb_serial = Some("127.0.0.1:6521".into());
        assert_eq!(require_running(&record).unwrap(), "127.0.0.1:6521");

        record.state = DeviceState::Paused;
        let paused = require_running(&record).unwrap_err();
        assert!(matches!(paused, ApiError::Conflict(_)));
        assert!(paused.to_string().contains("paused"));

        record.state = DeviceState::Failed;
        assert!(matches!(require_running(&record), Err(ApiError::Conflict(_))));
        assert_eq!(DeviceState::Paused.as_str(), "paused");
    }

    #[test]
    fn default_fork_name_is_bounded_and_descriptive() {
        let mut record = DeviceRecord {
            id: "0123456789abcdef".into(),
            name: Some("primary".into()),
            group_name: "avmm_1".into(),
            state: DeviceState::Running,
            build: "b/t".into(),
            host_path: None,
            product_path: None,
            artifacts_dir: None,
            gpu_mode: "guest_swiftshader".into(),
            cpus: 2,
            memory_mb: 2048,
            snapshot_compatible: false,
            adb_serial: None,
            boot_completed: true,
            group_created: true,
            gms: None,
            forked_from: None,
            gms_bundle: None,
            created_at: "t".into(),
            updated_at: "t".into(),
            ready_at: None,
            error: None,
            timings: Timings::default(),
        };
        assert_eq!(default_fork_name(&record), "primary fork");
        record.name = None;
        assert_eq!(default_fork_name(&record), "VM 01234567 fork");
        record.name = Some("x".repeat(200));
        let long = default_fork_name(&record);
        assert_eq!(long.chars().count(), 120);
        assert!(long.ends_with(" fork"));
    }

    #[test]
    fn fetch_marker_requires_match() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!fetch_marker_matches(dir.path(), "branch/target"));
        std::fs::write(
            dir.path().join(FETCH_MARKER_FILE),
            r#"{"build":"branch/target","fetched_at":"now"}"#,
        )
        .unwrap();
        assert!(fetch_marker_matches(dir.path(), "branch/target"));
        assert!(!fetch_marker_matches(dir.path(), "branch/other"));
        std::fs::write(dir.path().join(FETCH_MARKER_FILE), "not json").unwrap();
        assert!(!fetch_marker_matches(dir.path(), "branch/target"));
    }
}
