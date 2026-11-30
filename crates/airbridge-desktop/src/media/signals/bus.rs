use std::{
    cell::Cell,
    ffi::{c_char, c_int, c_void, CStr},
    io,
    ptr::{self, NonNull},
    time::Duration,
};

// A dedicated ordinary session bus connection subscribes only to player broadcasts.
// Signal bodies belong to the player and are never read by these callbacks.
const MATCHES: [&CStr; 3] = [
    c"type='signal',path='/org/mpris/MediaPlayer2',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.mpris.MediaPlayer2.Player'",
    c"type='signal',path='/org/mpris/MediaPlayer2',interface='org.mpris.MediaPlayer2.Player',member='Seeked'",
    c"type='signal',sender='org.freedesktop.DBus',path='/org/freedesktop/DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0namespace='org.mpris.MediaPlayer2'",
];

type Handle = *mut c_void;
type Handler = unsafe extern "C" fn(Handle, Handle, Handle) -> c_int;
type IsError = unsafe extern "C" fn(Handle, *const c_char) -> c_int;

struct Library(NonNull<c_void>);

impl Drop for Library {
    fn drop(&mut self) {
        unsafe { libc::dlclose(self.0.as_ptr()) };
    }
}

// Use the runtime SONAME, so installations without sd-bus can still use the scanner.
struct Api {
    open: unsafe extern "C" fn(*mut Handle) -> c_int,
    close: unsafe extern "C" fn(Handle),
    unref: unsafe extern "C" fn(Handle) -> Handle,
    add:
        unsafe extern "C" fn(Handle, *mut Handle, *const c_char, Handler, Handler, Handle) -> c_int,
    process: unsafe extern "C" fn(Handle, *mut Handle) -> c_int,
    fd: unsafe extern "C" fn(Handle) -> c_int,
    events: unsafe extern "C" fn(Handle) -> c_int,
    timeout: unsafe extern "C" fn(Handle, *mut u64) -> c_int,
    is_error: IsError,
    _library: Library,
}

impl Api {
    fn load() -> io::Result<Self> {
        let handle = unsafe {
            libc::dlopen(
                c"libsystemd.so.0".as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            )
        };
        let library = Library(NonNull::new(handle).ok_or(io::ErrorKind::Unsupported)?);
        macro_rules! symbol {
            ($name:ident) => {{
                let name = concat!(stringify!($name), "\0");
                let raw = unsafe { libc::dlsym(library.0.as_ptr(), name.as_ptr().cast()) };
                if raw.is_null() {
                    return Err(io::ErrorKind::Unsupported.into());
                }
                // Every destination field has the corresponding sd-bus C signature.
                unsafe { std::mem::transmute::<*mut c_void, _>(raw) }
            }};
        }
        Ok(Self {
            open: symbol!(sd_bus_open_user),
            close: symbol!(sd_bus_close),
            unref: symbol!(sd_bus_unref),
            add: symbol!(sd_bus_add_match_async),
            process: symbol!(sd_bus_process),
            fd: symbol!(sd_bus_get_fd),
            events: symbol!(sd_bus_get_events),
            timeout: symbol!(sd_bus_get_timeout),
            is_error: symbol!(sd_bus_message_is_method_error),
            _library: library,
        })
    }
}

struct Notifications {
    dirty: Cell<bool>,
    failed: Cell<bool>,
    installed: Cell<usize>,
    is_error: IsError,
}

unsafe extern "C" fn changed(_: Handle, userdata: Handle, _: Handle) -> c_int {
    let state = unsafe { &*userdata.cast::<Notifications>() };
    state.dirty.set(true);
    0
}

unsafe extern "C" fn installed(message: Handle, userdata: Handle, _: Handle) -> c_int {
    let state = unsafe { &*userdata.cast::<Notifications>() };
    if unsafe { (state.is_error)(message, ptr::null()) } != 0 {
        state.failed.set(true);
    } else {
        let count = state.installed.get() + 1;
        state.installed.set(count);
        if count == MATCHES.len() {
            // Reconcile any changes between the initial scan and match installation.
            state.dirty.set(true);
        }
    }
    0
}

