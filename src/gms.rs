//! Google Mobile Services (GMS / "GApps") bundle handling.
//!
//! Official AOSP Cuttlefish images do **not** include Google apps or Play services, and
//! Google does not publish a public GMS Cuttlefish target. AVMM therefore supports two
//! provisioning paths:
//!
//! 1. Bring-your-own GMS-baked image: pass `host_path` / `product_path` when creating a
//!    device (e.g. an internal/partner Cuttlefish build with GMS in the system image).
//! 2. GApps bundle: upload (or point at) a zip/directory of GMS APKs; AVMM orders GMS
//!    core, GSF and Play Store first and installs split packages with
//!    `adb install-multiple -r -g`.
//!
//! Installing GMS as ordinary user apps only gives partial functionality: privileged
//! permissions, GSF backing and Play Integrity need the apps baked into the system image.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::apk::InstallGroup;
use crate::error::ApiError;
use crate::util::now_rfc3339;

/// Google Play services (GMS core).
pub const GMS_CORE: &str = "com.google.android.gms";
/// Google Services Framework.
pub const GSF: &str = "com.google.android.gsf";
/// Google Play Store.
pub const VENDING: &str = "com.android.vending";

/// Packages AVMM checks for when reporting GMS readiness, in install/priority order.
pub const EXPECTED_PACKAGES: &[&str] = &[GMS_CORE, GSF, VENDING];

/// Hard cap for APK data extracted from a GMS zip (zip-bomb guard).
pub const MAX_EXTRACTED_APK_BYTES: u64 = 8 * 1024 * 1024 * 1024;

pub const GMS_NOTE: &str = "GMS APKs from a GApps bundle are installed as ordinary user apps \
(adb install-multiple -r -g). They do not get privileged permissions, GSF backing or Play \
Integrity, so Google services may be partially functional or fail. Fully working GMS requires \
a GMS-provisioned Cuttlefish image (partner/internal build) supplied via host_path/product_path.";

/// Priority used to order package installs for a GMS bundle.
pub fn install_priority(package: Option<&str>) -> u8 {
    match package {
        Some(GMS_CORE) => 0,
        Some(GSF) => 1,
        Some(VENDING) => 2,
        Some(_) => 10,
        None => 20,
    }
}

/// Order groups so GMS core, GSF and Play Store are installed before everything else.
pub fn sort_groups_for_gms(groups: &mut [InstallGroup]) {
    groups.sort_by(|a, b| {
        let ka = (
            install_priority(a.package.as_deref()),
            a.package.clone().unwrap_or_default(),
            a.files.first().map(|p| p.to_string_lossy().into_owned()),
        );
        let kb = (
            install_priority(b.package.as_deref()),
            b.package.clone().unwrap_or_default(),
            b.files.first().map(|p| p.to_string_lossy().into_owned()),
        );
        ka.cmp(&kb)
    });
}

/// Compare a live package list against [`EXPECTED_PACKAGES`].
/// Returns `(detected_expected, missing_expected)`, both in priority order.
pub fn evaluate_expected(packages: &[String]) -> (Vec<String>, Vec<String>) {
    let installed: BTreeSet<&str> = packages.iter().map(String::as_str).collect();
    let detected = EXPECTED_PACKAGES
        .iter()
        .filter(|pkg| installed.contains(**pkg))
        .map(|pkg| pkg.to_string())
        .collect();
    let missing = EXPECTED_PACKAGES
        .iter()
        .filter(|pkg| !installed.contains(**pkg))
        .map(|pkg| pkg.to_string())
        .collect();
    (detected, missing)
}

pub fn expected_packages() -> Vec<String> {
    EXPECTED_PACKAGES.iter().map(|p| p.to_string()).collect()
}

pub fn is_zip_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("zip"))
        .unwrap_or(false)
}

fn is_apk_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("apk"))
        .unwrap_or(false)
}

/// Recursively collect `.apk` files under `root` (sorted, no symlink traversal).
pub fn collect_apk_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_apk_files_inner(root, 0, &mut out);
    out.sort();
    out
}

fn collect_apk_files_inner(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 12 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for path in paths {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_apk_files_inner(&path, depth + 1, out);
        } else if meta.is_file() && is_apk_path(&path) {
            out.push(path);
        }
    }
}

