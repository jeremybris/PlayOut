use std::ffi::c_void;
use std::io::Write;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::win::{Job, PLAYOUTS_JOB};
use super::*;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION: i32 = 1;

/// `JOBOBJECT_BASIC_ACCOUNTING_INFORMATION`
#[repr(C)]
#[derive(Default)]
struct Accounting {
    times: [i64; 4],
    total_page_fault_count: u32,
    total_processes: u32,
    active_processes: u32,
    total_terminated_processes: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn IsProcessInJob(process: *mut c_void, job: *mut c_void, result: *mut i32) -> i32;
    fn QueryInformationJobObject(
        job: *mut c_void,
        class: i32,
        information: *mut c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}

/// A hidden program that runs for a minute, ended when the test is over.
struct Helper(Child);

impl Helper {
    fn start() -> Self {
        Self(
            Command::new("ping.exe")
                .args(["-n", "60", "127.0.0.1"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .unwrap(),
        )
    }

    fn ends_within(&mut self, time: Duration) -> bool {
        let start = Instant::now();
        while self.0.try_wait().unwrap().is_none() {
            if start.elapsed() > time {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn is_in(process: RawHandle, job: &Job) -> bool {
    let mut found = 0;
    // SAFETY: open handles and a local out parameter.
    assert_ne!(
        unsafe { IsProcessInJob(process, job.handle(), &mut found) },
        0
    );
    found != 0
}

fn playouts_job() -> &'static Job {
    PLAYOUTS_JOB.as_ref().expect("a job")
}

#[test]
fn a_helper_ends_when_the_job_closes_and_a_program_outside_it_does_not() {
    let job = Job::new().unwrap();
    let (mut helper, mut game) = (Helper::start(), Helper::start());
    // SAFETY: the child holds its handle open.
    unsafe { job.add(helper.0.as_raw_handle()) }.unwrap();
    assert!(is_in(helper.0.as_raw_handle(), &job));
    assert!(!is_in(game.0.as_raw_handle(), &job));
    assert!(helper.0.try_wait().unwrap().is_none());

    // What Windows does when PlayOut ends.
    drop(job);
    assert!(helper.ends_within(Duration::from_secs(20)));
    assert!(game.0.try_wait().unwrap().is_none());
}

#[test]
fn what_a_helper_starts_is_not_in_the_job() {
    let job = Job::new().unwrap();
    // It starts its own child only after it was put into the job.
    let mut helper = Command::new("cmd.exe")
        .args(["/c", "set /p go= & ping.exe -n 1 127.0.0.1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .unwrap();
    // SAFETY: the child holds its handle open.
    unsafe { job.add(helper.as_raw_handle()) }.unwrap();
    helper.stdin.take().unwrap().write_all(b"go\r\n").unwrap();
    helper.wait().unwrap();

    let mut accounting = Accounting::default();
    // SAFETY: the structure this class fills in, with its size.
    let asked = unsafe {
        QueryInformationJobObject(
            job.handle(),
            JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION,
            (&raw mut accounting).cast(),
            size_of::<Accounting>() as u32,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(asked, 0);
    assert_eq!(accounting.total_processes, 1);
}

#[test]
fn a_child_of_the_standard_library_is_put_into_playouts_job() {
    let (helper, other) = (Helper::start(), Helper::start());
    std_child_ends_with_playout(&helper.0);
    assert!(is_in(helper.0.as_raw_handle(), playouts_job()));
    assert!(!is_in(other.0.as_raw_handle(), playouts_job()));
}

#[test]
fn a_program_that_ended_already_is_refused_and_that_is_no_error() {
    let mut helper = Helper::start();
    helper.0.kill().unwrap();
    helper.0.wait().unwrap();
    let job = Job::new().unwrap();
    // SAFETY: the child holds its handle open, also after the program ended.
    let refused = unsafe { job.add(helper.0.as_raw_handle()) }.unwrap_err();
    // ERROR_ACCESS_DENIED: the error `add_to_playouts_job` lets pass.
    assert_eq!(refused.raw_os_error(), Some(5));
    std_child_ends_with_playout(&helper.0);
}

#[tokio::test]
async fn a_child_of_tokio_is_put_into_playouts_job_and_one_that_ended_is_no_error() {
    let mut helper = tokio::process::Command::new("ping.exe")
        .args(["-n", "60", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    end_with_playout(&helper);
    assert!(is_in(helper.raw_handle().unwrap(), playouts_job()));
    helper.kill().await.unwrap();
    end_with_playout(&helper);
}
