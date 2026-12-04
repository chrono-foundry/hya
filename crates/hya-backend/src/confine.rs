//! Native pre-Tokio self-sandboxing launcher (`hya __confine`).
//!
//! Replaces `bun confine.ts <readable>... -- <program> <args>...` on Linux
//! (~0.5 ms vs ~45–51 ms Bun startup) with identical security guarantees and
//! exit codes:
//! - Exit 97: sandbox unavailable or invalid invocation (caller may fall back).
//! - Exit 98: `execve` failed after applying the sandbox.
//! - Empty environment passed to `<program>`.

use std::ffi::OsString;

/// Check whether argv invokes `hya __confine ...` and execute it directly
/// before Tokio or CLI parsing initializes. Does not return when matched.
pub(crate) fn maybe_run() {
    let mut args = std::env::args_os();
    let _exe = args.next();
    if args.next().as_deref() != Some(std::ffi::OsStr::new("__confine")) {
        return;
    }
    let rest: Vec<OsString> = args.collect();
    run_confine(&rest);
}

fn unavailable(reason: &str) -> ! {
    eprintln!("{reason}");
    std::process::exit(97);
}

#[cfg(target_os = "linux")]
fn run_confine(args: &[OsString]) -> ! {
    use std::ffi::CString;
    use std::io::{Read as _, Seek as _, SeekFrom};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};

    const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
    const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

    const EXECUTE: u64 = 1 << 0;
    const WRITE_FILE: u64 = 1 << 1;
    const READ_FILE: u64 = 1 << 2;
    const READ_DIR: u64 = 1 << 3;
    const FILE_RIGHTS: u64 = EXECUTE | WRITE_FILE | READ_FILE | (1 << 14) | (1 << 15);

    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
        scoped: u64,
    }

    #[repr(C, packed)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    #[repr(C)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    let Some(separator) = args.iter().position(|arg| arg == "--") else {
        unavailable("usage: hya __confine <readable>... -- <program> <args>...");
    };
    let program = &args[separator + 1..];
    if program.is_empty() {
        unavailable("usage: hya __confine <readable>... -- <program> <args>...");
    }

    let mut readable: Vec<PathBuf> = Vec::with_capacity(separator);
    for raw in &args[..separator] {
        match std::fs::canonicalize(Path::new(raw)) {
            Ok(path) => readable.push(path),
            Err(error) => unavailable(&format!(
                "cannot resolve readable path {}: {error}",
                Path::new(raw).display()
            )),
        }
    }
    let executable = match std::fs::canonicalize(Path::new(&program[0])) {
        Ok(path) => path,
        Err(error) => unavailable(&format!(
            "cannot resolve program {}: {error}",
            Path::new(&program[0]).display()
        )),
    };

    // SAFETY: `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)`
    // queries the kernel ABI version without touching any pointers.
    let abi = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if abi < 1 {
        let err = std::io::Error::last_os_error();
        unavailable(&format!(
            "Landlock is not available in this kernel ({err}); enable CONFIG_SECURITY_LANDLOCK and the landlock LSM"
        ));
    }

    let mut handled_fs = (1u64 << 13) - 1;
    if abi >= 2 {
        handled_fs |= 1 << 13;
    }
    if abi >= 3 {
        handled_fs |= 1 << 14;
    }
    if abi >= 5 {
        handled_fs |= 1 << 15;
    }
    let attr = LandlockRulesetAttr {
        handled_access_fs: handled_fs,
        handled_access_net: if abi >= 4 { 3 } else { 0 },
        scoped: if abi >= 6 { 3 } else { 0 },
    };
    let attr_size: usize = if abi >= 6 {
        24
    } else if abi >= 4 {
        16
    } else {
        8
    };
    // SAFETY: `attr` is initialized for at least `attr_size` bytes.
    let ruleset = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            (&raw const attr).cast::<libc::c_void>(),
            attr_size,
            0u32,
        )
    } as i32;
    if ruleset < 0 {
        let err = std::io::Error::last_os_error();
        unavailable(&format!("landlock_create_ruleset failed ({err})"));
    }

    let allow = |path: &Path, access: u64| {
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return;
        };
        // SAFETY: `c_path` is a valid NUL-terminated string.
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 {
            return;
        }
        let is_dir = std::fs::metadata(path).is_ok_and(|meta| meta.is_dir());
        let rule = LandlockPathBeneathAttr {
            allowed_access: if is_dir { access } else { access & FILE_RIGHTS },
            parent_fd: fd,
        };
        // SAFETY: `ruleset` is a valid Landlock fd and `rule` is packed as required.
        let rc = unsafe {
            libc::syscall(
                SYS_LANDLOCK_ADD_RULE,
                ruleset,
                LANDLOCK_RULE_PATH_BENEATH,
                (&raw const rule).cast::<libc::c_void>(),
                0u32,
            )
        };
        // SAFETY: `fd` was opened above and is no longer needed after `add_rule`.
        unsafe {
            libc::close(fd);
        }
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            unavailable(&format!(
                "landlock_add_rule {} failed ({err})",
                path.display()
            ));
        }
    };

    for base in [
        "/usr",
        "/lib",
        "/lib64",
        "/lib32",
        "/bin",
        "/etc/ld.so.cache",
    ] {
        allow(Path::new(base), READ_FILE | READ_DIR);
    }
    for path in &readable {
        allow(path, READ_FILE | READ_DIR);
    }
    if let Some(parent) = executable.parent() {
        allow(parent, READ_FILE | READ_DIR | EXECUTE);
    }
    if let Some(interp) = read_elf_interpreter(&executable) {
        let interp_path = Path::new(&interp);
        allow(interp_path, READ_FILE | EXECUTE);
        if let Ok(real_interp) = std::fs::canonicalize(interp_path) {
            allow(&real_interp, READ_FILE | EXECUTE);
        }
    }
    allow(
        Path::new(&format!("/proc/{}", std::process::id())),
        READ_FILE | READ_DIR,
    );
    allow(Path::new("/dev/null"), READ_FILE | WRITE_FILE);
    allow(Path::new("/dev/urandom"), READ_FILE);

    #[cfg(target_arch = "x86_64")]
    let (audit, sys_socket, sys_socketpair): (u32, u32, u32) = (0xc000_003e, 41, 53);
    #[cfg(target_arch = "aarch64")]
    let (audit, sys_socket, sys_socketpair): (u32, u32, u32) = (0xc000_00b7, 198, 199);
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    unavailable("seccomp filter not defined for this CPU architecture");

    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JMP_JEQ_K: u16 = 0x15;
    const BPF_RET_K: u16 = 0x06;
    let filter: [SockFilter; 8] = [
        SockFilter {
            code: BPF_LD_W_ABS,
            jt: 0,
            jf: 0,
            k: 4,
        },
        SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: 1,
            jf: 0,
            k: audit,
        },
        SockFilter {
            code: BPF_RET_K,
            jt: 0,
            jf: 0,
            k: 0x8000_0000, // SECCOMP_RET_KILL_PROCESS
        },
        SockFilter {
            code: BPF_LD_W_ABS,
            jt: 0,
            jf: 0,
            k: 0,
        },
        SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: 2,
            jf: 0,
            k: sys_socket,
        },
        SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: 1,
            jf: 0,
            k: sys_socketpair,
        },
        SockFilter {
            code: BPF_RET_K,
            jt: 0,
            jf: 0,
            k: 0x7fff_0000, // SECCOMP_RET_ALLOW
        },
        SockFilter {
            code: BPF_RET_K,
            jt: 0,
            jf: 0,
            k: 0x0005_0001, // SECCOMP_RET_ERRNO | EPERM
        },
    ];
    let fprog = SockFprog {
        len: filter.len() as u16,
        filter: filter.as_ptr(),
    };

    // SAFETY: `PR_SET_NO_NEW_PRIVS` is required before Landlock/seccomp.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        let err = std::io::Error::last_os_error();
        unavailable(&format!("no_new_privs failed ({err})"));
    }
    // SAFETY: `ruleset` is a valid Landlock ruleset descriptor.
    let restricted = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset, 0u32) };
    // SAFETY: close the ruleset fd regardless of result.
    unsafe {
        libc::close(ruleset);
    }
    if restricted != 0 {
        let err = std::io::Error::last_os_error();
        unavailable(&format!("landlock_restrict_self failed ({err})"));
    }
    // SAFETY: `fprog` points to our stack-allocated 8-instruction BPF program.
    if unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &raw const fprog,
            0,
            0,
        )
    } != 0
    {
        let err = std::io::Error::last_os_error();
        unavailable(&format!("seccomp filter failed ({err})"));
    }

    let c_exe = CString::new(executable.as_os_str().as_bytes())
        .unwrap_or_else(|_| unavailable("program path contains NUL byte"));
    let c_args: Vec<CString> = program
        .iter()
        .map(|arg| {
            CString::new(arg.as_bytes())
                .unwrap_or_else(|_| unavailable("program argument contains NUL byte"))
        })
        .collect();
    let mut argv_ptrs: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let envp_ptrs: [*const libc::c_char; 1] = [std::ptr::null()];

    // SAFETY: `c_exe`, `argv_ptrs`, and `envp_ptrs` are valid NUL-terminated arrays.
    unsafe {
        libc::execve(c_exe.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
    }
    let err = std::io::Error::last_os_error();
    eprintln!("execve {} failed ({err})", executable.display());
    std::process::exit(98);

    /// Read `PT_INTERP` from a 64-bit little-endian ELF using only header +
    /// program header reads (avoids reading the entire executable into memory).
    fn read_elf_interpreter(path: &Path) -> Option<String> {
        let mut file = std::fs::File::open(path).ok()?;
        let mut header = [0u8; 64];
        file.read_exact(&mut header).ok()?;
        if &header[0..4] != b"\x7fELF" || header[4] != 2 || header[5] != 1 {
            return None;
        }
        let phoff = u64::from_le_bytes(header[0x20..0x28].try_into().ok()?);
        let phentsize = u16::from_le_bytes(header[0x36..0x38].try_into().ok()?) as usize;
        let phnum = u16::from_le_bytes(header[0x38..0x3a].try_into().ok()?) as usize;
        if phentsize < 40 || phnum > 1024 {
            return None;
        }
        let mut phdrs = vec![0u8; phentsize * phnum];
        file.seek(SeekFrom::Start(phoff)).ok()?;
        file.read_exact(&mut phdrs).ok()?;
        for index in 0..phnum {
            let at = index * phentsize;
            let p_type = u32::from_le_bytes(phdrs[at..at + 4].try_into().ok()?);
            if p_type != 3 {
                continue;
            }
            let offset = u64::from_le_bytes(phdrs[at + 8..at + 16].try_into().ok()?);
            let filesz = u64::from_le_bytes(phdrs[at + 32..at + 40].try_into().ok()?) as usize;
            if filesz == 0 || filesz > 4096 {
                return None;
            }
            let mut buf = vec![0u8; filesz];
            file.seek(SeekFrom::Start(offset)).ok()?;
            file.read_exact(&mut buf).ok()?;
            let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
            return String::from_utf8(buf[..end].to_vec()).ok();
        }
        None
    }
}

#[cfg(not(target_os = "linux"))]
fn run_confine(_args: &[OsString]) -> ! {
    unavailable("native hya __confine is only supported on Linux")
}
