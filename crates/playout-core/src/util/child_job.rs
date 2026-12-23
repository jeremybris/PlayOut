//! Helpers that end with PlayOut, however it ends.
//!
//! No TypeScript file: Node did this by itself. On Windows, libuv puts every child process that was not started
//! `detached` into a job object that kills what is in it when its last handle closes, which Windows does when PlayOut
//! ends, crashes or is killed. A shader compiler, a converter, a PowerShell worker or Sunshine then never keeps
//! running on its own. The standard library and tokio have nothing of the kind, so each place that starts such a
//! helper hands it to [`end_with_playout`] right after it started.
//!
//! What must never come here is what the original started `detached`: games, emulators, store clients, setup
//! programs, Steam, the update installer, the sleep helper. They outlive PlayOut.
//!
//! As in libuv, the job holds only the processes put into it: what a helper starts is not in it
//! (`SILENT_BREAKAWAY_OK`), so a program a helper opens for the user stays open.
//!
//! PORT-NOTE: libuv started a child suspended and let it run once it was in the job. The standard library gives no
//! handle of the child's first thread, so here the child runs for the moment before it is put in. Nothing is lost by
//! that: only the child itself belongs in the job.
//!
//! PORT-NOTE: the `taskkill /T /F` that ends a process tree is left out (libuv had it in the job as well). It ends by
//! itself in a moment, and when PlayOut ends right after asking for it, it has to finish: nothing else would end the
//! rest of the tree. (Sunshine's and Moonlight's are started by the function that starts those two, so they are in the
//! job as before; PlayOut waits for what they do.)

/// Have a helper end when PlayOut does. Does nothing off Windows (as in Node).
pub fn end_with_playout(child: &tokio::process::Child) {
    #[cfg(windows)]
    if let Some(process) = child.raw_handle() {
        // SAFETY: the child holds the handle open for the length of the call.
        unsafe { win::add_to_playouts_job(process) };
    }
    #[cfg(not(windows))]
    let _ = child;
}

/// [`end_with_playout`] for a child of the standard library.
pub fn std_child_ends_with_playout(child: &std::process::Child) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: as above.
        unsafe { win::add_to_playouts_job(child.as_raw_handle()) };
    }
    #[cfg(not(windows))]
    let _ = child;
}

/// [`end_with_playout`] for a process PlayOut started with `CreateProcessW`.
#[cfg(windows)]
pub fn process_ends_with_playout(process: &std::os::windows::io::OwnedHandle) {
    use std::os::windows::io::AsRawHandle;
    // SAFETY: as above.
    unsafe { win::add_to_playouts_job(process.as_raw_handle()) };
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::io;
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::ptr::null_mut;
    use std::sync::LazyLock;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION: u32 = 0x0000_0400;
    const JOB_OBJECT_LIMIT_BREAKAWAY_OK: u32 = 0x0000_0800;
    const JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK: u32 = 0x0000_1000;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    /// A process that already ended cannot be put into a job.
    const ERROR_ACCESS_DENIED: i32 = 5;

    /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`, its `BasicLimitInformation` and `IoInfo` written out in place.
    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimits {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
        io_counters: [u64; 6],
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            class: i32,
            information: *const c_void,
            length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    }

    /// A job whose processes end when it is dropped (or when this process ends).
    pub(super) struct Job(OwnedHandle);

    impl Job {
        pub(super) fn new() -> io::Result<Self> {
            // SAFETY: no attributes (so no child inherits the handle, which would keep the job open) and no name.
            let handle = unsafe { CreateJobObjectW(null_mut(), null_mut()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a new handle that nobody else owns.
            let job = Self(unsafe { OwnedHandle::from_raw_handle(handle) });
            // libuv's limits.
            let limits = ExtendedLimits {
                limit_flags: JOB_OBJECT_LIMIT_BREAKAWAY_OK
                    | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK
                    | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
                    | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                ..Default::default()
            };
            // SAFETY: the structure this class takes, with its size.
            let set = unsafe {
                SetInformationJobObject(
                    job.handle(),
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    (&raw const limits).cast(),
                    size_of::<ExtendedLimits>() as u32,
                )
            };
            if set == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        pub(super) fn handle(&self) -> RawHandle {
            self.0.as_raw_handle()
        }

        /// # Safety
        /// `process` is an open process handle.
        pub(super) unsafe fn add(&self, process: RawHandle) -> io::Result<()> {
            // SAFETY: both handles are open.
            if unsafe { AssignProcessToJobObject(self.handle(), process) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    /// PlayOut's job. A static is never dropped: Windows closes it with the process.
    pub(super) static PLAYOUTS_JOB: LazyLock<Option<Job>> = LazyLock::new(|| match Job::new() {
        Ok(job) => Some(job),
        Err(err) => {
            tracing::warn!("helper programs will not end with PlayOut: {err}");
            None
        }
    });

    /// # Safety
    /// `process` is an open process handle.
    pub(super) unsafe fn add_to_playouts_job(process: RawHandle) {
        let Some(job) = &*PLAYOUTS_JOB else { return };
        // SAFETY: the caller's promise.
        match unsafe { job.add(process) } {
            Ok(()) => {}
            // It ended already (libuv let this error pass too).
            Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {}
            Err(err) => tracing::warn!("a helper program will not end with PlayOut: {err}"),
        }
    }
}

#[cfg(all(test, windows))]
#[path = "child_job_tests.rs"]
mod tests;