/// Extract `.apk` entries from a GApps zip into `dest_dir`, preserving relative paths.
///
/// Safety: entries with unsafe paths are skipped, symlinks/dirs/non-APK files are skipped,
/// and extraction stops with `PayloadTooLarge` once `max_total_bytes` of APK data would be
/// exceeded.
pub fn extract_gapps_zip(
    zip_path: &Path,
    dest_dir: &Path,
    max_total_bytes: u64,
) -> Result<usize, ApiError> {
    let file = File::open(zip_path).map_err(|e| {
        ApiError::BadRequest(format!(
            "cannot open GMS bundle {}: {e}",
            zip_path.display()
        ))
    })?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| {
        ApiError::BadRequest(format!(
            "GMS bundle {} is not a valid zip: {e}",
            zip_path.display()
        ))
    })?;

    std::fs::create_dir_all(dest_dir).map_err(|e| {
        ApiError::Internal(format!(
            "failed to create bundle dir {}: {e}",
            dest_dir.display()
        ))
    })?;

    let mut extracted = 0usize;
    let mut total_bytes: u64 = 0;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| ApiError::BadRequest(format!("corrupt zip entry in {}: {e}", zip_path.display())))?;
        if entry.is_dir() {
            continue;
        }
        let Some(rel) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
            // Path traversal attempt (absolute or `..`): skip.
            continue;
        };
        if rel
            .components()
            .any(|c| matches!(c, Component::Normal(name) if name == "__MACOSX" || name == ".DS_Store"))
        {
            continue;
        }
        if !is_apk_path(&rel) {
            continue;
        }
        let out_path = dest_dir.join(&rel);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                ApiError::Internal(format!("failed to create {}: {e}", parent.display()))
            })?;
        }
        let mut out = File::create(&out_path).map_err(|e| {
            ApiError::Internal(format!("failed to create {}: {e}", out_path.display()))
        })?;
        let remaining = max_total_bytes.saturating_sub(total_bytes);
        let mut limited = (&mut entry).take(remaining + 1);
        let copied = io::copy(&mut limited, &mut out).map_err(|e| {
            ApiError::Internal(format!(
                "failed to extract {} from {}: {e}",
                rel.display(),
                zip_path.display()
            ))
        })?;
        total_bytes = total_bytes.saturating_add(copied);
        if total_bytes > max_total_bytes {
            let _ = std::fs::remove_file(&out_path);
            return Err(ApiError::PayloadTooLarge(format!(
                "GMS bundle expands to more than {} MiB of APKs",
                max_total_bytes / (1024 * 1024)
            )));
        }
        extracted += 1;
    }
    Ok(extracted)
}

/// One `adb install` / `adb install-multiple` attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallOutcome {
    pub package: Option<String>,
    pub files: Vec<String>,
    /// `"install"` or `"install-multiple"`.
    pub method: String,
    pub success: bool,
    pub output: String,
}

/// Persisted GMS provisioning status for a device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GmsStatus {
    /// Every install command in the bundle succeeded.
    pub installed: bool,
    /// All [`EXPECTED_PACKAGES`] were detected on the device after installing.
    pub ready: bool,
    pub source: Option<String>,
    pub updated_at: String,
    pub expected_packages: Vec<String>,
    pub detected_packages: Vec<String>,
    pub missing_packages: Vec<String>,
    pub outcomes: Vec<InstallOutcome>,
    pub error: Option<String>,
    pub note: String,
}

impl GmsStatus {
    /// Status recorded when the bundle could not even be installed.
    pub fn failed(source: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            installed: false,
            ready: false,
            source: Some(source.into()),
            updated_at: now_rfc3339(),
            expected_packages: expected_packages(),
            detected_packages: Vec::new(),
            missing_packages: expected_packages(),
            outcomes: Vec::new(),
            error: Some(message.into()),
            note: GMS_NOTE.to_string(),
        }
    }
}

/// Response body of `POST /v1/devices/{id}/gms` (status fields flattened at top level).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GmsInstallResponse {
    pub device_id: String,
    #[serde(flatten)]
    pub status: GmsStatus,
}

