use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};

use crate::cuttlefish;
use crate::host::HostPolicy;
use crate::util::build_dir_name;

pub const DEFAULT_LISTEN: &str = "127.0.0.1:8787";
pub const DEFAULT_GPU_MODE: &str = "guest_swiftshader";
pub const DEFAULT_CPUS: u64 = 2;
pub const DEFAULT_MEMORY_MB: u64 = 4096;
pub const DEFAULT_FETCH_TIMEOUT_SECS: u64 = 3600;
pub const DEFAULT_LAUNCH_TIMEOUT_SECS: u64 = 300;
pub const DEFAULT_BOOT_TIMEOUT_SECS: u64 = 600;
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 300;
pub const DEFAULT_MAX_UPLOAD_MB: u64 = 1024;

#[derive(Parser, Debug)]
#[command(
    name = "avmm",
    version,
    about = "Run latest AOSP Android on Cuttlefish (crosvm) and drive it over an HTTP API",
    long_about = "avmm starts Cuttlefish virtual devices (crosvm VMM) from official AOSP artifacts, \
waits for Android to boot, and exposes an HTTP API to sideload APKs and provision a GMS/GApps bundle.\n\n\
Cuttlefish requires a Linux host with KVM (/dev/kvm) and the Cuttlefish host packages on PATH. \
Run `avmm doctor` to check prerequisites."
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args, Debug, Clone)]
pub struct GlobalArgs {
    /// Path to the Cuttlefish `cvd` binary
    #[arg(long, global = true, env = "AVMM_CVD_BIN", default_value = "cvd")]
    pub cvd_bin: String,

    /// Path to the `adb` binary
    #[arg(long, global = true, env = "AVMM_ADB_BIN", default_value = "adb")]
    pub adb_bin: String,

    /// Directory for avmm state, cached Android artifacts and temporary uploads
    /// (default: $HOME/.local/share/avmm)
    #[arg(long, global = true, env = "AVMM_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// HOME used for all `cvd` and `adb` invocations (shared Cuttlefish state).
    /// Default: <data-dir>/cvd-home
    #[arg(long, global = true, env = "AVMM_CVD_HOME")]
    pub cvd_home: Option<PathBuf>,

    /// Default Cuttlefish build as <branch>/<target>.
    /// Default: aosp-android-latest-release/aosp_cf_<host arch>_only_phone-userdebug
    #[arg(long, global = true, env = "AVMM_DEFAULT_BUILD")]
    pub default_build: Option<String>,

    /// Default Cuttlefish GPU mode
    #[arg(
        long,
        global = true,
        env = "AVMM_GPU_MODE",
        default_value = DEFAULT_GPU_MODE
    )]
    pub default_gpu_mode: String,

    /// Default virtual CPU count for new devices
    #[arg(
        long,
        global = true,
        env = "AVMM_CPUS",
        default_value_t = DEFAULT_CPUS,
        value_parser = clap::value_parser!(u64).range(1..=64)
    )]
    pub default_cpus: u64,

    /// Default guest memory in MiB for new devices
    #[arg(
        long,
        global = true,
        env = "AVMM_MEMORY_MB",
        default_value_t = DEFAULT_MEMORY_MB,
        value_parser = clap::value_parser!(u64).range(256..=262_144)
    )]
    pub default_memory_mb: u64,

    /// Timeout for `cvd fetch` (downloads a multi-GB Android build)
    #[arg(
        long,
        global = true,
        env = "AVMM_FETCH_TIMEOUT_SECS",
        default_value_t = DEFAULT_FETCH_TIMEOUT_SECS,
        value_parser = clap::value_parser!(u64).range(1..=86_400)
    )]
    pub fetch_timeout_secs: u64,

    /// Timeout for `cvd create`
    #[arg(
        long,
        global = true,
        env = "AVMM_LAUNCH_TIMEOUT_SECS",
        default_value_t = DEFAULT_LAUNCH_TIMEOUT_SECS,
        value_parser = clap::value_parser!(u64).range(1..=86_400)
    )]
    pub launch_timeout_secs: u64,

    /// Max time after `cvd create` to wait for ADB and sys.boot_completed=1
    #[arg(
        long,
        global = true,
        env = "AVMM_BOOT_TIMEOUT_SECS",
        default_value_t = DEFAULT_BOOT_TIMEOUT_SECS,
        value_parser = clap::value_parser!(u64).range(1..=86_400)
    )]
    pub boot_timeout_secs: u64,

    /// Timeout for individual adb/cvd management commands (install, status, stop, ...)
    #[arg(
        long,
        global = true,
        env = "AVMM_COMMAND_TIMEOUT_SECS",
        default_value_t = DEFAULT_COMMAND_TIMEOUT_SECS,
        value_parser = clap::value_parser!(u64).range(1..=86_400)
    )]
    pub command_timeout_secs: u64,

    /// Max size of a single APK/GMS multipart upload in MiB
    #[arg(
        long,
        global = true,
        env = "AVMM_MAX_UPLOAD_MB",
        default_value_t = DEFAULT_MAX_UPLOAD_MB,
        value_parser = clap::value_parser!(u64).range(1..=16_384)
    )]
    pub max_upload_mb: u64,

    /// Optional default GMS/GApps bundle (zip file or directory of APKs) used when
    /// POST /v1/devices/{id}/gms is called without a bundle
    #[arg(long, global = true, env = "AVMM_GMS_BUNDLE")]
    pub gms_bundle: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run the HTTP API server
    Serve {
        /// Address to listen on
        #[arg(long, env = "AVMM_LISTEN", default_value = DEFAULT_LISTEN)]
        listen: String,
    },
    /// Check host prerequisites for running Cuttlefish (prints JSON; exits 1 if not ready)
    Doctor,
}

