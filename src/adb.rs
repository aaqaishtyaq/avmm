//! Thin `adb` wrapper. Every command targets a specific device with `-s <serial>` and
//! runs with the shared cvd `HOME` (so adb keys live next to Cuttlefish state).

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::command::{self, CommandOutput, CommandSpec};
use crate::util::{remaining, tail};

const WAIT_FOR_DEVICE_CALL_TIMEOUT: Duration = Duration::from_secs(15);
const WAIT_FOR_DEVICE_RETRY: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub struct Adb {
    pub bin: String,
    pub home: std::path::PathBuf,
}

impl Adb {
    pub fn new(bin: impl Into<String>, home: std::path::PathBuf) -> Self {
        Self {
            bin: bin.into(),
            home,
        }
    }

    fn spec(&self, args: Vec<String>, timeout: Duration) -> CommandSpec {
        CommandSpec::new(self.bin.clone(), args, timeout)
            .env("HOME", self.home.as_os_str().to_os_string())
    }

    async fn run_serial(
        &self,
        serial: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, String> {
        let mut full = Vec::with_capacity(args.len() + 2);
        full.push("-s".to_string());
        full.push(serial.to_string());
        full.extend(args.iter().map(|s| s.to_string()));
        self.run_via(full, timeout).await
    }

    async fn run_via(&self, args: Vec<String>, timeout: Duration) -> Result<CommandOutput, String> {
        command::run(self.spec(args, timeout))
            .await
            .map_err(|e| e.to_string())
    }

    /// `adb -s <serial> wait-for-device`, retried until `timeout` elapses.
    pub async fn wait_for_device(&self, serial: &str, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut last_err = String::from("no attempt was made");
        loop {
            let left = remaining(deadline, timeout);
            if left.is_zero() {
                return Err(format!(
                    "timed out after {}s waiting for adb device {serial}: {last_err}",
                    timeout.as_secs()
                ));
            }
            match self
                .run_serial(
                    serial,
                    &["wait-for-device"],
                    left.min(WAIT_FOR_DEVICE_CALL_TIMEOUT),
                )
                .await
            {
                Ok(out) if out.success => return Ok(()),
                Ok(out) => last_err = out.failure_summary(),
                Err(e) => last_err = e,
            }
            let left = remaining(deadline, timeout);
            if left.is_zero() {
                return Err(format!(
                    "timed out after {}s waiting for adb device {serial}: {last_err}",
                    timeout.as_secs()
                ));
            }
            tokio::time::sleep(WAIT_FOR_DEVICE_RETRY.min(left)).await;
        }
    }

    /// Run `adb -s <serial> shell <args...>` and return the command output.
    pub async fn shell(
        &self,
        serial: &str,
        shell_args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, String> {
        let mut args = Vec::with_capacity(shell_args.len() + 1);
        args.push("shell");
        args.extend_from_slice(shell_args);
        let out = self.run_serial(serial, &args, timeout).await?;
        if out.success {
            Ok(out)
        } else {
            Err(format!(
                "`adb shell {}` failed: {}",
                shell_args.join(" "),
                out.failure_summary()
            ))
        }
    }

    pub async fn get_prop(
        &self,
        serial: &str,
        prop: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        let out = self.shell(serial, &["getprop", prop], timeout).await?;
        Ok(out.stdout_text().trim().to_string())
    }

    pub async fn is_boot_completed(&self, serial: &str, timeout: Duration) -> Result<bool, String> {
        Ok(self.get_prop(serial, "sys.boot_completed", timeout).await? == "1")
    }

    async fn install_command(
        &self,
        serial: &str,
        verb: &str,
        files: &[&Path],
        grant_permissions: bool,
        timeout: Duration,
    ) -> Result<String, String> {
        let mut args: Vec<String> = vec![if verb.is_empty() {
            "install".to_string()
        } else {
            verb.to_string()
        }];
        args.push("-r".to_string());
        if grant_permissions {
            args.push("-g".to_string());
        }
        args.extend(files.iter().map(|p| p.to_string_lossy().into_owned()));
        let label = if verb.is_empty() { "install" } else { "install-multiple" };

        let out = self.run_serial(serial, &args.iter().map(String::as_str).collect::<Vec<_>>(), timeout).await?;

        if out.success && out.stdout_text().contains("Success") {
            Ok(out.stdout_text().trim().to_string())
        } else {
            Err(format!(
                "`adb {label}` failed for {}: {}; stdout: {}",
                files
                    .iter()
                    .map(|p| p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.display().to_string()))
                    .collect::<Vec<_>>()
                    .join(", "),
                out.failure_summary(),
                tail(&out.stdout_text(), 800)
            ))
        }
    }

    /// `adb -s <serial> install -r [-g] <apk>`
    pub async fn install(
        &self,
        serial: &str,
        apk: &Path,
        grant_permissions: bool,
        timeout: Duration,
    ) -> Result<String, String> {
        self.install_command(serial, "", &[apk], grant_permissions, timeout)
            .await
    }

    /// `adb -s <serial> install-multiple -r [-g] <apk>...` (split APK package)
    pub async fn install_multiple(
        &self,
        serial: &str,
        apks: &[&Path],
        grant_permissions: bool,
        timeout: Duration,
    ) -> Result<String, String> {
        self.install_command(serial, "install-multiple", apks, grant_permissions, timeout)
            .await
    }

    /// `adb -s <serial> shell pm list packages` -> sorted unique package names.
    pub async fn list_packages(&self, serial: &str, timeout: Duration) -> Result<Vec<String>, String> {
        let out = self
            .shell(serial, &["pm", "list", "packages"], timeout)
            .await?;
        Ok(parse_package_list(&out.stdout_text()))
    }

    /// `adb -s <serial> exec-out screencap -p` -> PNG bytes.
    pub async fn screenshot(&self, serial: &str, timeout: Duration) -> Result<Vec<u8>, String> {
        let out = self
            .run_serial(serial, &["exec-out", "screencap", "-p"], timeout)
            .await?;
        if !out.success {
            return Err(format!("`adb exec-out screencap -p` failed: {}", out.failure_summary()));
        }
        if !out.stdout.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err(format!(
                "screencap did not return PNG data: {}",
                tail(&out.stdout_text(), 500)
            ));
        }
        Ok(out.stdout)
    }

    /// `adb version` -> first line of output (used by doctor).
    pub async fn version(&self, timeout: Duration) -> Result<String, String> {
        let out = self
            .run_via(vec!["version".to_string()], timeout)
            .await?;
        if out.success {
            Ok(out
                .stdout_text()
                .lines()
                .next()
                .unwrap_or("adb version")
                .trim()
                .to_string())
        } else {
            Err(out.failure_summary())
        }
    }
}

/// Parse `pm list packages` output (`package:com.example` per line).
pub fn parse_package_list(output: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    for line in output.lines() {
        let line = line.trim();
        if let Some(pkg) = line.strip_prefix("package:") {
            let pkg = pkg.trim();
            if !pkg.is_empty() {
                set.insert(pkg.to_string());
            }
        }
    }
    set.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_package_list() {
        let out = "package:com.google.android.gms\r\nwarning: something\npackage:com.android.vending\npackage:com.google.android.gms\npackage:\n";
        assert_eq!(
            parse_package_list(out),
            vec!["com.android.vending", "com.google.android.gms"]
        );
        assert!(parse_package_list("").is_empty());
    }
}
