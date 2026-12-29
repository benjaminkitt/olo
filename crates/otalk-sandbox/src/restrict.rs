//! The worker starts with one socket and no environment. Before it reads the
//! program it closes other descriptors, limits its address space and permits
//! only the system calls it needs to interpret and exchange messages.

use anyhow::{Result, ensure};
use std::{io, mem::size_of};

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xc000003e;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc00000b7;

fn checked(rc: libc::c_int) -> io::Result<()> {
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

// The worker re-execs the desktop host. Linux charges even its untouched
// code and bundled assets against RLIMIT_AS. In an unoptimized build those
// segments alone can exceed 512 MiB, so even the first stack growth fails.
fn address_limit() -> libc::rlim_t {
    const LIMIT: u64 = 512 << 20;
    if !cfg!(debug_assertions) {
        return LIMIT;
    }
    // SAFETY: the Linux loader supplies the executable's program headers
    // and their count before main. The table stays mapped for its lifetime.
    let headers = unsafe {
        let base = libc::getauxval(libc::AT_PHDR) as *const libc::Elf64_Phdr;
        let count = libc::getauxval(libc::AT_PHNUM) as usize;
        if base.is_null() || libc::getauxval(libc::AT_PHENT) as usize != size_of::<libc::Elf64_Phdr>() {
            return LIMIT;
        }
        std::slice::from_raw_parts(base, count)
    };
    let image: u64 = headers.iter().filter(|p| p.p_type == libc::PT_LOAD && p.p_flags & libc::PF_W == 0).map(|p| p.p_filesz).sum();
    LIMIT.max(image + (128 << 20))
}

pub fn restrict() -> Result<()> {
    let address_space = address_limit();
    // SAFETY: sandbox-init is single threaded. It owns its descriptor table.
    // No other code has opened files or started a looper.
    unsafe {
        checked(libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) as i32)?;
        for (resource, n) in [(libc::RLIMIT_CORE, 0), (libc::RLIMIT_AS, address_space), (libc::RLIMIT_NOFILE, 3)] {
            let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            checked(libc::getrlimit(resource, &mut limit))?;
            // A tighter inherited ceiling wins, including a soft limit.
            limit.rlim_cur = limit.rlim_cur.min(n);
            limit.rlim_max = limit.rlim_max.min(n);
            checked(libc::setrlimit(resource, &limit))?;
        }
        checked(libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0))?;
        checked(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))?;
    }
    let load = |offset| libc::sock_filter { code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16, jt: 0, jf: 0, k: offset };
    let eq = |n, yes, no| libc::sock_filter { code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16, jt: yes, jf: no, k: n };
    let ret = |result| libc::sock_filter { code: (libc::BPF_RET | libc::BPF_K) as u16, jt: 0, jf: 0, k: result };
    // seccomp_data starts with the syscall number followed by the audit architecture.
    let mut filter = vec![load(size_of::<u32>() as u32), eq(AUDIT_ARCH, 1, 0), ret(libc::SECCOMP_RET_KILL_PROCESS), load(0)];
    for nr in [
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_readv,
        libc::SYS_writev,
        libc::SYS_close,
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_getrandom,
        libc::SYS_mmap,
        libc::SYS_mprotect,
        libc::SYS_madvise,
        libc::SYS_mremap,
        libc::SYS_munmap,
        libc::SYS_brk,
        libc::SYS_clock_gettime,
        libc::SYS_futex,
        libc::SYS_rt_sigreturn,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_sigaltstack,
        libc::SYS_sched_yield,
        libc::SYS_gettid,
        libc::SYS_getpid,
    ] {
        filter.push(eq(nr as u32, 0, 1));
        filter.push(ret(libc::SECCOMP_RET_ALLOW));
    }
    filter.push(ret(libc::SECCOMP_RET_ERRNO | libc::EPERM as u32));
    let policy = libc::sock_fprog { len: filter.len().try_into()?, filter: filter.as_mut_ptr() };
    // SAFETY: the kernel copies the complete filter before prctl returns.
    unsafe {
        checked(libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &policy))?;
    }
    ensure!(std::fs::File::open("/").is_err(), "The worker can still open files.");
    Ok(())
}
