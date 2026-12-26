use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use crate::util::tail;

/// A single external command to execute (no shell involved).
#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    /// Extra environment variables layered on top of the inherited environment.
    /// Used to point `cvd` and `adb` at the shared cvd HOME.
    pub env: Vec<(String, OsString)>,
    pub timeout: Duration,
}

impl CommandSpec {
    pub fn new(program: impl Into<String>, args: Vec<String>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            args,
            env: Vec::new(),
            timeout,
        }
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Human-readable command line, e.g. `` `cvd --group_name=avmm_x status --print` ``.
    pub fn display(&self) -> String {
        let mut s = self.program.clone();
        for a in &self.args {
            s.push(' ');
            s.push_str(a);
        }
        s
    }
}

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub status_code: Option<i32>,
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// Compact description of a failed command for API error messages.
    pub fn failure_summary(&self) -> String {
        let code = match self.status_code {
            Some(c) => format!("exit code {c}"),
            None => "terminated by signal".to_string(),
        };
        let mut parts = vec![code];
        let stderr = tail(&self.stderr_text(), 1200);
        if !stderr.is_empty() {
            parts.push(format!("stderr: {stderr}"));
        }
        let stdout = tail(&self.stdout_text(), 1200);
        if !stdout.is_empty() {
            parts.push(format!("stdout: {stdout}"));
        }
        parts.join("; ")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("failed to spawn `{program}`: {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("`{program}` timed out after {secs}s")]
    Timeout { program: String, secs: u64 },
}

/// Run a command to completion, capturing stdout/stderr.
///
/// On timeout the future holding the child is dropped; `kill_on_drop(true)` then kills
/// the child process so a hung `cvd`/`adb` cannot leak.
pub async fn run(spec: CommandSpec) -> Result<CommandOutput, CommandError> {
    let program = spec.program.clone();
    let mut cmd = Command::new(&program);
    cmd.args(&spec.args)
        .envs(spec.env.iter().map(|(k, v)| (k.as_str(), v.as_os_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = cmd.spawn().map_err(|source| CommandError::Spawn {
        program: program.clone(),
        source,
    })?;

    match tokio::time::timeout(spec.timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => Ok(CommandOutput {
            status_code: output.status.code(),
            success: output.status.success(),
            stdout: output.stdout,
            stderr: output.stderr,
        }),
        Ok(Err(source)) => Err(CommandError::Spawn {
            program,
            source,
        }),
        Err(_) => Err(CommandError::Timeout {
            program,
            secs: spec.timeout.as_secs(),
        }),
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Resolve an executable the same way a shell would: a path containing a separator is
/// checked directly, a bare name is searched on `PATH`.
pub fn find_executable(program: &str) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    let as_path = Path::new(program);
    if program.contains('/') || program.contains('\\') {
        return is_executable(as_path).then(|| as_path.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn captures_stdout_and_exit_code() {
        let spec = CommandSpec::new(
            "sh",
            vec!["-c".into(), "echo hello; echo oops >&2; exit 3".into()],
            Duration::from_secs(5),
        );
        let out = run(spec).await.expect("run");
        assert!(!out.success);
        assert_eq!(out.status_code, Some(3));
        assert_eq!(out.stdout_text().trim(), "hello");
        assert_eq!(out.stderr_text().trim(), "oops");
        assert!(out.failure_summary().contains("exit code 3"));
    }

    #[tokio::test]
    async fn extra_env_is_applied() {
        let spec = CommandSpec::new(
            "sh",
            vec!["-c".into(), "printf %s \"$AVMM_TEST_ENV\"".into()],
            Duration::from_secs(5),
        )
        .env("AVMM_TEST_ENV", "value-123");
        let out = run(spec).await.expect("run");
        assert!(out.success);
        assert_eq!(out.stdout_text(), "value-123");
    }

    #[tokio::test]
    async fn timeout_kills_process() {
        let spec = CommandSpec::new(
            "sh",
            vec!["-c".into(), "sleep 30".into()],
            Duration::from_millis(150),
        );
        let err = run(spec).await.expect_err("must time out");
        assert!(matches!(err, CommandError::Timeout { .. }), "got {err:?}");
    }

    #[test]
    fn missing_program_is_spawn_error() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let spec = CommandSpec::new(
            "/definitely/not/a/real/binary-avmm",
            vec![],
            Duration::from_secs(1),
        );
        let err = rt.block_on(run(spec)).expect_err("must fail");
        assert!(matches!(err, CommandError::Spawn { .. }));
    }

    #[test]
    fn find_executable_resolves_sh_and_rejects_missing() {
        assert!(find_executable("sh").is_some());
        assert!(find_executable("avmm-definitely-not-a-binary").is_none());
        assert!(find_executable("").is_none());
    }
}
