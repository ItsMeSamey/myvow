//! Only GUI requests load Qt. Daemon, media helper and sandboxed artwork
//! decoder retain their native address space and never load the GUI library.
use std::{
    ffi::{c_char, c_int, CStr, CString, OsString},
    io,
    os::unix::ffi::OsStrExt,
    ptr,
};

// Package-owned absolute path. Never resolve a GUI module via cwd or user PATH.
const GUI_PATH: &CStr = c"/usr/lib/myvow/libmyvow-ui.so";

fn loader_error(operation: &str) -> io::Error {
    // dlerror returns a thread-local string valid until the next loader call.
    let error = unsafe { libc::dlerror() };
    let detail = if error.is_null() {
        "dynamic loader returned no detail".into()
    } else {
        unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned()
    };
    io::Error::other(format!(
        "{operation} {}: {detail}",
        GUI_PATH.to_string_lossy()
    ))
}

pub(crate) fn run(args: &[OsString]) -> io::Result<c_int> {
    let argc = c_int::try_from(args.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Too many GUI arguments"))?;
    let mut storage = args
        .iter()
        .map(|arg| CString::new(arg.as_os_str().as_bytes()).map(CString::into_bytes_with_nul))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in GUI argument"))?;
    // QApplication can rearrange argv and expects mutable, NUL-terminated storage
    // to remain alive until its destructor. Both allocations outlive the call.
    let mut argv = storage
        .iter_mut()
        .map(|arg| arg.as_mut_ptr().cast::<c_char>())
        .collect::<Vec<_>>();
    argv.push(ptr::null_mut());
    unsafe {
        let module = libc::dlopen(GUI_PATH.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if module.is_null() {
            return Err(loader_error("Load"));
        }
        libc::dlerror();
        let symbol = libc::dlsym(module, c"myvow_gui_main".as_ptr());
        if symbol.is_null() {
            return Err(loader_error("Resolve myvow_gui_main in"));
        }
        let run: unsafe extern "C" fn(c_int, *mut *mut c_char) -> c_int =
            std::mem::transmute(symbol);
        // Keep module loaded through process teardown: Qt and GUI static objects
        // may register exit callbacks. Neither daemon nor helper enters this path.
        Ok(run(argc, argv.as_mut_ptr()))
    }
}
