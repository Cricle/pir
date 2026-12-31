//! Process-tree containment for spawned children.
//!
//! Killing a direct child does not stop the processes it started: a
//! `shell: true` spawn (`cmd.exe /C …`) plus anything that wrapper launches
//! survives `/reload`, session quit and an `exec` abort as an orphan tree.
//!
//! Windows has one primitive for that: a **Job Object**. A job created with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` terminates every process still in it
//! when the last handle closes — on explicit teardown, and also when the host
//! process itself dies (the OS closes the handle). [`ChildJob::assign`] puts a
//! freshly spawned child into the job; descendants inherit the membership when
//! they are created.
//!
//! Other platforms have no equivalent container at this layer; they get a
//! no-op [`ChildJob`]. Their direct children die with the generation registry
//! (`child::release_generation`); a process-group fix (`setpgid` + `kill(-pgid)`)
//! would slot in here without changing the call sites.

#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::sync::Arc;

/// One job object (Windows) shared by the children of one runtime generation.
///
/// Creation and assignment fail gracefully on the caller side: without a job
/// the runtime still reaps its direct children, it just cannot vouch for their
/// descendants.
pub struct ChildJob {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

// The job handle is an owned kernel handle with no thread affinity: every
// Win32 call on it is safe from any thread, and closing it exactly once is the
// `Drop` contract below.
#[cfg(windows)]
#[expect(unsafe_code, reason = "a kernel handle is Send/Sync by Win32 contract")]
unsafe impl Send for ChildJob {}
#[cfg(windows)]
#[expect(unsafe_code, reason = "a kernel handle is Send/Sync by Win32 contract")]
unsafe impl Sync for ChildJob {}

impl ChildJob {
    /// Create a kill-on-close job, or report why the platform refused.
    #[cfg(windows)]
    #[expect(unsafe_code, reason = "CreateJobObjectW/SetInformationJobObject")]
    pub fn create() -> std::io::Result<Arc<Self>> {
        use windows_sys::Win32::System::JobObjects::{
            JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        // No name, no security attributes: an anonymous job private to this
        // process. A null return is the documented failure shape.
        let handle = unsafe {
            windows_sys::Win32::System::JobObjects::CreateJobObjectW(
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if handle == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let job = Self { handle };
        // SAFETY: the struct is plain win32 POD; a zeroed value means "no
        // limits except the one set below".
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let applied = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if applied == 0 {
            let error = std::io::Error::last_os_error();
            // `job` closes the handle on drop.
            return Err(error);
        }
        Ok(Arc::new(job))
    }

    /// Create a no-op job: no tree container exists on this platform yet.
    #[cfg(not(windows))]
    pub fn create() -> std::io::Result<Arc<Self>> {
        Ok(Arc::new(Self {}))
    }

    /// Put one freshly spawned child (and, by inheritance, everything it
    /// spawns later) into the job.
    ///
    /// Call this immediately after `Command::spawn`: a child that spawns its
    /// own descendants before the assignment would leave them outside the job.
    #[cfg(windows)]
    #[expect(
        unsafe_code,
        reason = "AssignProcessToJobObject on a live child handle"
    )]
    pub fn assign(&self, child: &std::process::Child) -> std::io::Result<()> {
        let assigned = unsafe {
            windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(
                self.handle,
                child.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE,
            )
        };
        if assigned == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// No-op: there is no tree container to join.
    #[cfg(not(windows))]
    pub fn assign(&self, _child: &std::process::Child) -> std::io::Result<()> {
        Ok(())
    }

    /// Terminate every process still in the job (the whole tree).
    #[cfg(windows)]
    #[expect(unsafe_code, reason = "TerminateJobObject on our own job")]
    pub fn terminate(&self) {
        // SAFETY: `self.handle` is our job object, still open until `Drop`.
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.handle, 1);
        }
    }

    /// No-op: the caller still kills its direct children.
    #[cfg(not(windows))]
    pub fn terminate(&self) {}
}

#[cfg(windows)]
impl Drop for ChildJob {
    #[expect(unsafe_code, reason = "CloseHandle on the job handle we own")]
    fn drop(&mut self) {
        // Closing the last handle also fires KILL_ON_JOB_CLOSE, which is the
        // last-resort path when the process exits without an explicit teardown.
        // SAFETY: the handle was created by `create` and is closed exactly once
        // here.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

/// Grace period after the graceful term signal before the forced kill
/// (upstream `exec.ts:56-61`, "Force kill after 5 seconds if SIGTERM doesn't
/// work"). One policy for every blocking supervisor in this crate: `pi.exec`
/// (`runtime::exec`) and `child_process`'s `spawnSync`.
pub(crate) const KILL_ESCALATION_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Send the graceful termination step (upstream `exec.ts:55`,
/// `proc.kill("SIGTERM")`): SIGTERM on Unix; Windows has no graceful signal,
/// so `Child::kill` (`TerminateProcess`) is the closest term step.
///
/// The caller escalates to `Child::kill` once [`KILL_ESCALATION_GRACE`]
/// elapses; both `pi.exec` and `child_process` use this one function instead of
/// hand-rolling the signal policy twice.
pub(crate) fn send_term(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // The pid came from `Child::id()` and the process is ours to signal;
        // SIGTERM is the graceful step upstream's killProcess relies on.
        // SAFETY: `kill` takes no pointers and only signals the pid of a child
        // this process spawned.
        #[expect(unsafe_code, reason = "libc::kill on a child we spawned")]
        let _ = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
}
