use std::ffi::{CString, c_char, c_int};
use std::os::unix::io::FromRawFd;
use std::os::unix::net::UnixListener;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use objc2_foundation::{NSDefaultRunLoopMode, NSPort, NSRunLoop};

use crate::client;
use crate::daemon::{self, LogSink};
use crate::eventkit::{self, EventKitStore};
use crate::protocol::ErrorBody;

const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

unsafe extern "C" {
    fn launch_activate_socket(name: *const c_char, fds: *mut *mut c_int, cnt: *mut usize) -> c_int;
}

fn activate_socket(name: &str) -> Result<UnixListener, ErrorBody> {
    let cname = CString::new(name).map_err(|_| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("invalid launchd socket name: {name}"),
        )
    })?;

    let mut fds: *mut c_int = ptr::null_mut();
    let mut cnt: usize = 0;

    let rc = unsafe { launch_activate_socket(cname.as_ptr(), &mut fds, &mut cnt) };
    if rc != 0 {
        return Err(ErrorBody::new(
            "daemon_unavailable",
            format!("launch_activate_socket({name:?}) failed with code {rc}"),
        ));
    }

    if fds.is_null() || cnt == 0 {
        if !fds.is_null() {
            unsafe { libc::free(fds.cast()) };
        }
        return Err(ErrorBody::new(
            "daemon_unavailable",
            format!("launch_activate_socket({name:?}) returned no file descriptors"),
        ));
    }

    let first_fd = unsafe { *fds };
    for i in 1..cnt {
        let extra_fd = unsafe { *fds.add(i) };
        unsafe { libc::close(extra_fd) };
    }
    unsafe { libc::free(fds.cast()) };

    let listener = unsafe { UnixListener::from_raw_fd(first_fd) };
    Ok(listener)
}

pub fn run_agent() -> Result<(), ErrorBody> {
    let read_listener = activate_socket("read")?;
    let write_listener = activate_socket("write")?;

    let log_path = client::default_app_dir()?.join("daemon.log");
    let logger = Arc::new(LogSink::open_file(&log_path)?);

    // Keep the EKEventStore alive on the main thread while the run loop pumps
    // so the TCC consent prompt and its completion callback stay valid.
    let _access_store = eventkit::request_access_if_not_determined();

    let store = Arc::new(EventKitStore::new());
    let _handles = daemon::spawn_listeners(
        read_listener,
        write_listener,
        store,
        Some(IDLE_TIMEOUT),
        logger,
    )?;

    // Attach a dummy Mach port so NSRunLoop::run() blocks cleanly without
    // spinning while still pumping EventKit/TCC callbacks until idle exit.
    let port = NSPort::port();
    let run_loop = NSRunLoop::mainRunLoop();
    unsafe {
        run_loop.addPort_forMode(&port, NSDefaultRunLoopMode);
    }
    run_loop.run();

    Ok(())
}
