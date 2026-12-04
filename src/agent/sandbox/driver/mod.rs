//! OS SandboxDriver abstraction, host capability probing, and fallback policy enforcement.

pub mod linux_bwrap;
pub mod linux_landlock;
pub mod linux_seccomp;
pub mod macos_seatbelt;
pub mod windows;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;

#[cfg(not(target_os = "windows"))]
use crate::agent::sandbox::policy::SandboxFallbackPolicy;
use crate::agent::sandbox::policy::{ExecutionPolicy, SandboxMode};
#[cfg(target_os = "linux")]
use crate::agent::sandbox::policy::{NetworkMode, ReadBoundary};
use crate::rpc::pb::SandboxCapabilities;
#[cfg(not(target_os = "windows"))]
use crate::rpc::pb::SandboxDriverKind;

use linux_landlock::LandlockSpec;

#[derive(Debug, Clone)]
pub struct SandboxLaunchSpec {
    pub policy: ExecutionPolicy,
    pub effective_root: PathBuf,
    pub cwd: PathBuf,
    pub volvoxcode_home: Option<PathBuf>,
    pub session_tmp_dir: PathBuf,
    pub shell_program: String,
    pub shell_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub proxy_uds_path: Option<PathBuf>,
    pub proxy_tcp_port: Option<u16>,
}

#[derive(Debug, Clone)]
pub struct PreparedCommand {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
    pub degraded_warning: Option<String>,
    pub landlock_pre_exec: Option<LandlockSpec>,
}

/// Cached host OS sandbox capabilities (probed once per daemon/process lifetime).
pub fn probe_host_sandbox() -> SandboxCapabilities {
    static CAPS: OnceLock<SandboxCapabilities> = OnceLock::new();
    CAPS.get_or_init(probe_host_sandbox_fresh).clone()
}

/// Freshly probes the host OS sandbox backend without caching (used by `vxc sandbox probe`).
pub fn probe_host_sandbox_fresh() -> SandboxCapabilities {
    #[cfg(target_os = "linux")]
    {
        let bwrap = linux_bwrap::probe_bwrap();
        if bwrap.available {
            return SandboxCapabilities {
                active_driver: SandboxDriverKind::LinuxBwrapSeccomp as i32,
                available: true,
                degraded: false,
                supports_workspace_only_read: true,
                supports_network_isolation: true,
                supports_domain_proxy: true,
                bwrap_path: bwrap.path.map(|p| p.to_string_lossy().into_owned()),
                unavailable_reason: None,
                remediation_hint: None,
            };
        }
        let ll_abi = linux_landlock::probe_landlock_abi();
        if ll_abi > 0 {
            return SandboxCapabilities {
                active_driver: SandboxDriverKind::LinuxLandlockSeccomp as i32,
                available: true,
                degraded: true,
                supports_workspace_only_read: false,
                supports_network_isolation: true,
                supports_domain_proxy: false,
                bwrap_path: bwrap.path.map(|p| p.to_string_lossy().into_owned()),
                unavailable_reason: bwrap.unavailable_reason,
                remediation_hint: bwrap.remediation_hint,
            };
        }
        SandboxCapabilities {
            active_driver: SandboxDriverKind::None as i32,
            available: false,
            degraded: false,
            supports_workspace_only_read: false,
            supports_network_isolation: false,
            supports_domain_proxy: false,
            bwrap_path: bwrap.path.map(|p| p.to_string_lossy().into_owned()),
            unavailable_reason: bwrap.unavailable_reason,
            remediation_hint: bwrap.remediation_hint,
        }
    }

    #[cfg(target_os = "macos")]
    {
        let has_seatbelt = std::path::Path::new("/usr/bin/sandbox-exec").is_file();
        SandboxCapabilities {
            active_driver: if has_seatbelt {
                SandboxDriverKind::MacosSeatbelt as i32
            } else {
                SandboxDriverKind::None as i32
            },
            available: has_seatbelt,
            degraded: false,
            supports_workspace_only_read: has_seatbelt,
            supports_network_isolation: has_seatbelt,
            supports_domain_proxy: has_seatbelt,
            bwrap_path: None,
            unavailable_reason: (!has_seatbelt).then(|| "/usr/bin/sandbox-exec not found".into()),
            remediation_hint: None,
        }
    }

    #[cfg(target_os = "windows")]
    {
        windows::capabilities_for_tier(windows::WindowsTier::Unavailable)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        SandboxCapabilities {
            active_driver: SandboxDriverKind::None as i32,
            available: false,
            degraded: false,
            supports_workspace_only_read: false,
            supports_network_isolation: false,
            supports_domain_proxy: false,
            bwrap_path: None,
            unavailable_reason: Some("OS sandboxing is not supported on this platform".into()),
            remediation_hint: None,
        }
    }
}

