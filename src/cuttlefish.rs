//! Cuttlefish `cvd` CLI wrapper.
//!
//! All state lives in a single shared `HOME` (see `Cvd::home`), which is what makes
//! `cvd` allocate unique instance IDs, ADB ports (6520 + id - 1) and WebRTC ports across
//! concurrently running devices. Individual devices are addressed with the
//! `--group_name=<group>` selector, which must appear **before** the subcommand
//! (`cvd --group_name=avmm_x status --print`, not `cvd status --group_name=...`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::command::{self, CommandOutput, CommandSpec};
use crate::host::HostPolicy;

pub const DEFAULT_BUILD_BRANCH: &str = "aosp-android-latest-release";
pub const TARGET_X86_64: &str = "aosp_cf_x86_64_only_phone-userdebug";
pub const TARGET_AARCH64: &str = "aosp_cf_arm64_only_phone-userdebug";

/// Valid `--gpu_mode` values from `cuttlefish/host/libs/config/gpu_mode.h`.
pub const GPU_MODES: &[&str] = &[
    "auto",
    "custom",
    "gfxstream",
    "gfxstream_guest_angle",
    "gfxstream_guest_angle_host_lavapipe",
    "gfxstream_guest_angle_host_swiftshader",
    "venus",
    "guest_lavapipe",
    "guest_swiftshader",
    "none",
];

/// The AOSP build string for the current host architecture:
/// `aosp-android-latest-release/aosp_cf_<arch>_only_phone-userdebug`.
pub fn default_build_for_arch(arch: &str) -> String {
    let target = match arch {
        "aarch64" => TARGET_AARCH64,
        _ => TARGET_X86_64,
    };
    format!("{DEFAULT_BUILD_BRANCH}/{target}")
}

pub fn is_valid_gpu_mode(mode: &str) -> bool {
    GPU_MODES.contains(&mode)
}

