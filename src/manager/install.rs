//! APK sideloading and GMS bundle installation on a running device.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::adb::Adb;
use crate::apk;
use crate::device::ApkInstallReport;
use crate::error::ApiError;
use crate::gms::{self, GmsInstallResponse, GmsLiveStatus, GmsStatus, InstallOutcome};
use crate::util::{self, TempWorkspace};

use super::Manager;

/// Aggregate result of one batch of ADB install commands.
struct InstallSummary {
    outcomes: Vec<InstallOutcome>,
    all_ok: bool,
    error: Option<String>,
}

impl InstallSummary {
    fn from_outcomes(outcomes: Vec<InstallOutcome>) -> Self {
        let error = outcomes.iter().find(|o| !o.success).map(failure_message);
        Self {
            all_ok: error.is_none(),
            outcomes,
            error,
        }
    }
}

fn failure_message(outcome: &InstallOutcome) -> String {
    format!(
        "failed to install {}: {}",
        outcome.package.as_deref().unwrap_or("<unknown package>"),
        outcome.output
    )
}

impl Manager {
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
        self.ensure_tool_execution("APK installation")?;
        if files.is_empty() {
            return Err(ApiError::BadRequest(
                "no APK files were uploaded (use multipart form field 'file')".to_string(),
            ));
        }
        self.running_serial(id).await?;

        let lock = self.device_lock(id).await;
        let _guard = lock.lock().await;
        let serial = self.running_serial(id).await?;

        let groups = apk::group_apks(&files);
        let summary = InstallSummary::from_outcomes(
            run_install_groups(
                &self.adb,
                self.settings.command_timeout,
                &serial,
                &groups,
                grant_permissions,
            )
            .await,
        );
        Ok(ApkInstallReport {
            device_id: id.to_string(),
            grant_permissions,
            all_ok: summary.all_ok,
            outcomes: summary.outcomes,
            error: summary.error,
        })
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
        self.ensure_tool_execution("GMS installation")?;
        self.running_serial(id).await?;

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
        self.ensure_tool_execution("GMS installation")?;
        self.running_serial(id).await?;

        let lock = self.device_lock(id).await;
        let _guard = lock.lock().await;
        let serial = self.running_serial(id).await?;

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
        let InstallSummary {
            outcomes,
            all_ok: installed,
            error,
        } = InstallSummary::from_outcomes(
            run_install_groups(
                &self.adb,
                self.settings.command_timeout,
                &serial,
                &groups,
                true,
            )
            .await,
        );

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
        self.ensure_tool_execution("GMS status checks")?;
        self.running_serial(id).await?;

        let lock = self.device_lock(id).await;
        let _guard = lock.lock().await;
        let record = self.get(id).await.ok_or_else(|| ApiError::not_found(id))?;
        let serial = record.require_running()?;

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
}

/// Run one `adb install` / `adb install-multiple` per APK group and collect outcomes.
async fn run_install_groups(
    adb: &Adb,
    timeout: Duration,
    serial: &str,
    groups: &[apk::InstallGroup],
    grant_permissions: bool,
) -> Vec<InstallOutcome> {
    let mut outcomes = Vec::with_capacity(groups.len());
    for group in groups {
        let single = group.files.len() == 1;
        let method = if single { "install" } else { "install-multiple" };
        let result = if single {
            adb.install(serial, &group.files[0], grant_permissions, timeout)
                .await
        } else {
            let refs: Vec<&Path> = group.files.iter().map(PathBuf::as_path).collect();
            adb.install_multiple(serial, &refs, grant_permissions, timeout)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(package: Option<&str>, success: bool, output: &str) -> InstallOutcome {
        InstallOutcome {
            package: package.map(str::to_string),
            files: vec!["base.apk".to_string()],
            method: "install".to_string(),
            success,
            output: output.to_string(),
        }
    }

    #[test]
    fn install_summary_collects_success_and_first_failure() {
        let ok = InstallSummary::from_outcomes(vec![outcome(
            Some("com.example"),
            true,
            "Success",
        )]);
        assert!(ok.all_ok);
        assert_eq!(ok.error, None);

        let failed = InstallSummary::from_outcomes(vec![
            outcome(Some("com.example"), true, "Success"),
            outcome(None, false, "Failure [INSTALL_FAILED]"),
            outcome(Some("com.other"), false, "boom"),
        ]);
        assert!(!failed.all_ok);
        assert_eq!(
            failed.error.as_deref(),
            Some("failed to install <unknown package>: Failure [INSTALL_FAILED]")
        );
        assert_eq!(failed.outcomes.len(), 3);
    }

    #[test]
    fn install_summary_of_empty_batch_is_ok() {
        let summary = InstallSummary::from_outcomes(Vec::new());
        assert!(summary.all_ok);
        assert!(summary.error.is_none());
        assert!(summary.outcomes.is_empty());
    }
}
