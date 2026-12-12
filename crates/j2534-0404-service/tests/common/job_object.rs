//! A Win32 job object that holds a test's agent with every process it starts, so the agent and
//! its worker end together in one call. Shared by the restart scenarios of this crate and the
//! server's end-to-end tests, which include it with `#[path]`.
//!
//! The agent is created suspended (`CREATE_SUSPENDED`) and resumed only once it is in the job, so
//! a worker it starts at once, for a job it goes on with from its ledger, is created in the job
//! too, however late the assignment runs on a loaded runner.

use std::os::windows::io::AsRawHandle;
use std::process::Child;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HANDLE;

/// A job object holding a test's agent and what it starts. Closing its handle, which only the
/// test holds, terminates whatever it still holds, so a test that fails on any path, a failed
/// kill included, leaves neither the agent nor its worker running.
pub(crate) struct Job(HANDLE);

#[expect(
    unsafe_code,
    reason = "a Win32 handle is a raw pointer, which is not `Send` by itself (ADR-502)"
)]
// SAFETY: the handle is a kernel object handle, usable from any thread.
unsafe impl Send for Job {}

#[expect(
    unsafe_code,
    reason = "holds the agent and its worker in a Win32 job object, so that the pair can be ended together (ADR-502)"
)]
impl Job {
    /// A new kill-on-close job object holding `child`.
    fn holding(child: &Child) -> std::io::Result<Self> {
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        // SAFETY: no security attributes and no name; the call touches no memory of ours.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = Job(handle);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the handle is open, and `limits` is the structure the class names, of the size
        // passed.
        let limited = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                u32::try_from(std::mem::size_of_val(&limits)).unwrap(),
            )
        };
        if limited == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: both handles are open: the job's above, the child's while `child` lives.
        if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }

    /// Terminates every process in the job with exit code 1, as `taskkill /F` would, and waits
    /// until none is left: a process whose termination waits on pending I/O can outlive the call,
    /// and the test's next step must not find the old worker still using the VCI.
    pub(crate) fn terminate(&self) -> std::io::Result<()> {
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            QueryInformationJobObject, TerminateJobObject,
        };
        // SAFETY: the job's handle is open until the drop.
        if unsafe { TerminateJobObject(self.0, 1) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            // SAFETY: the handle is open, and `info` is the structure the class names, of the
            // size passed.
            let queried = unsafe {
                QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    u32::try_from(std::mem::size_of_val(&info)).unwrap(),
                    std::ptr::null_mut(),
                )
            };
            if queried == 0 {
                return Err(std::io::Error::last_os_error());
            }
            if info.ActiveProcesses == 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(std::io::Error::other(format!(
                    "{} processes of the job still run 30 s after its termination",
                    info.ActiveProcesses
                )));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Job {
    #[expect(
        unsafe_code,
        reason = "closes the job object handle with `CloseHandle` (ADR-502)"
    )]
    fn drop(&mut self) {
        // SAFETY: the handle is open and not used after this.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

/// Puts `child`, created suspended, in a job object of its own and resumes it. On a failure the
/// child is killed before the panic, since dropping a [`Child`] leaves it running (here, suspended
/// for good).
pub(crate) fn start_in_job(mut child: Child) -> (Child, Job) {
    match Job::holding(&child).and_then(|job| resume(&child).map(|()| job)) {
        Ok(job) => (child, job),
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("starting the agent in its job object failed: {error}");
        }
    }
}

/// Resumes the only thread of `child`, which must have been created suspended: a thread that was
/// not suspended is an error, since the agent could then have started its worker outside the job.
#[expect(
    unsafe_code,
    reason = "resumes the suspended agent through the Win32 toolhelp and thread calls (ADR-502)"
)]
fn resume(child: &Child) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};
    // SAFETY: the call touches no memory of ours.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    let mut entry = THREADENTRY32 {
        dwSize: u32::try_from(std::mem::size_of::<THREADENTRY32>()).unwrap(),
        ..Default::default()
    };
    let mut thread_id = None;
    // SAFETY: the snapshot is open and `entry` is a THREADENTRY32 with its size set.
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == child.id() {
            thread_id = Some(entry.th32ThreadID);
            break;
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    // SAFETY: the snapshot is open and not used after this.
    unsafe { CloseHandle(snapshot) };
    let thread_id =
        thread_id.ok_or_else(|| std::io::Error::other("the suspended agent has no thread"))?;
    // SAFETY: the call touches no memory of ours.
    let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread_id) };
    if thread.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the thread's handle is open; it is closed right after.
    let resumed = unsafe { ResumeThread(thread) };
    let error = std::io::Error::last_os_error();
    // SAFETY: the handle is open and not used after this.
    unsafe { CloseHandle(thread) };
    match resumed {
        u32::MAX => Err(error),
        0 => Err(std::io::Error::other(
            "the agent was not created suspended (CREATE_SUSPENDED)",
        )),
        _ => Ok(()),
    }
}