fn checked(result: c_int) -> io::Result<c_int> {
    if result < 0 {
        Err(io::Error::from_raw_os_error(-result))
    } else {
        Ok(result)
    }
}

pub(super) struct Bus {
    api: Api,
    bus: NonNull<c_void>,
    notifications: Box<Notifications>,
    drain_again: bool,
}

impl Bus {
    pub(super) fn open() -> io::Result<Self> {
        let api = Api::load()?;
        let mut raw = ptr::null_mut();
        checked(unsafe { (api.open)(&mut raw) })?;
        let bus = NonNull::new(raw).ok_or(io::ErrorKind::NotConnected)?;
        let notifications = Box::new(Notifications {
            dirty: Cell::new(false),
            failed: Cell::new(false),
            installed: Cell::new(0),
            is_error: api.is_error,
        });
        let bus = Self {
            api,
            bus,
            notifications,
            drain_again: false,
        };
        // Floating match slots are destroyed with the bus, before their userdata.
        let userdata = ptr::from_ref(bus.notifications.as_ref()).cast_mut().cast();
        for rule in MATCHES {
            checked(unsafe {
                (bus.api.add)(
                    bus.bus.as_ptr(),
                    ptr::null_mut(),
                    rule.as_ptr(),
                    changed,
                    installed,
                    userdata,
                )
            })?;
        }
        Ok(bus)
    }

    pub(super) fn process(&mut self) -> io::Result<bool> {
        self.drain_again = true;
        // A busy player must not monopolize the scanner's shutdown or scan deadlines.
        for _ in 0..32 {
            let processed =
                checked(unsafe { (self.api.process)(self.bus.as_ptr(), ptr::null_mut()) })?;
            if self.notifications.failed.get() {
                return Err(io::ErrorKind::NotConnected.into());
            }
            if processed == 0 {
                self.drain_again = false;
                break;
            }
        }
        Ok(self.notifications.dirty.replace(false))
    }

    pub(super) fn poll_descriptor(&self) -> io::Result<(libc::pollfd, Option<Duration>)> {
        let bus = self.bus.as_ptr();
        let fd = checked(unsafe { (self.api.fd)(bus) })?;
        let events = checked(unsafe { (self.api.events)(bus) })? as libc::c_short;
        let mut deadline = u64::MAX;
        checked(unsafe { (self.api.timeout)(bus, &mut deadline) })?;
        let timeout = if self.drain_again || deadline == 0 {
            Some(Duration::ZERO)
        } else if deadline == u64::MAX {
            None
        } else {
            // sd-bus returns an absolute CLOCK_MONOTONIC deadline in microseconds.
            let mut now = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } < 0 {
                return Err(io::Error::last_os_error());
            }
            let micros = now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1_000;
            Some(Duration::from_micros(deadline.saturating_sub(micros)))
        };
        Ok((
            libc::pollfd {
                fd,
                events,
                revents: 0,
            },
            timeout,
        ))
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        unsafe {
            (self.api.close)(self.bus.as_ptr());
            (self.api.unref)(self.bus.as_ptr());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn is_error(message: Handle, _: *const c_char) -> c_int {
        c_int::from(!message.is_null())
    }

    #[test]
    fn subscription_completion_triggers_one_reconciliation_and_errors_report_failure() {
        let state = Notifications {
            dirty: Cell::new(false),
            failed: Cell::new(false),
            installed: Cell::new(0),
            is_error,
        };
        let user = ptr::from_ref(&state).cast_mut().cast();
        for _ in 1..MATCHES.len() {
            unsafe { installed(ptr::null_mut(), user, ptr::null_mut()) };
            assert!(!state.dirty.get());
        }
        unsafe { installed(ptr::null_mut(), user, ptr::null_mut()) };
        assert!(state.dirty.replace(false));
        // Repeated updates only mark the next authoritative scan dirty.
        for _ in 0..8 {
            unsafe { changed(ptr::null_mut(), user, ptr::null_mut()) };
        }
        assert!(state.dirty.replace(false));
        assert!(!state.dirty.get());
        assert!(!state.failed.get());
        unsafe { installed(user, user, ptr::null_mut()) };
        assert!(state.failed.get());
        assert!(!state.dirty.get());
    }
}
