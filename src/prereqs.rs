//! Host prerequisite checks used by `avmm doctor` and `GET /v1/prereqs`.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::command::{self, CommandSpec};
use crate::config::Settings;
use crate::cuttlefish;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    /// Optional checks (e.g. a default GMS bundle) do not affect `ready`.
    pub required: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformInfo {
    pub os: String,
    pub arch: String,
    pub default_build: String,
    pub cvd_bin: String,
    pub adb_bin: String,
    pub data_dir: String,
    pub cvd_home: String,
    pub gms_bundle: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrereqReport {
    pub ready: bool,
    pub platform: PlatformInfo,
    pub checks: Vec<Check>,
    pub notes: Vec<String>,
}

/// Run all checks. Never fails: problems are reported in `checks` / `ready`.
pub async fn check(settings: &Settings) -> PrereqReport {
    let mut checks = Vec::new();
    checks.push(linux_check());
    checks.push(kvm_check());
    checks.push(check_cvd(settings).await);
    checks.push(check_adb(settings).await);
    checks.push(writable_dir_check("data_dir", &settings.data_dir));
    checks.push(writable_dir_check("cvd_home", &settings.cvd_home));
    checks.push(gms_bundle_check(settings));

    let ready = checks.iter().filter(|c| c.required).all(|c| c.ok);
    let notes = vec![
        "Cuttlefish (crosvm VMM) needs a Linux host with /dev/kvm and the Cuttlefish host packages on PATH: see https://source.android.com/docs/devices/cuttlefish/get-started".to_string(),
        "The default build is aosp-android-latest-release/aosp_cf_<arch>_only_phone-userdebug, fetched with `cvd fetch` (multi-GB download on first device creation).".to_string(),
        crate::gms::GMS_NOTE.to_string(),
    ];

    PrereqReport {
        ready,
        platform: PlatformInfo {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            default_build: settings.default_build.clone(),
            cvd_bin: settings.cvd_bin.clone(),
            adb_bin: settings.adb_bin.clone(),
            data_dir: settings.data_dir.display().to_string(),
            cvd_home: settings.cvd_home.display().to_string(),
            gms_bundle: settings.gms_bundle.as_ref().map(|p| p.display().to_string()),
        },
        checks,
        notes,
    }
}

fn linux_check() -> Check {
    let is_linux = cfg!(target_os = "linux");
    Check {
        name: "linux".into(),
        ok: is_linux,
        required: true,
        detail: if is_linux {
            "running on Linux".to_string()
        } else {
            format!(
                "Cuttlefish runs on Linux with KVM; this host is '{}'. Run avmm on a Linux machine (or Linux VM with nested virtualization).",
                std::env::consts::OS
            )
        },
    }
}

fn kvm_check() -> Check {
    if !cfg!(target_os = "linux") {
        return Check {
            name: "kvm".into(),
            ok: false,
            required: true,
            detail: "Cuttlefish needs /dev/kvm on a Linux host".to_string(),
        };
    }
    let path = Path::new("/dev/kvm");
    if !path.exists() {
        return Check {
            name: "kvm".into(),
            ok: false,
            required: true,
            detail: "/dev/kvm not found: enable hardware virtualization (KVM) in the Linux host/VM".to_string(),
        };
    }
    match std::fs::OpenOptions::new().read(true).write(true).open(path) {
        Ok(_) => Check {
            name: "kvm".into(),
            ok: true,
            required: true,
            detail: "/dev/kvm is accessible".to_string(),
        },
        Err(e) => Check {
            name: "kvm".into(),
            ok: false,
            required: true,
            detail: format!(
                "/dev/kvm exists but is not readable/writable by this user ({e}); add the user to the 'kvm' group and re-login"
            ),
        },
    }
}

async fn check_cvd(settings: &Settings) -> Check {
    let Some(path) = command::find_executable(&settings.cvd_bin) else {
        return Check {
            name: "cvd".into(),
            ok: false,
            required: true,
            detail: format!(
                "'{}' not found on PATH or not executable; install the Cuttlefish host packages (https://source.android.com/docs/devices/cuttlefish/get-started)",
                settings.cvd_bin
            ),
        };
    };
    if !settings.host_policy.allows_tool_execution() {
        return Check {
            name: "cvd".into(),
            ok: false,
            required: true,
            detail: format!(
                "found at {} but not executed: Cuttlefish requires Linux with /dev/kvm (host: '{}')",
                path.display(),
                std::env::consts::OS
            ),
        };
    }
    let _ = std::fs::create_dir_all(&settings.cvd_home);
    let spec = CommandSpec::new(
        settings.cvd_bin.clone(),
        vec!["help".to_string()],
        Duration::from_secs(20),
    )
    .env("HOME", settings.cvd_home.as_os_str().to_os_string());
    match command::run(spec).await {
        Ok(out) if out.success => Check {
            name: "cvd".into(),
            ok: true,
            required: true,
            detail: format!("found at {}; `cvd help` succeeded", path.display()),
        },
        Ok(out) => Check {
            name: "cvd".into(),
            ok: false,
            required: true,
            detail: format!(
                "found at {} but `cvd help` failed: {}",
                path.display(),
                out.failure_summary()
            ),
        },
        Err(e) => Check {
            name: "cvd".into(),
            ok: false,
            required: true,
            detail: format!("found at {} but could not be executed: {e}", path.display()),
        },
    }
}

async fn check_adb(settings: &Settings) -> Check {
    let Some(path) = command::find_executable(&settings.adb_bin) else {
        return Check {
            name: "adb".into(),
            ok: false,
            required: true,
            detail: format!(
                "'{}' not found on PATH or not executable; install Android platform-tools",
                settings.adb_bin
            ),
        };
    };
    if !settings.host_policy.allows_tool_execution() {
        return Check {
            name: "adb".into(),
            ok: false,
            required: true,
            detail: format!(
                "found at {} but not executed: device tools are disabled on this host ('{}')",
                path.display(),
                std::env::consts::OS
            ),
        };
    }
    let _ = std::fs::create_dir_all(&settings.cvd_home);
    let spec = CommandSpec::new(
        settings.adb_bin.clone(),
        vec!["version".to_string()],
        Duration::from_secs(20),
    )
    .env("HOME", settings.cvd_home.as_os_str().to_os_string());
    match command::run(spec).await {
        Ok(out) if out.success => Check {
            name: "adb".into(),
            ok: true,
            required: true,
            detail: format!(
                "found at {}; {}",
                path.display(),
                out.stdout_text().lines().next().unwrap_or("adb version").trim()
            ),
        },
        Ok(out) => Check {
            name: "adb".into(),
            ok: false,
            required: true,
            detail: format!(
                "found at {} but `adb version` failed: {}",
                path.display(),
                out.failure_summary()
            ),
        },
        Err(e) => Check {
            name: "adb".into(),
            ok: false,
            required: true,
            detail: format!("found at {} but could not be executed: {e}", path.display()),
        },
    }
}

fn writable_dir_check(name: &str, dir: &Path) -> Check {
    match std::fs::create_dir_all(dir) {
        Err(e) => Check {
            name: name.into(),
            ok: false,
            required: true,
            detail: format!("cannot create {}: {e}", dir.display()),
        },
        Ok(()) => {
            let probe = dir.join(format!(".avmm-write-probe-{}", std::process::id()));
            match std::fs::write(&probe, b"ok") {
                Ok(()) => {
                    let _ = std::fs::remove_file(&probe);
                    Check {
                        name: name.into(),
                        ok: true,
                        required: true,
                        detail: format!("{} is writable", dir.display()),
                    }
                }
                Err(e) => Check {
                    name: name.into(),
                    ok: false,
                    required: true,
                    detail: format!("{} is not writable: {e}", dir.display()),
                },
            }
        }
    }
}

fn gms_bundle_check(settings: &Settings) -> Check {
    match &settings.gms_bundle {
        None => Check {
            name: "gms_bundle".into(),
            ok: true,
            required: false,
            detail: "no default GMS bundle configured (optional; upload a bundle or pass bundle_path per request)"
                .to_string(),
        },
        Some(path) => {
            let meta = std::fs::metadata(path);
            let ok = match &meta {
                Ok(m) => m.is_dir() || (m.is_file() && crate::gms::is_zip_path(path)),
                Err(_) => false,
            };
            Check {
                name: "gms_bundle".into(),
                ok,
                required: false,
                detail: match meta {
                    Ok(m) if m.is_dir() => format!("{} is a directory", path.display()),
                    Ok(m) if m.is_file() && crate::gms::is_zip_path(path) => {
                        format!("{} is a zip file", path.display())
                    }
                    Ok(_) => format!("{} must be a directory or a .zip file", path.display()),
                    Err(e) => format!("{} is not accessible: {e}", path.display()),
                },
            }
        }
    }
}

/// Convenience for callers that only need the default build string.
pub fn default_build_for_host() -> String {
    cuttlefish::default_build_for_arch(std::env::consts::ARCH)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GlobalArgs, Settings};

    fn test_settings(dir: &Path) -> Settings {
        let global = GlobalArgs {
            cvd_bin: "avmm-no-such-cvd".into(),
            adb_bin: "avmm-no-such-adb".into(),
            data_dir: Some(dir.join("data")),
            cvd_home: None,
            default_build: None,
            default_gpu_mode: crate::config::DEFAULT_GPU_MODE.into(),
            default_cpus: 2,
            default_memory_mb: 4096,
            fetch_timeout_secs: 3600,
            launch_timeout_secs: 300,
            boot_timeout_secs: 600,
            command_timeout_secs: 300,
            max_upload_mb: 1024,
            gms_bundle: None,
        };
        Settings::from_global(global).unwrap()
    }

    #[tokio::test]
    async fn doctor_reports_missing_binaries_and_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = test_settings(tmp.path());
        let report = check(&settings).await;
        assert!(!report.ready);
        let names: Vec<&str> = report.checks.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["linux", "kvm", "cvd", "adb", "data_dir", "cvd_home", "gms_bundle"]
        );
        let cvd = report.checks.iter().find(|c| c.name == "cvd").unwrap();
        assert!(!cvd.ok);
        assert!(cvd.detail.contains("not found"));
        let data_dir = report.checks.iter().find(|c| c.name == "data_dir").unwrap();
        assert!(data_dir.ok, "{}", data_dir.detail);
        let adb = report.checks.iter().find(|c| c.name == "adb").unwrap();
        assert!(!adb.ok);
    }

    #[tokio::test]
    async fn doctor_default_build_is_arch_specific() {
        let tmp = tempfile::tempdir().unwrap();
        let report = check(&test_settings(tmp.path())).await;
        assert_eq!(
            report.platform.default_build,
            cuttlefish::default_build_for_arch(std::env::consts::ARCH)
        );
        assert!(report.notes.iter().any(|n| n.contains("GMS")));
    }
}