/// Response body of `GET /v1/devices/{id}/gms` (live check + last stored install).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GmsLiveStatus {
    pub device_id: String,
    pub ready: bool,
    pub expected_packages: Vec<String>,
    pub detected_packages: Vec<String>,
    pub missing_packages: Vec<String>,
    pub total_packages_on_device: usize,
    pub stored: Option<GmsStatus>,
    pub note: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::Path;

    fn group(package: Option<&str>, file: &str) -> InstallGroup {
        InstallGroup {
            package: package.map(|s| s.to_string()),
            files: vec![PathBuf::from(file)],
        }
    }

    #[test]
    fn evaluate_expected_reports_detected_and_missing() {
        let installed = vec![
            "com.android.vending".to_string(),
            "com.example.app".to_string(),
            "com.google.android.gms".to_string(),
        ];
        let (detected, missing) = evaluate_expected(&installed);
        assert_eq!(
            detected,
            vec!["com.google.android.gms", "com.android.vending"]
        );
        assert_eq!(missing, vec!["com.google.android.gsf"]);

        let all: Vec<String> = EXPECTED_PACKAGES.iter().map(|s| s.to_string()).collect();
        let (detected, missing) = evaluate_expected(&all);
        assert_eq!(detected, expected_packages());
        assert!(missing.is_empty());
    }

    #[test]
    fn gms_order_puts_core_first_then_gsf_then_vending() {
        let mut groups = vec![
            group(Some("com.other.zeta"), "/z.apk"),
            group(Some("com.android.vending"), "/v.apk"),
            group(None, "/unknown.apk"),
            group(Some("com.google.android.gsf"), "/gsf.apk"),
            group(Some("com.google.android.gms"), "/gms.apk"),
            group(Some("com.other.alpha"), "/a.apk"),
        ];
        sort_groups_for_gms(&mut groups);
        let names: Vec<Option<&str>> = groups.iter().map(|g| g.package.as_deref()).collect();
        assert_eq!(
            names,
            vec![
                Some("com.google.android.gms"),
                Some("com.google.android.gsf"),
                Some("com.android.vending"),
                Some("com.other.alpha"),
                Some("com.other.zeta"),
                None,
            ]
        );
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let mut w = zip::ZipWriter::new(File::create(path).unwrap());
        let opts =
            zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, data) in entries {
            w.start_file(*name, opts).unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap();
    }

    #[test]
    fn extracts_only_apks_and_skips_unsafe_paths() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("bundle.zip");
        write_zip(
            &zip,
            &[
                ("system/priv-app/GmsCore/GmsCore.apk", b"gms-apk-bytes"),
                ("readme.txt", b"not an apk"),
                ("__MACOSX/._junk.apk", b"mac resource fork"),
                ("../evil.apk", b"traversal"),
                ("/absolute/evil.apk", b"absolute"),
                ("priv-app/Phonesky/Phonesky.apk", b"vending-apk-bytes"),
            ],
        );
        let dest = dir.path().join("out");
        let count = extract_gapps_zip(&zip, &dest, 1024 * 1024).unwrap();
        assert_eq!(count, 2);

        let apks = collect_apk_files(&dest);
        assert_eq!(
            apks,
            vec![
                dest.join("priv-app/Phonesky/Phonesky.apk"),
                dest.join("system/priv-app/GmsCore/GmsCore.apk"),
            ]
        );
        assert_eq!(
            std::fs::read(dest.join("system/priv-app/GmsCore/GmsCore.apk")).unwrap(),
            b"gms-apk-bytes"
        );
        assert!(!dest.join("readme.txt").exists());
        assert!(!dest.join("__MACOSX").exists());
        // Nothing escaped the destination directory.
        assert!(!dir.path().join("evil.apk").exists());
    }

    #[test]
    fn enforces_expansion_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("big.zip");
        write_zip(&zip, &[("a.apk", &[0u8; 2048]), ("b.apk", &[0u8; 2048])]);
        let dest = dir.path().join("out");
        let err = extract_gapps_zip(&zip, &dest, 3000).unwrap_err();
        assert!(matches!(err, ApiError::PayloadTooLarge(_)), "got {err:?}");
        // Partial output is cleaned up by the caller's TempWorkspace; the oversized file
        // itself must not remain.
        assert!(!dest.join("b.apk").exists());
    }

    #[test]
    fn invalid_zip_is_bad_request() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("bad.zip");
        std::fs::write(&zip, b"this is not a zip").unwrap();
        let err = extract_gapps_zip(&zip, &dir.path().join("out"), 1024).unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(_)), "got {err:?}");
    }

    #[test]
    fn collect_apk_files_is_recursive_and_ignores_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("top.APK"), b"x").unwrap();
        std::fs::write(root.join("a/b/nested.apk"), b"x").unwrap();
        std::fs::write(root.join("a/notes.txt"), b"x").unwrap();
        let found = collect_apk_files(root);
        assert_eq!(
            found,
            vec![root.join("a/b/nested.apk"), root.join("top.APK")]
        );
    }
}
