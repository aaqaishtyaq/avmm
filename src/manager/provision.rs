//! Device provisioning pipeline: artifact resolution, instance creation and boot.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::cuttlefish::{self, CvdCreateSpec};
use crate::device::{CustomPaths, DeviceState};
use crate::error::ApiError;
use crate::gms::GmsStatus;
use crate::util;

use super::{Manager, ProvisionSpec};

/// Marker file written into an artifacts directory after a successful `cvd fetch`.
pub const FETCH_MARKER_FILE: &str = ".avmm-fetch.json";
const STATUS_POLL_INTERVAL: Duration = Duration::from_secs(1);
const BOOT_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Per-call timeout for lightweight adb/cvd queries (status, getprop, wait-for-device).
const QUICK_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Serialize, Deserialize)]
struct FetchMarker {
    build: String,
    fetched_at: String,
}

/// Host and product images resolved for `cvd create`, plus fetch timing when fetched.
struct ResolvedArtifacts {
    host_path: PathBuf,
    product_path: PathBuf,
    fetch_ms: Option<u64>,
}

impl Manager {
    /// Run provisioning and, on failure, mark the device `failed` and clean up any
    /// Cuttlefish group that was created.
    pub(super) async fn run_provision(
        &self,
        id: &str,
        spec: &ProvisionSpec,
        t0: Instant,
    ) -> Result<(), ApiError> {
        self.ensure_tool_execution("device provisioning")?;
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
        let artifacts = self.resolve_artifacts(id, spec).await?;
        if !self
            .mutate(id, |record| {
                record.host_path = Some(util::path_string(&artifacts.host_path));
                record.product_path = Some(util::path_string(&artifacts.product_path));
                record.timings.fetch_ms = artifacts.fetch_ms;
            })
            .await
        {
            return Ok(());
        }

        // ---------------- Phase 2: cvd create ----------------
        self.create_instance(id, spec, &artifacts).await?;
        if !self.record_exists(id).await {
            return Ok(());
        }

        // ---------------- Phase 3: wait for ADB serial + Android boot ----------------
        let boot_start = Instant::now();
        let boot_deadline = boot_start + self.settings.boot_timeout;
        let Some(serial) = self.wait_for_serial(id, spec, boot_deadline).await? else {
            return Ok(());
        };
        tracing::info!(device = id, serial = %serial, "ADB serial assigned; waiting for Android to boot");

        self.wait_for_boot(id, &serial, boot_deadline).await?;
        let boot_ms = util::elapsed_ms(boot_start);
        let total_ms = util::elapsed_ms(t0);
        if !self.mark_running(id, boot_ms, total_ms).await {
            return Ok(());
        }
        tracing::info!(device = id, serial = %serial, boot_ms, total_ms, "Android device is running");

        // ---------------- Phase 4: optional GMS bundle from the create request ----------------
        self.install_configured_gms(id, spec).await;
        Ok(())
    }

    /// Resolve host/product image paths: reuse custom paths, or `cvd fetch` into the
    /// per-build artifact cache (serialized by a per-build lock and guarded by a marker).
    async fn resolve_artifacts(
        &self,
        id: &str,
        spec: &ProvisionSpec,
    ) -> Result<ResolvedArtifacts, ApiError> {
        if let Some(CustomPaths { host, product }) = &spec.custom_paths {
            return Ok(ResolvedArtifacts {
                host_path: host.clone(),
                product_path: product.clone(),
                fetch_ms: None,
            });
        }

        let fetch_start = Instant::now();
        let lock = self.fetch_lock(&spec.artifacts_dir).await;
        let _fetch_guard = lock.lock().await;
        if spec.refresh || !fetch_marker_matches(&spec.artifacts_dir, &spec.build) {
            self.fetch_artifacts(id, spec).await?;
        }
        drop(_fetch_guard);
        let (host_path, product_path) = cuttlefish::resolve_cvd_paths(&spec.artifacts_dir);
        Ok(ResolvedArtifacts {
            host_path,
            product_path,
            fetch_ms: Some(util::elapsed_ms(fetch_start)),
        })
    }

