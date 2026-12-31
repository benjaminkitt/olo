//! The worker's main thread owns the engine's event loop. An adapter
//! crash leaves the Browser window and its restore data live.
use crate::{Backend, Launch, wire};
use libloading::Library;
use rustix::io::{FdFlags, fcntl_setfd};
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    io,
    mem::{ManuallyDrop, size_of},
    os::fd::{AsRawFd, BorrowedFd},
    panic::catch_unwind,
    slice,
};

type Callback = unsafe extern "C" fn(*mut c_void, *const u8, usize, *const c_int, usize) -> c_int;

// The same GPU-capable adapter serves the desktop and software screens.
// Bit 4 says that OloLaunch includes the desktop's GPU device number.
const REQUIRED_FEATURES: u64 = 1 | 4;
const DMA_BUF: u64 = 2;

#[repr(C)]
struct Options {
    size: u32,
    fd: c_int,
    bin: *const c_char,
    profile: *const c_char,
    language: *const c_char,
    dark: u8,
    private: u8,
    spelling: u8,
    modifiers: *const u64,
    modifier_count: usize,
    gpu_device: u64,
    memory_limit_mib: u32,
    event: Callback,
    context: *mut c_void,
}

#[repr(C)]
struct Api {
    size: u32,
    version: u32,
    revision: *const c_char,
    protocol: *const c_char,
    features: u64,
    open: Option<unsafe extern "C" fn(*const Options) -> *mut c_void>,
    run: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    close: Option<unsafe extern "C" fn(*mut c_void)>,
}

// Engine.h keeps the event bytes and each file descriptor alive for this call.
unsafe extern "C" fn forward(_: *mut c_void, data: *const u8, len: usize, files: *const c_int, count: usize) -> c_int {
    if data.is_null() || len > wire::EVENT_LIMIT || count > wire::PLANES || (count != 0 && files.is_null()) {
        return -1;
    }
    let result = catch_unwind(|| {
        // SAFETY: The callback borrows both arrays for the duration of sendmsg.
        let bytes = unsafe { slice::from_raw_parts(data, len) };
        let fds = if count == 0 { &[] } else { unsafe { slice::from_raw_parts(files, count) } };
        if fds.iter().any(|&fd| fd < 0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let fds: Vec<_> = fds.iter().map(|&fd| unsafe { BorrowedFd::borrow_raw(fd) }).collect();
        wire::send_event(io::stdin(), bytes, &fds)
    });
    if matches!(result, Ok(Ok(()))) { 0 } else { -1 }
}

/// Runs once in a freshly started worker, before any profile is open.
pub fn serve() -> Result<i32, Box<dyn std::error::Error>> {
    let socket = io::stdin();
    fcntl_setfd(&socket, FdFlags::CLOEXEC)?;
    let mut bytes = [0; wire::LIMIT];
    let (body, mut fds) = wire::receive(&socket, &mut bytes)?;
    let launch: Launch = serde_json::from_slice(body)?;
    if fds.len() != usize::from(launch.private)
        || !launch.root.is_absolute()
        || !launch.profile.is_absolute()
        || launch.modifiers.len() > crate::MAX_MODIFIERS
        || launch.memory_limit_mib == 0
        || launch.software.unwrap_or(false) != launch.modifiers.is_empty()
        || (launch.modifiers.is_empty() && launch.gpu.is_some())
        || (launch.backend == Backend::Chromium && !launch.modifiers.is_empty() && launch.gpu.unwrap_or(0) == 0)
    {
        return Err("Invalid Browser launch".into());
    }
    let backend = launch.backend;
    let root = launch.root.canonicalize()?;
    if std::env::current_exe()? != root.join(backend.worker()) {
        return Err("Browser worker and engine are in different packages".into());
    }
    let _private = fds.pop().map(|fd| crate::private::Private::receive(&launch.profile, fd)).transpose()?;
    let bin = CString::new(root.join("bin").as_os_str().as_encoded_bytes())?;
    let profile = CString::new(launch.profile.as_os_str().as_encoded_bytes())?;
    let language = CString::new(launch.language)?;
    let modifier_count = launch.modifiers.len();
    let options = Options {
        size: size_of::<Options>() as u32,
        fd: socket.as_raw_fd(),
        bin: bin.as_ptr(),
        profile: profile.as_ptr(),
        language: language.as_ptr(),
        dark: launch.dark.into(),
        private: launch.private.into(),
        spelling: launch.spelling.into(),
        modifiers: launch.modifiers.as_ptr(),
        modifier_count,
        gpu_device: launch.gpu.unwrap_or(0),
        memory_limit_mib: launch.memory_limit_mib,
        event: forward,
        context: std::ptr::null_mut(),
    };

    // SAFETY: The versioned symbol has the signature in Engine.h. Check the
    // fixed header before accessing a function pointer. All backing strings,
    // the socket and the library live through close on this thread.
    unsafe {
        // Thread-local destructors can still call the adapter as this
        // process exits, even after a failed launch.
        let library = ManuallyDrop::new(Library::new(root.join(backend.adapter()))?);
        let entry = library.get::<unsafe extern "C" fn() -> *const Api>(b"olo_browser_engine_v1\0")?;
        let ptr = entry();
        if ptr.is_null() || (*ptr).size as usize != size_of::<Api>() || (*ptr).version != 1 {
            return Err("Unsupported Browser adapter".into());
        }
        let api = &*ptr;
        let (Some(open), Some(run), Some(close)) = (api.open, api.run, api.close) else {
            return Err("Incomplete Browser adapter".into());
        };
        if api.revision.is_null()
            || api.protocol.is_null()
            || CStr::from_ptr(api.revision).to_bytes() != backend.revision().as_bytes()
            || CStr::from_ptr(api.protocol).to_bytes() != backend.protocol().as_bytes()
            || api.features & REQUIRED_FEATURES != REQUIRED_FEATURES
        {
            return Err(format!("Browser and {} have different versions or features", backend.name()).into());
        }
        if api.features & DMA_BUF == 0 {
            wire::send(&socket, br#"{"type":"gpu_unsupported"}"#, &[])?;
            return Err(format!("Browser needs a {} build with DMA-BUF support", backend.name()).into());
        }
        crate::package::check_profile(&launch.profile)?;
        let handle = open(&options);
        if handle.is_null() {
            return Err(format!("{} rejected the Browser launch", backend.name()).into());
        }
        let status = run(handle);
        close(handle);
        Ok(status)
    }
}
