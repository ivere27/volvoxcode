//! Linux `PR_SET_NO_NEW_PRIVS` + `seccomp-bpf` + two-process UDS<->TCP relay helper
//! invoked as `vxc __sandbox-exec [--block-net] [--proxy-uds <path>] -- <prog> <args...>`.

#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::net::{TcpListener, TcpStream};
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
#[cfg(target_os = "linux")]
use std::os::unix::process::{CommandExt, ExitStatusExt};
#[cfg(target_os = "linux")]
use std::process::Command;

/// Entry point for the hidden internal helper `vxc __sandbox-exec ...`.
pub fn run_sandbox_exec_helper(args: &[String]) -> i32 {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = args;
        eprintln!("__sandbox-exec is only supported on Linux");
        126
    }

    #[cfg(target_os = "linux")]
    {
        run_linux_helper(args)
    }
}

#[cfg(target_os = "linux")]
fn run_linux_helper(args: &[String]) -> i32 {
    let mut block_net = false;
    let mut proxy_uds: Option<String> = None;
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--block-net" => {
                block_net = true;
                idx += 1;
            }
            "--proxy-uds" => {
                idx += 1;
                if idx >= args.len() {
                    eprintln!("__sandbox-exec: missing value for --proxy-uds");
                    return 126;
                }
                proxy_uds = Some(args[idx].clone());
                idx += 1;
            }
            "--" => {
                idx += 1;
                break;
            }
            other => {
                eprintln!("__sandbox-exec: unknown flag '{other}'");
                return 126;
            }
        }
    }

    if idx >= args.len() {
        eprintln!("__sandbox-exec: missing target command after '--'");
        return 126;
    }
    let prog = &args[idx];
    let prog_args = &args[idx + 1..];

    if let Some(uds_path) = proxy_uds {
        // Two-process supervisor/child architecture:
        // `execvp` destroys all threads in the calling process, so the relay MUST run in
        // the supervisor parent while the child executes the target shell under seccomp.
        run_with_uds_relay(&uds_path, prog, prog_args)
    } else {
        // Direct execvp path (no relay needed): apply NO_NEW_PRIVS + seccomp, then exec.
        if let Err(e) = apply_no_new_privs() {
            eprintln!("__sandbox-exec: PR_SET_NO_NEW_PRIVS failed: {e}");
            return 126;
        }
        if let Err(e) = install_seccomp_filter(block_net) {
            eprintln!("__sandbox-exec: seccomp install failed: {e}");
            return 126;
        }
        let err = Command::new(prog).args(prog_args).exec();
        eprintln!("__sandbox-exec: exec '{prog}' failed: {err}");
        127
    }
}

#[cfg(target_os = "linux")]
fn run_with_uds_relay(uds_path: &str, prog: &str, prog_args: &[String]) -> i32 {
    // 1. Bind loopback TCP listener while still single-threaded.
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(l) => l,
        Err(e) => {
            eprintln!("__sandbox-exec: failed to bind loopback relay: {e}");
            return 126;
        }
    };
    let relay_port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(e) => {
            eprintln!("__sandbox-exec: failed to get relay port: {e}");
            return 126;
        }
    };
    let proxy_url = format!("http://127.0.0.1:{relay_port}");

    // 2. Spawn child with async-signal-safe pre_exec (PDEATHSIG + NO_NEW_PRIVS + seccomp).
    let mut cmd = Command::new(prog);
    cmd.args(prog_args);
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        cmd.env(key, &proxy_url);
    }
    cmd.env("NO_PROXY", "");
    cmd.env("no_proxy", "");

    // SAFETY: pre_exec executes only async-signal-safe `prctl` syscalls.
    unsafe {
        cmd.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            apply_no_new_privs()?;
            // Allow loopback AF_INET to reach 127.0.0.1:<relay_port> inside --unshare-net;
            // still block ptrace, mount, bpf, AF_VSOCK, etc.
            install_seccomp_filter(false)?;
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("__sandbox-exec: failed to spawn '{prog}': {e}");
            return 127;
        }
    };

    // Install async-signal-safe SIGTERM/SIGINT forwarders so graceful termination signals
    // sent to the relay supervisor propagate cleanly to the sandboxed child.
    let child_pid = child.id() as libc::pid_t;
    SUPERVISOR_CHILD_PID.store(child_pid, std::sync::atomic::Ordering::Release);
    install_supervisor_signal_forwarders();

    // 3. Spawn background relay acceptor thread (exits when supervisor exits).
    let uds_owned = uds_path.to_string();
    std::thread::spawn(move || {
        for incoming in listener.incoming().flatten() {
            let uds = uds_owned.clone();
            std::thread::spawn(move || {
                let _ = relay_tcp_to_uds(incoming, &uds);
            });
        }
    });

    // 4. Wait for child and exit with its exact exit code / signal code.
    let exit_code = match child.wait() {
        Ok(status) => {
            if let Some(code) = status.code() {
                code
            } else if let Some(sig) = status.signal() {
                128 + sig
            } else {
                1
            }
        }
        Err(e) => {
            eprintln!("__sandbox-exec: waitpid failed: {e}");
            1
        }
    };
    SUPERVISOR_CHILD_PID.store(0, std::sync::atomic::Ordering::Release);
    exit_code
}

