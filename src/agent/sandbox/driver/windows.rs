//! Windows OS sandbox driver:
//! - Tier 1 (Win11 24H2+, build >= 26100): AppContainer (`supports_network_isolation = true`)
//! - Tier 2 (Win10 / Win11 < 24H2): Restricted Token + Low Integrity (`S-1-16-4096`) + `WindowsJob`
//!   (`degraded = true, supports_network_isolation = false`).
//!
//! Honest capability reporting & `FAIL_CLOSED` interaction (Section 7.3):
//! Tier-2 does NOT block outbound sockets at the kernel level, so when `shell_mode` requires
//! network isolation (`Off | Allowlist | AllowPublic`) and only Tier-2 is available:
//! - `FAIL_CLOSED` (default) refuses shell execution with remediation hint
//! - `ALLOW_DEGRADED_BACKEND` runs with explicit session warning
//! - `PROMPT_UNSANDBOXED` requires interactive confirmation with warning.

use crate::agent::sandbox::policy::{NetworkMode, SandboxFallbackPolicy, SandboxMode};
use crate::rpc::pb::{SandboxCapabilities, SandboxDriverKind};

use super::{PreparedCommand, SandboxLaunchSpec};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsTier {
    AppContainer,
    RestrictedToken,
    /// Honest runtime state when neither Win32 AppContainer nor Restricted Token
    /// process spawning is active/implemented on the current build.
    Unavailable,
}

/// Evaluates Windows sandbox capabilities for a detected tier (pure helper for cross-platform tests).
pub fn capabilities_for_tier(tier: WindowsTier) -> SandboxCapabilities {
    match tier {
        WindowsTier::AppContainer => SandboxCapabilities {
            active_driver: SandboxDriverKind::WindowsAppcontainer as i32,
            available: true,
            degraded: false,
            supports_workspace_only_read: false,
            supports_network_isolation: true,
            supports_domain_proxy: true,
            bwrap_path: None,
            unavailable_reason: None,
            remediation_hint: None,
        },
        WindowsTier::RestrictedToken => SandboxCapabilities {
            active_driver: SandboxDriverKind::WindowsRestrictedToken as i32,
            available: true,
            degraded: true,
            supports_workspace_only_read: false,
            supports_network_isolation: false,
            supports_domain_proxy: false,
            bwrap_path: None,
            unavailable_reason: Some(
                "Windows Tier-2 Restricted Token + Low Integrity does not enforce OS-level network isolation."
                    .into(),
            ),
            remediation_hint: Some(
                "Upgrade to Windows 11 24H2+, run inside WSL2 (for bwrap+seccomp), or explicitly set sandbox.fallback = ALLOW_DEGRADED_BACKEND."
                    .into(),
            ),
        },
        WindowsTier::Unavailable => SandboxCapabilities {
            active_driver: SandboxDriverKind::None as i32,
            available: false,
            degraded: false,
            supports_workspace_only_read: false,
            supports_network_isolation: false,
            supports_domain_proxy: false,
            bwrap_path: None,
            unavailable_reason: Some(
                "Native Windows OS sandboxing (AppContainer / Restricted Token) is not yet implemented in this build."
                    .into(),
            ),
            remediation_hint: Some(
                "Run inside WSL2 for full Linux bwrap+seccomp isolation, or explicitly set sandbox.fallback = ALLOW_UNSANDBOXED_WITH_WARNING."
                    .into(),
            ),
        },
    }
}