/// Resolved runtime settings shared by the manager, API and doctor.
#[derive(Debug, Clone)]
pub struct Settings {
    pub cvd_bin: String,
    pub adb_bin: String,
    pub data_dir: PathBuf,
    pub cvd_home: PathBuf,
    pub default_build: String,
    pub default_gpu_mode: String,
    pub default_cpus: u32,
    pub default_memory_mb: u32,
    pub fetch_timeout: Duration,
    pub launch_timeout: Duration,
    pub boot_timeout: Duration,
    pub command_timeout: Duration,
    pub max_upload_bytes: u64,
    pub gms_bundle: Option<PathBuf>,
    /// Production always uses `LinuxOnly`; tests opt into `TestFakes` directly.
    pub host_policy: HostPolicy,
}

impl Settings {
    pub fn from_global(global: GlobalArgs) -> Result<Self, String> {
        let cvd_bin = global.cvd_bin.trim().to_string();
        if cvd_bin.is_empty() {
            return Err("--cvd-bin must not be empty".into());
        }
        let adb_bin = global.adb_bin.trim().to_string();
        if adb_bin.is_empty() {
            return Err("--adb-bin must not be empty".into());
        }

        let data_dir = absolutize(
            global
                .data_dir
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(default_data_dir),
        );
        let cvd_home = absolutize(
            global
                .cvd_home
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| data_dir.join("cvd-home")),
        );