/// Cuttlefish group names must match `[A-Za-z_][A-Za-z_0-9]*`
/// (`host/commands/cvd/instances/device_name.cpp`). AVMM uses `avmm_<uuid hex>`.
pub fn is_valid_group_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Validate a `cvd fetch --default_build` value of the form `<branch>/<target>`.
pub fn validate_build_string(build: &str) -> Result<(), String> {
    let mut parts = build.split('/');
    let (Some(branch), Some(target), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!(
            "invalid build '{build}': expected <branch>/<target>, e.g. {DEFAULT_BUILD_BRANCH}/{TARGET_X86_64}"
        ));
    };
    for (label, part) in [("branch", branch), ("target", target)] {
        if part.is_empty() {
            return Err(format!("invalid build '{build}': empty {label}"));
        }
        if part.starts_with('-') || part.contains("..") {
            return Err(format!("invalid build '{build}': bad {label} '{part}'"));
        }
        if !part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Err(format!(
                "invalid build '{build}': {label} '{part}' contains unsupported characters"
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Argument builders
// ---------------------------------------------------------------------------

/// `cvd fetch --default_build=<build> --target_directory=<dir>`
///
/// With a single build, `cvd fetch` extracts both the host package (bin/, lib/, ...)
/// and the guest images directly into `target_directory` (no `host_tools` subdir).
pub fn fetch_args(build: &str, target_dir: &Path) -> Vec<String> {
    vec![
        "fetch".to_string(),
        format!("--default_build={build}"),
        format!("--target_directory={}", target_dir.display()),
    ]
}

#[derive(Debug, Clone)]
pub struct CvdCreateSpec {
    pub host_path: PathBuf,
    pub product_path: PathBuf,
    pub cpus: u32,
    pub memory_mb: u32,
    pub gpu_mode: String,
    pub snapshot_compatible: bool,
}

/// `cvd --group_name=<group> create --host_path=... --product_path=... [...]`
///
/// The selector flag is placed before `create`; launch flags come after it.
/// For snapshot-compatible crosvm instances, `--snapshot_compatible=true` requires
/// `--gpu_mode=guest_swiftshader --enable_virtiofs=false --enable_usb=false`.
pub fn create_args(group_name: &str, spec: &CvdCreateSpec) -> Vec<String> {
    let mut args = vec![
        format!("--group_name={group_name}"),
        "create".to_string(),
        format!("--host_path={}", spec.host_path.display()),
        format!("--product_path={}", spec.product_path.display()),
        format!("--cpus={}", spec.cpus),
        format!("--memory_mb={}", spec.memory_mb),
        format!("--gpu_mode={}", spec.gpu_mode),
    ];
    if spec.snapshot_compatible {
        args.push("--snapshot_compatible=true".to_string());
        args.push("--enable_virtiofs=false".to_string());
        args.push("--enable_usb=false".to_string());
    }
    args
}

fn group_command_args(group_name: &str, subcommand: &str) -> Vec<String> {
    vec![
        format!("--group_name={group_name}"),
        subcommand.to_string(),
    ]
}

pub fn status_args(group_name: &str) -> Vec<String> {
    let mut args = group_command_args(group_name, "status");
    args.push("--print".to_string());
    args
}

pub fn stop_args(group_name: &str) -> Vec<String> {
    group_command_args(group_name, "stop")
}

pub fn remove_args(group_name: &str) -> Vec<String> {
    group_command_args(group_name, "remove")
}

/// `cvd --group_name=<group> suspend` — suspends the guest via crosvm (`crosvm suspend --full`).
pub fn suspend_args(group_name: &str) -> Vec<String> {
    group_command_args(group_name, "suspend")
}

/// `cvd --group_name=<group> resume` — resumes a suspended crosvm guest.
pub fn resume_args(group_name: &str) -> Vec<String> {
    group_command_args(group_name, "resume")
}

/// Resolve `host_path` / `product_path` for a directory populated by `cvd fetch`.
///
/// Single-build fetches put the host package and images in the same directory. Older /
/// multi-build layouts place the host package under `<dir>/host_tools`; we detect that.
pub fn resolve_cvd_paths(artifacts_dir: &Path) -> (PathBuf, PathBuf) {
    let host_tools = artifacts_dir.join("host_tools");
    if host_tools.join("bin").is_dir() || host_tools.join("etc").is_dir() {
        (host_tools, artifacts_dir.to_path_buf())
    } else {
        (artifacts_dir.to_path_buf(), artifacts_dir.to_path_buf())
    }
}

// ---------------------------------------------------------------------------
// `cvd status --print` JSON parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StatusEntry {
    #[serde(default)]
    pub adb_port: Option<u32>,
    #[serde(default)]
    pub adb_serial: String,
    #[serde(default)]
    pub assembly_dir: String,
    #[serde(default)]
    pub instance_dir: String,
    #[serde(default)]
    pub instance_name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub web_access: String,
    #[serde(default)]
    pub webrtc_device_id: String,
}

impl StatusEntry {
    /// ADB serial suitable for `adb -s <serial>`, normalized for client use.
    ///
    /// Prefers the `adb_serial` reported by cvd; falls back to `127.0.0.1:<adb_port>`.
    pub fn usable_adb_serial(&self) -> Option<String> {
        let serial = self.adb_serial.trim();
        if !serial.is_empty() {
            return Some(normalize_adb_serial(serial));
        }
        match self.adb_port {
            Some(port) if port > 0 => Some(format!("127.0.0.1:{port}")),
            _ => None,
        }
    }
}

/// `cvd` reports serials bound to `0.0.0.0`; adb clients should connect to loopback.
pub fn normalize_adb_serial(serial: &str) -> String {
    if let Some(rest) = serial.strip_prefix("0.0.0.0:") {
        format!("127.0.0.1:{rest}")
    } else if serial == "0.0.0.0" {
        "127.0.0.1".to_string()
    } else {
        serial.to_string()
    }
}

#[derive(Debug, Deserialize)]
struct GroupStatus {
    #[serde(default)]
    instances: Option<Vec<StatusEntry>>,
}

/// Parse stdout of `cvd status --print`.
///
/// Mirrors `ParseCVDStatusJSON` from Cuttlefish's Go e2e tests: output may contain log
/// prefixes and is either a single instance object, an array of instances, or a group
/// object `{"instances": [...]}`.
pub fn parse_status_output(output: &str) -> Result<Vec<StatusEntry>, String> {
    let fail = || {
        format!(
            "failed to parse `cvd status --print` JSON; output: {}",
            crate::util::tail(output, 1500)
        )
    };

    let first_obj = output.find('{');
    let last_obj = output.rfind('}');

    // 1. Group object: {"instances": [...]}
    if let (Some(start), Some(end)) = (first_obj, last_obj) {
        if end > start {
            if let Ok(group) = serde_json::from_str::<GroupStatus>(&output[start..=end]) {
                if let Some(instances) = group.instances {
                    return Ok(instances);
                }
            }
        }
    }

    // 2. Array format: [...] (skip leading bracketed log prefixes such as "[INFO ...]")
    let mut idx = output.find('[');
    while let Some(start) = idx {
        if let Some(end) = output.rfind(']') {
            if end > start {
                if let Ok(entries) = serde_json::from_str::<Vec<StatusEntry>>(&output[start..=end]) {
                    if !entries.is_empty() {
                        return Ok(entries);
                    }
                }
            }
        }
        idx = output[start + 1..].find('[').map(|next| start + 1 + next);
    }

    // 3. Single instance object
    if let (Some(start), Some(end)) = (first_obj, last_obj) {
        if end > start {
            if let Ok(single) = serde_json::from_str::<StatusEntry>(&output[start..=end]) {
                if !single.instance_name.is_empty() || !single.status.is_empty() {
                    return Ok(vec![single]);
                }
            }
        }
    }

    Err(fail())
}

/// Pick the first ADB serial from parsed status entries.
pub fn adb_serial_from_entries(entries: &[StatusEntry]) -> Option<String> {
    entries.iter().find_map(|entry| entry.usable_adb_serial())
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------

/// Thin wrapper around the `cvd` binary, always run with `HOME` pointing at the shared
/// Cuttlefish home directory.
#[derive(Debug, Clone)]
pub struct Cvd {
    pub bin: String,
    pub home: PathBuf,
    host_policy: HostPolicy,
}

impl Cvd {
    pub fn new(bin: impl Into<String>, home: PathBuf, host_policy: HostPolicy) -> Self {
        Self {
            bin: bin.into(),
            home,
            host_policy,
        }
    }

    async fn run(&self, args: Vec<String>, timeout: Duration) -> Result<CommandOutput, String> {
        self.host_policy.check("running `cvd` commands")?;
        let _ = std::fs::create_dir_all(&self.home);
        let spec = CommandSpec::new(self.bin.clone(), args, timeout)
            .env("HOME", self.home.as_os_str().to_os_string());
        command::run(spec).await.map_err(|e| e.to_string())
    }

    /// Run a `cvd` command and turn spawn errors, timeouts and non-zero exits into a
    /// consistent message: `` `cvd <action>` failed for <subject>: <detail> ``.
    async fn run_action(
        &self,
        args: Vec<String>,
        timeout: Duration,
        action: &str,
        subject: &str,
    ) -> Result<CommandOutput, String> {
        let out = self
            .run(args, timeout)
            .await
            .map_err(|e| format!("{action} failed for {subject}: {e}"))?;
        if out.success {
            Ok(out)
        } else {
            Err(format!(
                "{action} failed for {subject}: {}",
                out.failure_summary()
            ))
        }
    }

    async fn run_group_action(
        &self,
        group_name: &str,
        subcommand: &str,
        args: Vec<String>,
        timeout: Duration,
    ) -> Result<(), String> {
        let action = format!("`cvd {subcommand}`");
        let subject = format!("group {group_name}");
        self.run_action(args, timeout, &action, &subject).await?;
        Ok(())
    }

    pub async fn help(&self, timeout: Duration) -> Result<CommandOutput, String> {
        self.run(vec!["help".to_string()], timeout).await
    }

    pub async fn fetch(
        &self,
        build: &str,
        target_dir: &Path,
        timeout: Duration,
    ) -> Result<(), String> {
        let subject = format!("build {build}");
        self.run_action(fetch_args(build, target_dir), timeout, "`cvd fetch`", &subject)
            .await?;
        Ok(())
    }

    pub async fn create(
        &self,
        group_name: &str,
        spec: &CvdCreateSpec,
        timeout: Duration,
    ) -> Result<(), String> {
        self.run_group_action(
            group_name,
            "create",
            create_args(group_name, spec),
            timeout,
        )
        .await
    }

    pub async fn status(
        &self,
        group_name: &str,
        timeout: Duration,
    ) -> Result<Vec<StatusEntry>, String> {
        let subject = format!("group {group_name}");
        let out = self
            .run_action(status_args(group_name), timeout, "`cvd status`", &subject)
            .await?;
        parse_status_output(&out.stdout_text())
    }

    pub async fn stop(&self, group_name: &str, timeout: Duration) -> Result<(), String> {
        self.run_group_action(group_name, "stop", stop_args(group_name), timeout)
            .await
    }

    pub async fn remove(&self, group_name: &str, timeout: Duration) -> Result<(), String> {
        self.run_group_action(group_name, "remove", remove_args(group_name), timeout)
            .await
    }

    pub async fn suspend(&self, group_name: &str, timeout: Duration) -> Result<(), String> {
        self.run_group_action(group_name, "suspend", suspend_args(group_name), timeout)
            .await
    }

    pub async fn resume(&self, group_name: &str, timeout: Duration) -> Result<(), String> {
        self.run_group_action(group_name, "resume", resume_args(group_name), timeout)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn strict_host_policy_refuses_to_run_cvd_before_spawn() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("cvd-home");
        let cvd = Cvd::new(
            "avmm-must-not-run",
            home.clone(),
            HostPolicy::LinuxOnly,
        );
        let err = cvd.help(Duration::from_secs(1)).await.unwrap_err();
        assert!(err.contains("disabled on this host"), "{err}");
        assert!(err.contains("`cvd`"), "{err}");
        assert!(!home.exists(), "guard must fail before touching tool state");
    }

    #[test]
    fn default_build_matches_arch() {
        assert_eq!(
            default_build_for_arch("x86_64"),
            "aosp-android-latest-release/aosp_cf_x86_64_only_phone-userdebug"
        );
        assert_eq!(
            default_build_for_arch("aarch64"),
            "aosp-android-latest-release/aosp_cf_arm64_only_phone-userdebug"
        );
    }

    #[test]
    fn build_string_validation() {
        assert!(validate_build_string(
            "aosp-android-latest-release/aosp_cf_x86_64_only_phone-userdebug"
        )
        .is_ok());
        assert!(validate_build_string("aosp-main/aosp_cf_arm64_only_phone-userdebug").is_ok());
        for bad in [
            "",
            "no-slash",
            "a/b/c",
            "/target",
            "branch/",
            "-evil/target",
            "branch/-evil",
            "branch/../etc",
            "branch/tar get",
            "branch/tar;get",
            "branch/tar\nget",
        ] {
            assert!(
                validate_build_string(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn group_name_validation() {
        assert!(is_valid_group_name("avmm_0123abcd"));
        assert!(is_valid_group_name("_x"));
        for bad in ["", "1abc", "avmm-x", "avmm x", "avmm/x", "avmm.x"] {
            assert!(!is_valid_group_name(bad), "expected '{bad}' invalid");
        }
    }

    #[test]
    fn gpu_modes() {
        assert!(is_valid_gpu_mode("guest_swiftshader"));
        assert!(is_valid_gpu_mode("gfxstream_guest_angle_host_swiftshader"));
        assert!(!is_valid_gpu_mode("software"));
        assert!(!is_valid_gpu_mode(""));
    }

    #[test]
    fn fetch_args_layout() {
        let args = fetch_args("branch/target", Path::new("/data/artifacts/x"));
        assert_eq!(
            args,
            vec![
                "fetch",
                "--default_build=branch/target",
                "--target_directory=/data/artifacts/x"
            ]
        );
    }

    #[test]
    fn create_args_put_selector_before_subcommand() {
        let spec = CvdCreateSpec {
            host_path: PathBuf::from("/art"),
            product_path: PathBuf::from("/art"),
            cpus: 4,
            memory_mb: 4096,
            gpu_mode: "guest_swiftshader".into(),
            snapshot_compatible: false,
        };
        let args = create_args("avmm_abc", &spec);
        assert_eq!(
            args,
            vec![
                "--group_name=avmm_abc",
                "create",
                "--host_path=/art",
                "--product_path=/art",
                "--cpus=4",
                "--memory_mb=4096",
                "--gpu_mode=guest_swiftshader",
            ]
        );
        assert!(!args.iter().any(|a| a.starts_with("--start_webrtc")));
        assert!(!args.iter().any(|a| a.starts_with("--snapshot_compatible")));
    }

    #[test]
    fn create_args_snapshot_compatible_flags() {
        let spec = CvdCreateSpec {
            host_path: PathBuf::from("/art"),
            product_path: PathBuf::from("/img"),
            cpus: 2,
            memory_mb: 2048,
            gpu_mode: "guest_swiftshader".into(),
            snapshot_compatible: true,
        };
        let args = create_args("avmm_snap", &spec);
        assert!(args.contains(&"--snapshot_compatible=true".to_string()));
        assert!(args.contains(&"--enable_virtiofs=false".to_string()));
        assert!(args.contains(&"--enable_usb=false".to_string()));
        assert!(args.contains(&"--gpu_mode=guest_swiftshader".to_string()));
        assert_eq!(args[0], "--group_name=avmm_snap");
        assert_eq!(args[1], "create");
    }

    #[test]
    fn selector_args_for_status_stop_remove() {
        assert_eq!(status_args("g"), vec!["--group_name=g", "status", "--print"]);
        assert_eq!(stop_args("g"), vec!["--group_name=g", "stop"]);
        assert_eq!(remove_args("g"), vec!["--group_name=g", "remove"]);
    }

    #[test]
    fn selector_args_for_suspend_resume() {
        assert_eq!(suspend_args("g"), vec!["--group_name=g", "suspend"]);
        assert_eq!(resume_args("g"), vec!["--group_name=g", "resume"]);
    }

    #[test]
    fn resolve_cvd_paths_single_and_multi_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // single-build fetch layout: host tools and images in the same directory
        std::fs::create_dir_all(root.join("bin")).unwrap();
        assert_eq!(
            resolve_cvd_paths(root),
            (root.to_path_buf(), root.to_path_buf())
        );
        // multi-build style layout
        std::fs::create_dir_all(root.join("host_tools/bin")).unwrap();
        assert_eq!(
            resolve_cvd_paths(root),
            (root.join("host_tools"), root.to_path_buf())
        );
    }

    #[test]
    fn parse_status_array() {
        let out = r#"[
            {"adb_port": 6520, "adb_serial": "127.0.0.1:6520", "instance_name": "ins-1", "status": "Running"}
        ]"#;
        let entries = parse_status_output(out).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].instance_name, "ins-1");
        assert_eq!(entries[0].status, "Running");
        assert_eq!(entries[0].usable_adb_serial().as_deref(), Some("127.0.0.1:6520"));
    }

    #[test]
    fn parse_status_group_object() {
        let out = r#"{"instances": [
            {"adb_port": 6520, "adb_serial": "127.0.0.1:6520", "instance_name": "ins-1", "status": "Running"},
            {"adb_port": 6521, "adb_serial": "127.0.0.1:6521", "instance_name": "ins-2", "status": "Running"}
        ]}"#;
        let entries = parse_status_output(out).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].adb_serial, "127.0.0.1:6521");
    }

    #[test]
    fn parse_status_single_object_with_log_prefix() {
        let out = "INFO: something happened\n[INFO 2026] noise\n{\"adb_port\": 6523, \"adb_serial\": \"0.0.0.0:6523\", \"instance_name\": \"cvd-3\", \"status\": \"Running\"}\n";
        let entries = parse_status_output(out).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].instance_name, "cvd-3");
        assert_eq!(
            entries[0].usable_adb_serial().as_deref(),
            Some("127.0.0.1:6523")
        );
    }

    #[test]
    fn parse_status_array_with_bracketed_log_prefix() {
        let out = "[INFO 2026-12-26] cvd says hi\n[{\"adb_port\": 6520, \"adb_serial\": \"\", \"instance_name\": \"cvd-1\", \"status\": \"Running\"}]";
        let entries = parse_status_output(out).unwrap();
        assert_eq!(entries.len(), 1);
        // empty adb_serial falls back to the port
        assert_eq!(
            entries[0].usable_adb_serial().as_deref(),
            Some("127.0.0.1:6520")
        );
    }

    #[test]
    fn parse_status_rejects_garbage() {
        assert!(parse_status_output("no instances found").is_err());
        assert!(parse_status_output("").is_err());
        assert!(parse_status_output("[]").is_err());
        assert!(parse_status_output("{}").is_err());
    }

    #[test]
    fn normalize_adb_serials() {
        assert_eq!(normalize_adb_serial("0.0.0.0:6521"), "127.0.0.1:6521");
        assert_eq!(normalize_adb_serial("0.0.0.0"), "127.0.0.1");
        assert_eq!(normalize_adb_serial("127.0.0.1:6521"), "127.0.0.1:6521");
        assert_eq!(normalize_adb_serial("localhost:6521"), "localhost:6521");
    }
}
