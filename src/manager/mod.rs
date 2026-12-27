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
use crate::config::Settings;
use crate::cuttlefish::{self, Cvd};
use crate::device::{
    gms_bundle_from_request, gms_bundle_from_source, normalize_name, resolve_gpu_mode,
    validate_cpus, validate_gpu_mode, validate_memory_mb, CreateDeviceRequest, CustomPaths,
    DeleteReport, DeviceRecord, DeviceState, ForkDeviceRequest, Timings,
};
use crate::error::ApiError;
use crate::util;

mod install;
mod provision;

pub use provision::FETCH_MARKER_FILE;

const STATE_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct PersistedState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    devices: Vec<DeviceRecord>,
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
    custom_paths: Option<CustomPaths>,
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
            cvd: Cvd::new(
                settings.cvd_bin.clone(),
                settings.cvd_home.clone(),
                settings.host_policy,
            ),
            adb: Adb::new(
                settings.adb_bin.clone(),
                settings.cvd_home.clone(),
                settings.host_policy,
            ),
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

    /// Fail fast before any Cuttlefish/adb work on hosts where device tools must not run.
    pub(crate) fn ensure_tool_execution(&self, operation: &str) -> Result<(), ApiError> {
        self.settings
            .host_policy
            .check(operation)
            .map_err(ApiError::UnsupportedHost)
    }

    /// Fetch a device record and verify it is `running` with an ADB serial.
    async fn running_serial(&self, id: &str) -> Result<String, ApiError> {
        self.ensure_tool_execution("device operations")?;
        self.get(id)
            .await
            .ok_or_else(|| ApiError::not_found(id))?
            .require_running()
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
        self.ensure_tool_execution("device creation")?;
        let settings = &self.settings;

        let build = req
            .build
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| settings.default_build.clone());
        cuttlefish::validate_build_string(&build).map_err(ApiError::BadRequest)?;

        let gpu_mode = resolve_gpu_mode(
            req.gpu_mode.as_deref(),
            req.snapshot_compatible,
            &settings.default_gpu_mode,
        )?;

        let cpus = req.cpus.unwrap_or(settings.default_cpus);
        validate_cpus(cpus)?;
        let memory_mb = req.memory_mb.unwrap_or(settings.default_memory_mb);
        validate_memory_mb(memory_mb)?;

        let name = normalize_name(req.name.as_deref())?;
        let custom_paths =
            CustomPaths::from_request(req.host_path.as_deref(), req.product_path.as_deref())?;
        let gms_bundle_path =
            gms_bundle_from_request(req.gms_bundle.as_deref(), settings.gms_bundle.as_deref())?;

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
        self.ensure_tool_execution("device provisioning")?;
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
        self.ensure_tool_execution("device forking")?;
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
        validate_gpu_mode(&source.gpu_mode).map_err(|_| {
            ApiError::BadRequest(format!(
                "source device has invalid gpu_mode '{}'",
                source.gpu_mode
            ))
        })?;

        // Devices created from custom host/product paths have `artifacts_dir == None`.
        let custom_paths = CustomPaths::from_source(source_id, &source)?;
        let gms_bundle_path = gms_bundle_from_source(&source)?;

        let name = normalize_name(req.name.as_deref())?
            .or_else(|| Some(default_fork_name(&source)));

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
        self.ensure_tool_execution("pausing devices")?;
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
        self.ensure_tool_execution("resuming devices")?;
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

    // ------------------------------------------------------------------
    // Delete
    // ------------------------------------------------------------------

    /// Remove a device record and stop/remove its Cuttlefish group. Cleanup failures are
    /// reported as warnings; the record is always removed so the caller can move on.
    pub async fn delete_device(&self, id: &str) -> Result<DeleteReport, ApiError> {
        self.ensure_tool_execution("device deletion")?;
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
    // Screenshot
    // ------------------------------------------------------------------

    pub async fn screenshot(&self, id: &str, timeout: Duration) -> Result<Vec<u8>, ApiError> {
        self.ensure_tool_execution("capturing screenshots")?;
        let serial = self.running_serial(id).await?;
        self.adb
            .screenshot(&serial, timeout)
            .await
            .map_err(ApiError::Upstream)
    }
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
