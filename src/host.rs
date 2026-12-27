//! Host platform guard for Cuttlefish and `adb` execution.
//!
//! Cuttlefish/crosvm is Linux/KVM-only. Production requests use
//! [`HostPolicy::LinuxOnly`], while integration tests explicitly opt into
//! [`HostPolicy::TestFakes`] so shell-script doubles can run on any host.

use std::fmt;

/// Policy controlling whether device tools may be executed on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPolicy {
    /// Production policy: device tools may only run on Linux.
    LinuxOnly,
    /// Test-only policy: allow fake shell-script tools on any host.
    TestFakes,
}

impl HostPolicy {
    /// Whether tool execution is allowed on the current target OS.
    pub fn allows_tool_execution(self) -> bool {
        self.allows_on(std::env::consts::OS)
    }

    /// Platform check factored over the OS name so tests can cover non-Linux hosts.
    pub fn allows_on(self, os: &str) -> bool {
        os == "linux" || matches!(self, Self::TestFakes)
    }

    /// Fail fast with an explanatory error when tool execution is not allowed.
    pub fn check(self, operation: &str) -> Result<(), String> {
        if self.allows_tool_execution() {
            return Ok(());
        }
        Err(HostDenied {
            operation,
            os: std::env::consts::OS,
        }
        .to_string())
    }
}

struct HostDenied<'a> {
    operation: &'a str,
    os: &'a str,
}

impl fmt::Display for HostDenied<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} is disabled on this host ('{}'): Cuttlefish requires Linux with /dev/kvm. Run avmm on a Linux host or a Linux VM with nested virtualization.",
            self.operation, self.os
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_only_policy_is_restricted_to_linux() {
        assert!(HostPolicy::LinuxOnly.allows_on("linux"));
        assert!(!HostPolicy::LinuxOnly.allows_on("macos"));
    }

    #[test]
    fn test_fakes_policy_allows_any_host() {
        assert!(HostPolicy::TestFakes.allows_on("macos"));
        assert!(HostPolicy::TestFakes.allows_on("linux"));
    }

    #[test]
    fn denial_message_names_operation_and_host() {
        let message = HostDenied {
            operation: "device creation",
            os: "macos",
        }
        .to_string();
        assert!(message.contains("device creation"));
        assert!(message.contains("macos"));
        assert!(message.contains("requires Linux"));
    }
}