/// Prepares a shell/process command wrapped by the host OS sandbox driver according to
/// `spec.policy` and `SandboxFallbackPolicy`.
pub fn prepare_sandboxed_command(spec: &SandboxLaunchSpec) -> Result<PreparedCommand, String> {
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

    #[cfg(target_os = "linux")]
    {
        let bwrap = linux_bwrap::probe_bwrap();
        if bwrap.available {
            let bwrap_path = bwrap
                .path
                .ok_or_else(|| "bwrap path missing despite available=true".to_string())?;
            let vxc_exe = linux_bwrap::find_sandbox_helper_exe();
            let args =
                linux_bwrap::build_bwrap_args(spec, vxc_exe.as_deref(), bwrap.supports_proc)?;
            return Ok(PreparedCommand {
                program: bwrap_path.to_string_lossy().into_owned(),
                args,
                env: spec.env.clone(),
                cwd: spec.cwd.clone(),
                degraded_warning: None,
                landlock_pre_exec: None,
            });
        }

        // Tier-2 Landlock fallback when explicitly permitted & HOST_EXCEPT_DENIED
        let ll_abi = linux_landlock::probe_landlock_abi();
        if ll_abi > 0
            && spec.policy.sandbox.fallback == SandboxFallbackPolicy::AllowDegradedBackend
            && spec.policy.sandbox.filesystem.read_boundary == ReadBoundary::HostExceptDenied
            && matches!(
                spec.policy.sandbox.network.shell_mode,
                NetworkMode::Off | NetworkMode::Unrestricted
            )
        {
            let mut writable_dirs = vec![spec.effective_root.clone(), spec.session_tmp_dir.clone()];
            for extra in &spec.policy.sandbox.filesystem.extra_write_paths {
                writable_dirs.push(PathBuf::from(extra));
            }
            return Ok(PreparedCommand {
                program: spec.shell_program.clone(),
                args: spec.shell_args.clone(),
                env: spec.env.clone(),
                cwd: spec.cwd.clone(),
                degraded_warning: Some(format!(
                    "Running with degraded Linux Landlock ABI v{ll_abi} + seccomp backend (bwrap unavailable)"
                )),
                landlock_pre_exec: Some(LandlockSpec {
                    writable_dirs,
                    read_only_mode: spec.policy.sandbox.mode == SandboxMode::ReadOnly,
                    block_net: spec.policy.sandbox.network.shell_mode == NetworkMode::Off,
                }),
            });
        }

        handle_unavailable_fallback(
            spec,
            bwrap.unavailable_reason.as_deref(),
            bwrap.remediation_hint.as_deref(),
        )
    }

    #[cfg(target_os = "macos")]
    {
        if std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
            let args = macos_seatbelt::build_seatbelt_args(spec);
            return Ok(PreparedCommand {
                program: "/usr/bin/sandbox-exec".into(),
                args,
                env: spec.env.clone(),
                cwd: spec.cwd.clone(),
                degraded_warning: None,
                landlock_pre_exec: None,
            });
        }
        handle_unavailable_fallback(spec, Some("/usr/bin/sandbox-exec not found"), None)
    }

    #[cfg(target_os = "windows")]
    {
        windows::evaluate_windows_launch(spec, windows::WindowsTier::Unavailable)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let caps = probe_host_sandbox();
        handle_unavailable_fallback(
            spec,
            caps.unavailable_reason.as_deref(),
            caps.remediation_hint.as_deref(),
        )
    }
}

#[cfg(not(target_os = "windows"))]
fn handle_unavailable_fallback(
    spec: &SandboxLaunchSpec,
    reason: Option<&str>,
    hint: Option<&str>,
) -> Result<PreparedCommand, String> {
    let reason_str = reason.unwrap_or("OS sandbox backend unavailable");
    let hint_str = hint.map(|h| format!(" Hint: {h}")).unwrap_or_default();
    match spec.policy.sandbox.fallback {
        SandboxFallbackPolicy::FailClosed | SandboxFallbackPolicy::AllowDegradedBackend => Err(
            format!("OS sandbox required but unavailable ({reason_str}).{hint_str} Refusing to run unsandboxed (FAIL_CLOSED)."),
        ),
        SandboxFallbackPolicy::PromptUnsandboxed => Err(format!(
            "OS sandbox unavailable ({reason_str}); explicit unsandboxed approval required.{hint_str}"
        )),
        SandboxFallbackPolicy::AllowUnsandboxedWithWarning => Ok(PreparedCommand {
            program: spec.shell_program.clone(),
            args: spec.shell_args.clone(),
            env: spec.env.clone(),
            cwd: spec.cwd.clone(),
            degraded_warning: Some(format!(
                "WARNING: running UNSANDBOXED ({reason_str}).{hint_str}"
            )),
            landlock_pre_exec: None,
        }),
    }
}