    async fn fetch_artifacts(&self, id: &str, spec: &ProvisionSpec) -> Result<(), ApiError> {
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
        let bytes =
            serde_json::to_vec_pretty(&marker).map_err(|e| ApiError::Internal(e.to_string()))?;
        std::fs::write(&marker_path, bytes).map_err(|e| {
            ApiError::Internal(format!(
                "failed to write fetch marker {}: {e}",
                marker_path.display()
            ))
        })
    }

    /// Run `cvd create` for the provisioned device and record the created group. If the
    /// device was deleted while `cvd create` was in flight, remove the leaked group.
    async fn create_instance(
        &self,
        id: &str,
        spec: &ProvisionSpec,
        artifacts: &ResolvedArtifacts,
    ) -> Result<(), ApiError> {
        let create_start = Instant::now();
        let create_spec = CvdCreateSpec {
            host_path: artifacts.host_path.clone(),
            product_path: artifacts.product_path.clone(),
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
        }
        Ok(())
    }

    /// Poll `cvd status --print` until it reports an ADB serial. Returns `None` when the
    /// device record was deleted while waiting.
    async fn wait_for_serial(
        &self,
        id: &str,
        spec: &ProvisionSpec,
        boot_deadline: Instant,
    ) -> Result<Option<String>, ApiError> {
        let status_timeout = QUICK_COMMAND_TIMEOUT.min(self.settings.command_timeout);
        loop {
            if !self.record_exists(id).await {
                return Ok(None);
            }
            match self.cvd.status(&spec.group_name, status_timeout).await {
                Ok(entries) => {
                    if let Some(serial) = cuttlefish::adb_serial_from_entries(&entries) {
                        let still = self
                            .mutate(id, |record| record.adb_serial = Some(serial.clone()))
                            .await;
                        return Ok(still.then_some(serial));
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
        }
    }

    /// Wait for adb to see the device, then poll `sys.boot_completed` until Android
    /// finishes booting or the deadline passes.
    async fn wait_for_boot(
        &self,
        id: &str,
        serial: &str,
        boot_deadline: Instant,
    ) -> Result<(), ApiError> {
        self.adb
            .wait_for_device(
                serial,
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
                .is_boot_completed(serial, QUICK_COMMAND_TIMEOUT.min(left))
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
        Ok(())
    }

    /// Mark the device `running` and record boot timings. Returns false when the record
    /// was deleted concurrently.
    async fn mark_running(&self, id: &str, boot_ms: u64, total_ms: u64) -> bool {
        self.mutate(id, |record| {
            record.boot_completed = true;
            record.state = DeviceState::Running;
            record.ready_at = Some(util::now_rfc3339());
            record.timings.boot_ms = Some(boot_ms);
            record.timings.total_ms = Some(total_ms);
            record.error = None;
        })
        .await
    }

    /// Install the GMS bundle requested at create/fork time, reusing the same code path
    /// as `POST /v1/devices/{id}/gms`. A GMS failure does not fail the running device.
    async fn install_configured_gms(&self, id: &str, spec: &ProvisionSpec) {
        let Some(bundle) = &spec.gms_bundle else {
            return;
        };
        let source = format!("path:{}", bundle.display());
        if let Err(e) = self.install_gms_from_path(id, bundle, source.clone()).await {
            let message = e.message();
            tracing::warn!(
                device = id,
                error = %message,
                "GMS bundle provisioning failed; device remains running"
            );
            if !matches!(e, ApiError::NotFound(_)) {
                self.mutate(id, |record| {
                    record.gms = Some(GmsStatus::failed(source.clone(), message.clone()));
                })
                .await;
            }
        }
    }
}

fn fetch_marker_matches(artifacts_dir: &std::path::Path, build: &str) -> bool {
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