/// Evaluates whether a Windows launch spec can proceed under the given tier + fallback policy.
pub fn evaluate_windows_launch(
    spec: &SandboxLaunchSpec,
    tier: WindowsTier,
) -> Result<PreparedCommand, String> {
    if spec.policy.is_yolo() || spec.policy.sandbox.mode == SandboxMode::Unrestricted {
        return Ok(PreparedCommand {
            program: spec.shell_program.clone(),
            args: spec.shell_args.clone(),
            env: spec.env.clone(),
            cwd: spec.cwd.clone(),
            degraded_warning: None,
            landlock_pre_exec: None,
        });
    }

    if tier == WindowsTier::Unavailable {
        let caps = capabilities_for_tier(tier);
        let reason = caps.unavailable_reason.unwrap_or_default();
        let hint = caps.remediation_hint.unwrap_or_default();
        return match spec.policy.sandbox.fallback {
            SandboxFallbackPolicy::FailClosed | SandboxFallbackPolicy::AllowDegradedBackend => {
                Err(format!(
                    "Windows OS sandbox unavailable ({reason}) {hint} Refusing to execute unsandboxed (FAIL_CLOSED)."
                ))
            }
            SandboxFallbackPolicy::PromptUnsandboxed => Err(format!(
                "Windows OS sandbox unavailable ({reason}); explicit unsandboxed approval required. {hint}"
            )),
            SandboxFallbackPolicy::AllowUnsandboxedWithWarning => Ok(PreparedCommand {
                program: spec.shell_program.clone(),
                args: spec.shell_args.clone(),
                env: spec.env.clone(),
                cwd: spec.cwd.clone(),
                degraded_warning: Some(format!(
                    "WARNING: OS sandbox is unavailable on Windows ({reason}); running UNSANDBOXED with host privileges. {hint}"
                )),
                landlock_pre_exec: None,
            }),
        };
    }

    let needs_net_isolation = matches!(
        spec.policy.sandbox.network.shell_mode,
        NetworkMode::Off | NetworkMode::Allowlist | NetworkMode::AllowPublic
    );

    if tier == WindowsTier::RestrictedToken && needs_net_isolation {
        let caps = capabilities_for_tier(tier);
        let reason = caps.unavailable_reason.unwrap_or_default();
        let hint = caps.remediation_hint.unwrap_or_default();
        match spec.policy.sandbox.fallback {
            SandboxFallbackPolicy::FailClosed => {
                return Err(format!(
                    "Windows OS network isolation unavailable ({reason}) {hint} Refusing to execute (FAIL_CLOSED)."
                ));
            }
            SandboxFallbackPolicy::PromptUnsandboxed => {
                return Err(format!(
                    "Network isolation unavailable (Windows Tier-2); explicit approval required. {hint}"
                ));
            }
            SandboxFallbackPolicy::AllowDegradedBackend
            | SandboxFallbackPolicy::AllowUnsandboxedWithWarning => {
                return Ok(PreparedCommand {
                    program: spec.shell_program.clone(),
                    args: spec.shell_args.clone(),
                    env: spec.env.clone(),
                    cwd: spec.cwd.clone(),
                    degraded_warning: Some(format!(
                        "WARNING: Windows Tier-2 Restricted Token active; OS network isolation is inactive. {hint}"
                    )),
                    landlock_pre_exec: None,
                });
            }
        }
    }

    Ok(PreparedCommand {
        program: spec.shell_program.clone(),
        args: spec.shell_args.clone(),
        env: spec.env.clone(),
        cwd: spec.cwd.clone(),
        degraded_warning: None,
        landlock_pre_exec: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::sandbox::policy::ExecutionPolicy;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn sample_spec(policy: ExecutionPolicy) -> SandboxLaunchSpec {
        SandboxLaunchSpec {
            policy,
            effective_root: PathBuf::from("C:\\repo"),
            cwd: PathBuf::from("C:\\repo"),
            volvoxcode_home: Some(PathBuf::from("C:\\Users\\dev\\.volvoxcode")),
            session_tmp_dir: PathBuf::from("C:\\Users\\dev\\.volvoxcode\\tmp\\ses_1"),
            shell_program: "powershell.exe".into(),
            shell_args: vec!["-Command".into(), "echo hi".into()],
            env: BTreeMap::new(),
            proxy_uds_path: None,
            proxy_tcp_port: None,
        }
    }

    #[test]
    fn windows_tier2_fail_closed_blocks_when_net_isolation_required() {
        let caps = capabilities_for_tier(WindowsTier::RestrictedToken);
        assert!(caps.degraded);
        assert!(!caps.supports_network_isolation);

        // Default coding preset has shell_mode = OFF + fallback = FAIL_CLOSED -> refused on Tier-2
        let spec = sample_spec(ExecutionPolicy::default_coding());
        let err = evaluate_windows_launch(&spec, WindowsTier::RestrictedToken).unwrap_err();
        assert!(err.contains("FAIL_CLOSED"), "{err}");

        // Explicit ALLOW_DEGRADED_BACKEND succeeds with warning
        let mut degraded_pol = ExecutionPolicy::default_coding();
        degraded_pol.sandbox.fallback = SandboxFallbackPolicy::AllowDegradedBackend;
        let prep =
            evaluate_windows_launch(&sample_spec(degraded_pol), WindowsTier::RestrictedToken)
                .unwrap();
        assert!(prep.degraded_warning.is_some());

        // Tier-1 AppContainer succeeds without warning
        let prep_t1 = evaluate_windows_launch(&spec, WindowsTier::AppContainer).unwrap();
        assert!(prep_t1.degraded_warning.is_none());
    }

    #[test]
    fn windows_unavailable_tier_reports_none_and_refuses_degraded_pretense() {
        let caps = capabilities_for_tier(WindowsTier::Unavailable);
        assert_eq!(caps.active_driver, SandboxDriverKind::None as i32);
        assert!(!caps.available);
        assert!(!caps.degraded);

        // Both FAIL_CLOSED and ALLOW_DEGRADED_BACKEND must refuse when no OS backend exists
        for fb in [
            SandboxFallbackPolicy::FailClosed,
            SandboxFallbackPolicy::AllowDegradedBackend,
        ] {
            let mut pol = ExecutionPolicy::default_coding();
            pol.sandbox.fallback = fb;
            let err =
                evaluate_windows_launch(&sample_spec(pol), WindowsTier::Unavailable).unwrap_err();
            assert!(err.contains("unavailable"), "{err}");
        }

        // Only ALLOW_UNSANDBOXED_WITH_WARNING proceeds with an honest UNSANDBOXED warning
        let mut pol = ExecutionPolicy::default_coding();
        pol.sandbox.fallback = SandboxFallbackPolicy::AllowUnsandboxedWithWarning;
        let prep = evaluate_windows_launch(&sample_spec(pol), WindowsTier::Unavailable).unwrap();
        let warn = prep.degraded_warning.expect("must warn when unsandboxed");
        assert!(warn.contains("UNSANDBOXED"), "{warn}");
    }
}
