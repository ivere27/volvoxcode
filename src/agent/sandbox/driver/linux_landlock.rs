//! Linux Tier-2 degraded sandbox driver: kernel Landlock (5.13+) + `seccomp-bpf`.
//!
//! Only activates when `bwrap` is unavailable AND `fallback == AllowDegradedBackend`
//! AND `read_boundary == HostExceptDenied`.

use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct LandlockSpec {
    pub writable_dirs: Vec<PathBuf>,
    pub read_only_mode: bool,
    pub block_net: bool,
}

/// Probes kernel Landlock ABI version (0 if unsupported).
pub fn probe_landlock_abi() -> i32 {
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
    #[cfg(target_os = "linux")]
    {
        const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
        let ver = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<libc::c_void>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if ver > 0 {
            ver as i32
        } else {
            0
        }
    }
}

/// Applies Landlock filesystem write restriction + `PR_SET_NO_NEW_PRIVS` + `seccomp`.
/// Intended to be called in `pre_exec` right before `exec`.
#[cfg(target_os = "linux")]
pub fn apply_landlock_and_seccomp(spec: &LandlockSpec) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    super::linux_seccomp::apply_no_new_privs()?;

    // Landlock constants (ABI v1)
    const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
    const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
    const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
    const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
    const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
    const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
    const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
    const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
    const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
    const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
    const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
    const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
    const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;

    const ALL_READ: u64 =
        LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;
    const ALL_WRITE: u64 = LANDLOCK_ACCESS_FS_WRITE_FILE
        | LANDLOCK_ACCESS_FS_REMOVE_DIR
        | LANDLOCK_ACCESS_FS_REMOVE_FILE
        | LANDLOCK_ACCESS_FS_MAKE_CHAR
        | LANDLOCK_ACCESS_FS_MAKE_DIR
        | LANDLOCK_ACCESS_FS_MAKE_REG
        | LANDLOCK_ACCESS_FS_MAKE_SOCK
        | LANDLOCK_ACCESS_FS_MAKE_FIFO
        | LANDLOCK_ACCESS_FS_MAKE_BLOCK
        | LANDLOCK_ACCESS_FS_MAKE_SYM;

    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
    }
    #[repr(C)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

    let attr = LandlockRulesetAttr {
        handled_access_fs: ALL_READ | ALL_WRITE,
    };
    let ruleset_fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const LandlockRulesetAttr,
            std::mem::size_of::<LandlockRulesetAttr>(),
            0u32,
        )
    };
    if ruleset_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let ruleset_fd = ruleset_fd as libc::c_int;

    let add_path_rule = |path: &std::path::Path, access: u64| {
        if let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) {
            let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
            if fd >= 0 {
                let rule = LandlockPathBeneathAttr {
                    allowed_access: access,
                    parent_fd: fd,
                };
                unsafe {
                    libc::syscall(
                        libc::SYS_landlock_add_rule,
                        ruleset_fd,
                        LANDLOCK_RULE_PATH_BENEATH,
                        &rule as *const LandlockPathBeneathAttr,
                        0u32,
                    );
                    libc::close(fd);
                }
            }
        }
    };

    // Allow read-only across `/` (HOST_EXCEPT_DENIED)
    add_path_rule(std::path::Path::new("/"), ALL_READ);

    // Allow writes strictly to permitted directories
    if !spec.read_only_mode {
        for dir in &spec.writable_dirs {
            add_path_rule(dir, ALL_READ | ALL_WRITE);
        }
    }

    let rc = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset_fd, 0u32) };
    unsafe {
        libc::close(ruleset_fd);
    }
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }

    super::linux_seccomp::install_seccomp_filter(spec.block_net)?;
    Ok(())
}