        let default_build = global
            .default_build
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| cuttlefish::default_build_for_arch(std::env::consts::ARCH));
        cuttlefish::validate_build_string(&default_build)?;

        let default_gpu_mode = global.default_gpu_mode.trim().to_string();
        if !cuttlefish::is_valid_gpu_mode(&default_gpu_mode) {
            return Err(format!(
                "invalid --default-gpu-mode '{}'; valid modes: {}",
                default_gpu_mode,
                cuttlefish::GPU_MODES.join(", ")
            ));
        }

        let max_upload_bytes = global
            .max_upload_mb
            .checked_mul(1024 * 1024)
            .ok_or_else(|| "--max-upload-mb is too large".to_string())?;

        let gms_bundle = global
            .gms_bundle
            .filter(|p| !p.as_os_str().is_empty())
            .map(absolutize);

        Ok(Self {
            cvd_bin,
            adb_bin,
            data_dir,
            cvd_home,
            default_build,
            default_gpu_mode,
            default_cpus: global.default_cpus as u32,
            default_memory_mb: global.default_memory_mb as u32,
            fetch_timeout: Duration::from_secs(global.fetch_timeout_secs),
            launch_timeout: Duration::from_secs(global.launch_timeout_secs),
            boot_timeout: Duration::from_secs(global.boot_timeout_secs),
            command_timeout: Duration::from_secs(global.command_timeout_secs),
            max_upload_bytes,
            gms_bundle,
            host_policy: HostPolicy::LinuxOnly,
        })
    }

    pub fn state_file(&self) -> PathBuf {
        self.data_dir.join("state.json")
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.data_dir.join("tmp")
    }

    /// Cached artifact directory for a build string. Shared by all devices using that build.
    pub fn artifacts_dir_for(&self, build: &str) -> PathBuf {
        self.data_dir
            .join("artifacts")
            .join(build_dir_name(build))
    }

    /// Create the data dirs, the shared cvd HOME and a private adb key dir.
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(self.data_dir.join("artifacts"))?;
        std::fs::create_dir_all(self.data_dir.join("tmp"))?;
        std::fs::create_dir_all(&self.cvd_home)?;
        std::fs::create_dir_all(self.cvd_home.join(".android"))?;
        Ok(())
    }
}

fn absolutize(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&path))
            .unwrap_or(path)
    }
}

fn default_data_dir() -> PathBuf {
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => PathBuf::from(home).join(".local/share/avmm"),
        _ => PathBuf::from("./avmm-data"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_global() -> GlobalArgs {
        GlobalArgs {
            cvd_bin: "cvd".into(),
            adb_bin: "adb".into(),
            data_dir: Some(PathBuf::from("/tmp/avmm-test-data")),
            cvd_home: None,
            default_build: None,
            default_gpu_mode: DEFAULT_GPU_MODE.into(),
            default_cpus: DEFAULT_CPUS,
            default_memory_mb: DEFAULT_MEMORY_MB,
            fetch_timeout_secs: DEFAULT_FETCH_TIMEOUT_SECS,
            launch_timeout_secs: DEFAULT_LAUNCH_TIMEOUT_SECS,
            boot_timeout_secs: DEFAULT_BOOT_TIMEOUT_SECS,
            command_timeout_secs: DEFAULT_COMMAND_TIMEOUT_SECS,
            max_upload_mb: DEFAULT_MAX_UPLOAD_MB,
            gms_bundle: None,
        }
    }

    #[test]
    fn resolves_defaults() {
        let s = Settings::from_global(base_global()).unwrap();
        assert_eq!(s.data_dir, PathBuf::from("/tmp/avmm-test-data"));
        assert_eq!(s.cvd_home, PathBuf::from("/tmp/avmm-test-data/cvd-home"));
        assert!(s.default_build.starts_with("aosp-android-latest-release/aosp_cf_"));
        assert_eq!(s.default_cpus, 2);
        assert_eq!(s.max_upload_bytes, 1024 * 1024 * 1024);
    }

    #[test]
    fn rejects_invalid_values() {
        let mut g = base_global();
        g.default_build = Some("not-a-build".into());
        assert!(Settings::from_global(g).is_err());

        let mut g = base_global();
        g.default_gpu_mode = "bogus".into();
        assert!(Settings::from_global(g).is_err());

        let mut g = base_global();
        g.cvd_bin = "   ".into();
        assert!(Settings::from_global(g).is_err());
    }

    #[test]
    fn empty_optional_env_values_are_ignored() {
        let mut g = base_global();
        g.gms_bundle = Some(PathBuf::from(""));
        g.default_build = Some("".into());
        let s = Settings::from_global(g).unwrap();
        assert!(s.gms_bundle.is_none());
        assert_eq!(
            s.default_build,
            cuttlefish::default_build_for_arch(std::env::consts::ARCH)
        );
    }

    #[test]
    fn artifacts_dirs_are_build_specific() {
        let s = Settings::from_global(base_global()).unwrap();
        let a = s.artifacts_dir_for("branch/target_a");
        let b = s.artifacts_dir_for("branch/target_b");
        assert_ne!(a, b);
        assert_eq!(a, s.artifacts_dir_for("branch/target_a"));
    }
}