#[cfg(target_os = "linux")]
static SUPERVISOR_CHILD_PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

#[cfg(target_os = "linux")]
extern "C" fn forward_signal_to_child(sig: libc::c_int) {
    let pid = SUPERVISOR_CHILD_PID.load(std::sync::atomic::Ordering::Acquire);
    if pid > 0 {
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

#[cfg(target_os = "linux")]
fn install_supervisor_signal_forwarders() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = forward_signal_to_child as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = libc::SA_RESTART;
        let _ = libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

#[cfg(target_os = "linux")]
fn relay_tcp_to_uds(tcp: TcpStream, uds_path: &str) -> io::Result<()> {
    let uds = UnixStream::connect(uds_path)?;
    let mut tcp_read = tcp.try_clone()?;
    let mut tcp_write = tcp;
    let mut uds_read = uds.try_clone()?;
    let mut uds_write = uds;

    let t1 = std::thread::spawn(move || {
        let _ = io::copy(&mut tcp_read, &mut uds_write);
        let _ = uds_write.shutdown(std::net::Shutdown::Write);
    });
    let _ = io::copy(&mut uds_read, &mut tcp_write);
    let _ = tcp_write.shutdown(std::net::Shutdown::Write);
    let _ = t1.join();
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn apply_no_new_privs() -> io::Result<()> {
    let rc = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Installs a compact `seccomp-bpf` filter blocking dangerous syscalls (`ptrace`,
/// `process_vm_readv`, `process_vm_writev`, `mount`, `umount2`, `bpf`, `kexec_load`,
/// `init_module`, `finit_module`), `AF_VSOCK` sockets, and (when `block_net == true`)
/// `AF_INET` / `AF_INET6` sockets.
#[cfg(target_os = "linux")]
pub(crate) fn install_seccomp_filter(block_net: bool) -> io::Result<()> {
    const BPF_LD: u16 = 0x00;
    const BPF_W: u16 = 0x00;
    const BPF_ABS: u16 = 0x20;
    const BPF_JMP: u16 = 0x05;
    const BPF_JEQ: u16 = 0x10;
    const BPF_K: u16 = 0x00;
    const BPF_RET: u16 = 0x06;

    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    const EPERM_RET: u32 = SECCOMP_RET_ERRNO | (libc::EPERM as u32 & 0x0000_ffff);

    // Offsets into `struct seccomp_data`
    const OFFSET_NR: u32 = 0;
    const OFFSET_ARCH: u32 = 4;
    const OFFSET_ARG0: u32 = 16;

    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH_CURRENT: u32 = 0xc000_003e; // AUDIT_ARCH_X86_64
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH_CURRENT: u32 = 0xc000_00b7; // AUDIT_ARCH_AARCH64

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = block_net;
        return Ok(());
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let mut filter: Vec<libc::sock_filter> = Vec::with_capacity(48);
        let stmt = |code: u16, k: u32| libc::sock_filter {
            code,
            jt: 0,
            jf: 0,
            k,
        };
        let jump = |code: u16, k: u32, jt: u8, jf: u8| libc::sock_filter { code, jt, jf, k };

        // Load arch; if unexpected arch, return EPERM
        filter.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFFSET_ARCH));
        filter.push(jump(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_CURRENT, 1, 0));
        filter.push(stmt(BPF_RET | BPF_K, EPERM_RET));

        // Load syscall number
        filter.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFFSET_NR));

        let blocked_syscalls: &[i64] = &[
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_bpf,
            libc::SYS_kexec_load,
            libc::SYS_init_module,
            libc::SYS_finit_module,
        ];

        for &nr in blocked_syscalls {
            filter.push(jump(BPF_JMP | BPF_JEQ | BPF_K, nr as u32, 0, 1));
            filter.push(stmt(BPF_RET | BPF_K, EPERM_RET));
        }

        // Inspect socket(domain, ...)
        let socket_checks = if block_net { 3u8 } else { 1u8 };
        // If nr == SYS_socket, enter domain checks; else jump past them to ALLOW.
        let skip_len = 1 + socket_checks * 2;
        filter.push(jump(
            BPF_JMP | BPF_JEQ | BPF_K,
            libc::SYS_socket as u32,
            0,
            skip_len,
        ));
        // Load arg0 (domain)
        filter.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFFSET_ARG0));
        // Always block AF_VSOCK (40)
        filter.push(jump(BPF_JMP | BPF_JEQ | BPF_K, 40, 0, 1));
        filter.push(stmt(BPF_RET | BPF_K, EPERM_RET));

        if block_net {
            filter.push(jump(BPF_JMP | BPF_JEQ | BPF_K, libc::AF_INET as u32, 0, 1));
            filter.push(stmt(BPF_RET | BPF_K, EPERM_RET));
            filter.push(jump(BPF_JMP | BPF_JEQ | BPF_K, libc::AF_INET6 as u32, 0, 1));
            filter.push(stmt(BPF_RET | BPF_K, EPERM_RET));
        }

        filter.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));

        let prog = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_mut_ptr(),
        };
        let rc = unsafe {
            libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &prog as *const libc::sock_fprog,
                0,
                0,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
