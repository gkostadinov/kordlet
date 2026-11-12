//! Windows: hidden children inside a Job Object, native executables for npm-installed CLIs, verbatim paths,
//! removal that waits out a file held open, protected DACLs, and the Win32 calls the other modules need.
//!
//! The pure helpers at the top (shim detection, resolution of npm shims, verbatim paths, the retry loop) compile and
//! are tested on every OS. The Win32 section compiles on Windows only. Every `unsafe` block there calls one Win32
//! function with pointers to live locals or handles this module owns.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

// ------------------------------------------------------------------------------------------------------ pure helpers

/// Whether a program is a `.cmd` or `.bat` script, which Windows would run through `cmd.exe`.
pub fn is_shell_shim(program: &Path) -> bool {
    let name = program.to_string_lossy();
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".cmd") || lower.ends_with(".bat")
}

/// What a CLI name resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// A native executable.
    Native(PathBuf),
    /// A JavaScript entry point to run as `node <script>`.
    Node { node: PathBuf, script: PathBuf },
}

impl Resolved {
    /// The argv prefix that starts it.
    pub fn argv(&self) -> Vec<std::ffi::OsString> {
        match self {
            Resolved::Native(exe) => vec![exe.clone().into_os_string()],
            Resolved::Node { node, script } => vec![node.clone().into_os_string(), script.clone().into_os_string()],
        }
    }
}

/// Why a CLI name could not be resolved to something that runs without a shell.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolveError {
    #[error("{0} is not on the search path")]
    NotFound(String),
    #[error("only a shell shim was found and its target could not be read: {0}")]
    ShimOnly(PathBuf),
    #[error("refusing a .cmd or .bat name; give the CLI's name without an extension")]
    ShimName,
}

/// Resolves a CLI name on `PATH` to its native `.exe` or to `node <cli.js>`, never to a `.cmd` or `.bat` shim.
pub fn resolve_native(name: &str) -> Result<Resolved, ResolveError> {
    let dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    resolve_in(name, &dirs)
}

/// `resolve_native` over an explicit list of directories.
pub fn resolve_in(name: &str, dirs: &[PathBuf]) -> Result<Resolved, ResolveError> {
    if is_shell_shim(Path::new(name)) {
        return Err(ResolveError::ShimName);
    }
    let stem = name.strip_suffix(".exe").unwrap_or(name);
    let mut shim_seen: Option<PathBuf> = None;
    for dir in dirs {
        let exe = dir.join(format!("{stem}.exe"));
        if exe.is_file() {
            return Ok(Resolved::Native(exe));
        }
        for ext in ["cmd", "bat"] {
            let shim = dir.join(format!("{stem}.{ext}"));
            if !shim.is_file() {
                continue;
            }
            if let Some(found) = read_shim(&shim, dir, dirs) {
                return Ok(found);
            }
            shim_seen.get_or_insert(shim);
        }
    }
    match shim_seen {
        Some(shim) => Err(ResolveError::ShimOnly(shim)),
        None => Err(ResolveError::NotFound(stem.to_string())),
    }
}

/// Reads an npm `cmd-shim` and finds the file it would run: a native executable or a script for node.
fn read_shim(shim: &Path, dir: &Path, dirs: &[PathBuf]) -> Option<Resolved> {
    let text = std::fs::read_to_string(shim).ok()?;
    for quoted in text.split('"').skip(1).step_by(2) {
        let rel = quoted
            .strip_prefix("%dp0%\\")
            .or_else(|| quoted.strip_prefix("%~dp0\\"))
            .or_else(|| quoted.strip_prefix("%dp0%/"))
            .or_else(|| quoted.strip_prefix("%~dp0/"));
        let Some(rel) = rel else { continue };
        let target = rel
            .split(['\\', '/'])
            .filter(|c| !c.is_empty())
            .fold(dir.to_path_buf(), |p, c| p.join(c));
        if rel.contains("..") || !target.is_file() {
            continue;
        }
        let lower = rel.to_ascii_lowercase();
        if lower.ends_with(".exe") {
            if lower.ends_with("node.exe") {
                continue;
            }
            return Some(Resolved::Native(target));
        }
        if lower.ends_with(".js") || lower.ends_with(".mjs") || lower.ends_with(".cjs") {
            let node = std::iter::once(dir)
                .chain(dirs.iter().map(PathBuf::as_path))
                .map(|d| d.join("node.exe"))
                .find(|p| p.is_file())?;
            return Some(Resolved::Node { node, script: target });
        }
    }
    None
}

/// A path in verbatim form (`\\?\C:\...`, `\\?\UNC\server\share\...`), which lifts the 260-character limit and
/// turns off name normalisation. Relative paths are returned unchanged.
pub fn to_verbatim(path: &str) -> String {
    if path.starts_with(r"\\?\") || path.starts_with(r"\\.\") {
        return path.to_string();
    }
    let backslashed = path.replace('/', "\\");
    if let Some(rest) = backslashed.strip_prefix(r"\\") {
        return format!(r"\\?\UNC\{rest}");
    }
    let bytes = backslashed.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        return format!(r"\\?\{backslashed}");
    }
    path.to_string()
}

/// The ordinary form of a verbatim path, for display and for programs that do not accept verbatim paths.
pub fn strip_verbatim(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return rest.to_string();
        }
    }
    path.to_string()
}

/// Why a directory could not be removed.
#[derive(Debug, thiserror::Error)]
pub enum RemoveError {
    /// A process kept a file open through every attempt. `holder` names it when the OS can tell.
    #[error("a file is held open{}", holder.as_deref().map(|h| format!(" by {h}")).unwrap_or_default())]
    Locked { holder: Option<String> },
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Whether an error means "something holds this file open, try again".
pub fn is_lock_error(error: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33), ERROR_DIR_NOT_EMPTY (145)
    // while a handle closes; EBUSY on POSIX.
    matches!(error.raw_os_error(), Some(5 | 32 | 33 | 145)) && cfg!(windows)
        || matches!(
            error.kind(),
            io::ErrorKind::ResourceBusy | io::ErrorKind::DirectoryNotEmpty
        )
}

/// Removes a directory tree, retrying while a process holds a file open, then reports `Locked`.
pub fn remove_dir_all_retry(path: &Path, attempts: u32, delay: Duration) -> Result<(), RemoveError> {
    remove_with_retry(path, attempts, delay, |p| match std::fs::remove_dir_all(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    })
}

/// The retry loop of `remove_dir_all_retry` with an injectable remover.
pub fn remove_with_retry(
    path: &Path,
    attempts: u32,
    delay: Duration,
    mut remove: impl FnMut(&Path) -> io::Result<()>,
) -> Result<(), RemoveError> {
    let attempts = attempts.max(1);
    for attempt in 1..=attempts {
        match remove(path) {
            Ok(()) => return Ok(()),
            Err(e) if is_lock_error(&e) => {
                if attempt == attempts {
                    return Err(RemoveError::Locked { holder: None });
                }
                std::thread::sleep(delay);
            }
            Err(e) => return Err(RemoveError::Io(e)),
        }
    }
    Err(RemoveError::Locked { holder: None })
}

// ------------------------------------------------------------------------------------------------------ Win32

#[cfg(windows)]
pub use win32::*;

#[cfg(windows)]
mod win32 {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::path::Path;

    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation, QueryInformationJobObject,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED, DETACHED_PROCESS,
        GetProcessTimes, OpenProcess, OpenThread, PROCESS_QUERY_LIMITED_INFORMATION, ResumeThread,
        THREAD_SUSPEND_RESUME,
    };

    use crate::run::WindowMode;
    use crate::tree::ProcRow;

    fn last() -> io::Error {
        io::Error::last_os_error()
    }

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    /// A handle closed on drop.
    struct Owned(HANDLE);
    impl Drop for Owned {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: the handle came from a successful Win32 call and is closed once.
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// The creation flags of a child: no window, its own process group, created suspended so it can be put in its
    /// job before it runs. A detached child instead leaves the caller's console and job.
    pub fn creation_flags(window: WindowMode, detached: bool) -> u32 {
        if detached {
            return DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB;
        }
        let hidden = if window == WindowMode::Hidden {
            CREATE_NO_WINDOW
        } else {
            0
        };
        CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | hidden
    }

    /// A Job Object with kill-on-close: closing the last handle kills every process in it.
    pub struct Job(HANDLE);

    // SAFETY: a job handle may be used from any thread.
    unsafe impl Send for Job {}
    // SAFETY: the job's methods take &self and the Win32 calls are thread-safe.
    unsafe impl Sync for Job {}

    impl Job {
        pub fn new() -> io::Result<Self> {
            // SAFETY: null attributes and name create an anonymous job.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(last());
            }
            let job = Job(handle);
            // SAFETY: plain data; zeroed is a valid value.
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: a pointer to a live structure of the size passed.
            let ok = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(last());
            }
            Ok(job)
        }

        /// Puts a (suspended) process in the job.
        pub fn assign(&self, process: RawHandle) -> io::Result<()> {
            // SAFETY: both handles are live.
            if unsafe { AssignProcessToJobObject(self.0, process as HANDLE) } == 0 {
                return Err(last());
            }
            Ok(())
        }

        /// Kills every process in the job.
        pub fn terminate(&self, code: u32) -> io::Result<()> {
            // SAFETY: the job handle is live.
            if unsafe { TerminateJobObject(self.0, code) } == 0 {
                return Err(last());
            }
            Ok(())
        }

        /// The number of processes still in the job.
        pub fn active_processes(&self) -> io::Result<u32> {
            // SAFETY: plain data.
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: a pointer to a live structure of the size passed.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(last());
            }
            Ok(info.ActiveProcesses)
        }

        /// Whether a process is in this job.
        pub fn contains(&self, pid: u32) -> io::Result<bool> {
            use windows_sys::Win32::System::JobObjects::IsProcessInJob;
            // SAFETY: opening a process for a query only.
            let process = Owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) });
            if process.0.is_null() {
                return Err(last());
            }
            let mut inside = 0;
            // SAFETY: live handles and a pointer to a local.
            if unsafe { IsProcessInJob(process.0, self.0, &mut inside) } == 0 {
                return Err(last());
            }
            Ok(inside != 0)
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is live and closed once; kill-on-close ends whatever is still in the job.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Resumes the only thread of a process that was created suspended.
    pub fn resume_main_thread(pid: u32) -> io::Result<()> {
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        };
        // SAFETY: a snapshot of every thread; the handle is closed by Owned.
        let snapshot = Owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) });
        if snapshot.0 == INVALID_HANDLE_VALUE {
            return Err(last());
        }
        // SAFETY: plain data; dwSize is set as the API requires.
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut resumed = 0;
        // SAFETY: a live snapshot and a pointer to a local.
        let mut more = unsafe { Thread32First(snapshot.0, &mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: opens the thread for resuming only.
                let thread = Owned(unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) });
                if thread.0.is_null() {
                    return Err(last());
                }
                // SAFETY: a live thread handle.
                if unsafe { ResumeThread(thread.0) } == u32::MAX {
                    return Err(last());
                }
                resumed += 1;
            }
            // SAFETY: as above.
            more = unsafe { Thread32Next(snapshot.0, &mut entry) } != 0;
        }
        if resumed == 0 {
            return Err(io::Error::other("the suspended child has no thread to resume"));
        }
        Ok(())
    }

    fn filetime_us(ft: &FILETIME) -> u64 {
        ((u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)) / 10
    }

    /// The creation time of a process (microseconds since 1601), or 0 when it cannot be opened.
    fn creation_time(pid: u32) -> u64 {
        // SAFETY: opening a process for a query only.
        let process = Owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) });
        if process.0.is_null() {
            return 0;
        }
        // SAFETY: plain data.
        let mut times: [FILETIME; 4] = unsafe { std::mem::zeroed() };
        let [created, exited, kernel, user] = &mut times;
        // SAFETY: a live handle and four live locals.
        if unsafe { GetProcessTimes(process.0, created, exited, kernel, user) } == 0 {
            return 0;
        }
        filetime_us(created)
    }

    /// The process table (Toolhelp), with creation times. Windows does not reparent, so `ppid` may name a process
    /// that has since exited; `tree::in_tree` and `tree::descendants` check birth order for that reason.
    pub fn processes() -> Option<Vec<ProcRow>> {
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
        };
        // SAFETY: a snapshot of every process; closed by Owned.
        let snapshot = Owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) });
        if snapshot.0 == INVALID_HANDLE_VALUE {
            return None;
        }
        // SAFETY: plain data; dwSize is set as the API requires.
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut rows = Vec::new();
        // SAFETY: a live snapshot and a pointer to a local.
        let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
        while more {
            let pid = entry.th32ProcessID;
            rows.push(ProcRow {
                pid,
                ppid: entry.th32ParentProcessID,
                pgid: pid,
                start: creation_time(pid),
                zombie: false,
            });
            // SAFETY: as above.
            more = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
        }
        Some(rows)
    }

    /// One process by pid.
    pub fn process(pid: u32) -> Option<ProcRow> {
        processes()?.into_iter().find(|r| r.pid == pid)
    }

    /// The process id of the client of a named-pipe instance.
    pub fn pipe_client_pid(pipe: RawHandle) -> io::Result<u32> {
        use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
        let mut pid = 0u32;
        // SAFETY: a live pipe handle and a pointer to a local.
        if unsafe { GetNamedPipeClientProcessId(pipe as HANDLE, &mut pid) } == 0 {
            return Err(last());
        }
        Ok(pid)
    }

    /// The interrupt-time clocks in microseconds: (counts sleep, awake only).
    pub fn interrupt_times_us() -> (u64, u64) {
        use windows_sys::Win32::System::WindowsProgramming::{QueryInterruptTime, QueryUnbiasedInterruptTime};
        let (mut continuous, mut awake) = (0u64, 0u64);
        // SAFETY: both write into locals (100 ns units).
        unsafe {
            QueryInterruptTime(&mut continuous);
            QueryUnbiasedInterruptTime(&mut awake);
        }
        (continuous / 10, awake / 10)
    }

    /// Takes an exclusive lock on the first byte of an open file without waiting. `Ok(false)` when held elsewhere.
    pub fn try_lock_file(file: &std::fs::File) -> io::Result<bool> {
        use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
        use windows_sys::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx};
        use windows_sys::Win32::System::IO::OVERLAPPED;
        // SAFETY: plain data.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        // SAFETY: a live file handle and a live OVERLAPPED; the lock is released when the handle closes.
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as HANDLE,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(true);
        }
        let err = last();
        if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
            Ok(false)
        } else {
            Err(err)
        }
    }

    /// Keeps the system awake while the calling thread holds it (`SetThreadExecutionState`).
    pub fn keep_awake(on: bool) -> io::Result<()> {
        use windows_sys::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
        let flags = if on {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        // SAFETY: plain call on the current thread.
        if unsafe { SetThreadExecutionState(flags) } == 0 {
            return Err(last());
        }
        Ok(())
    }

    /// The SDDL of a protected DACL that grants full access to the owner and to SYSTEM only.
    pub const PRIVATE_SDDL: &str = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)";

    /// A security descriptor parsed from SDDL, freed on drop.
    pub struct SecurityDescriptor(*mut core::ffi::c_void);

    impl SecurityDescriptor {
        pub fn from_sddl(sddl: &str) -> io::Result<Self> {
            use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
            let text = wide(std::ffi::OsStr::new(sddl));
            let mut sd: *mut core::ffi::c_void = std::ptr::null_mut();
            // SAFETY: a NUL-terminated string and a pointer to a local; revision 1 is SDDL_REVISION_1.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(text.as_ptr(), 1, &mut sd, std::ptr::null_mut())
            };
            if ok == 0 {
                return Err(last());
            }
            Ok(SecurityDescriptor(sd))
        }

        /// The raw descriptor, valid while self lives.
        pub fn as_ptr(&self) -> *mut core::ffi::c_void {
            self.0
        }
    }

    impl Drop for SecurityDescriptor {
        fn drop(&mut self) {
            // SAFETY: the descriptor was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe { LocalFree(self.0) };
        }
    }

    /// Replaces a file's or directory's DACL with a protected one that only the owner and SYSTEM can use.
    pub fn protect(path: &Path) -> io::Result<()> {
        use windows_sys::Win32::Security::{
            DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SetFileSecurityW,
        };
        let sd = SecurityDescriptor::from_sddl(PRIVATE_SDDL)?;
        let name = wide(path.as_os_str());
        // SAFETY: a NUL-terminated path and a live descriptor.
        let ok = unsafe {
            SetFileSecurityW(
                name.as_ptr(),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                sd.as_ptr(),
            )
        };
        if ok == 0 {
            return Err(last());
        }
        Ok(())
    }

    /// Free bytes available to this user on the volume of a path.
    pub fn free_bytes(path: &Path) -> io::Result<u64> {
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let name = wide(path.as_os_str());
        let mut free = 0u64;
        // SAFETY: a NUL-terminated path and a pointer to a local; the other outputs are optional.
        let ok = unsafe { GetDiskFreeSpaceExW(name.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
        if ok == 0 {
            return Err(last());
        }
        Ok(free)
    }

    /// Whether the volume of a path is a network drive (`GetDriveTypeW`).
    pub fn is_remote(path: &Path) -> io::Result<bool> {
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        let text = crate::windows::strip_verbatim(&path.to_string_lossy());
        if text.starts_with(r"\\") {
            return Ok(true); // a UNC path
        }
        let root: String = text.chars().take(2).chain("\\".chars()).collect();
        let name = wide(std::ffi::OsStr::new(&root));
        // SAFETY: a NUL-terminated root path.
        let kind = unsafe { GetDriveTypeW(name.as_ptr()) };
        // DRIVE_REMOTE = 4
        Ok(kind == 4)
    }

    /// Commit charge as a fraction of the commit limit.
    pub fn commit_ratio() -> Option<f64> {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: plain data; dwLength is set as the API requires.
        let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: a pointer to a live structure.
        if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 || status.ullTotalPageFile == 0 {
            return None;
        }
        let used = status.ullTotalPageFile.saturating_sub(status.ullAvailPageFile);
        Some(used as f64 / status.ullTotalPageFile as f64)
    }

    /// Creates one instance of a named pipe (`\\.\pipe\<name>`), byte mode, local clients only, with the given
    /// SDDL as its security. `first` refuses to create it if another process already owns the name.
    pub fn pipe_create(name: &str, sddl: &str, first: bool) -> io::Result<OwnedHandle> {
        use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
        use windows_sys::Win32::System::Pipes::{
            CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
            PIPE_WAIT,
        };
        let sd = SecurityDescriptor::from_sddl(sddl)?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.as_ptr(),
            bInheritHandle: 0,
        };
        let full = wide(std::ffi::OsStr::new(&format!(r"\\.\pipe\{name}")));
        let open_mode = PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
        // SAFETY: a NUL-terminated name and live security attributes.
        let handle = unsafe {
            CreateNamedPipeW(
                full.as_ptr(),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                &attrs,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(last());
        }
        // SAFETY: a fresh handle owned by nobody else.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) })
    }

    /// Waits for a client to connect to a pipe instance.
    pub fn pipe_accept(pipe: &OwnedHandle) -> io::Result<()> {
        use windows_sys::Win32::Foundation::ERROR_PIPE_CONNECTED;
        use windows_sys::Win32::System::Pipes::ConnectNamedPipe;
        // SAFETY: a live pipe handle; synchronous mode, so no OVERLAPPED.
        if unsafe { ConnectNamedPipe(pipe.as_raw_handle() as HANDLE, std::ptr::null_mut()) } != 0 {
            return Ok(());
        }
        let err = last();
        if err.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) {
            Ok(())
        } else {
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmd_and_bat_programs_are_shell_shims() {
        assert!(is_shell_shim(Path::new("claude.cmd")));
        assert!(is_shell_shim(Path::new(r"C:\tools\npm\codex.BAT")));
        assert!(!is_shell_shim(Path::new("git.exe")));
        assert!(!is_shell_shim(Path::new("git")));
    }

    #[test]
    fn a_cmd_shim_name_is_refused_and_a_shim_resolves_to_node_and_its_script() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().to_path_buf();
        assert_eq!(
            resolve_in("tool.cmd", std::slice::from_ref(&bin)),
            Err(ResolveError::ShimName)
        );
        assert_eq!(
            resolve_in("tool", std::slice::from_ref(&bin)),
            Err(ResolveError::NotFound("tool".into()))
        );

        std::fs::write(
            bin.join("tool.cmd"),
            "@ECHO off\r\n\"%dp0%\\node.exe\" \"%dp0%\\node_modules\\@acme\\tool\\cli.js\" %*\r\n",
        )
        .unwrap();
        // The script does not exist yet: only the shim is there.
        assert_eq!(
            resolve_in("tool", std::slice::from_ref(&bin)),
            Err(ResolveError::ShimOnly(bin.join("tool.cmd")))
        );
        let script = bin.join("node_modules").join("@acme").join("tool").join("cli.js");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, "// cli").unwrap();
        std::fs::write(bin.join("node.exe"), "").unwrap();
        assert_eq!(
            resolve_in("tool", std::slice::from_ref(&bin)),
            Ok(Resolved::Node {
                node: bin.join("node.exe"),
                script: script.clone()
            })
        );
        // A native executable wins over the shim.
        std::fs::write(bin.join("tool.exe"), "").unwrap();
        assert_eq!(
            resolve_in("tool", std::slice::from_ref(&bin)),
            Ok(Resolved::Native(bin.join("tool.exe")))
        );
    }

    #[test]
    fn verbatim_paths_round_trip() {
        assert_eq!(to_verbatim(r"C:\work\demo"), r"\\?\C:\work\demo");
        assert_eq!(to_verbatim("C:/work/demo"), r"\\?\C:\work\demo");
        assert_eq!(to_verbatim(r"\\server\share\demo"), r"\\?\UNC\server\share\demo");
        assert_eq!(to_verbatim(r"relative\demo"), r"relative\demo");
        assert_eq!(to_verbatim(r"\\?\C:\x"), r"\\?\C:\x");
        assert_eq!(strip_verbatim(r"\\?\C:\work\demo"), r"C:\work\demo");
        assert_eq!(strip_verbatim(r"\\?\UNC\server\share"), r"\\server\share");
        assert_eq!(strip_verbatim(r"\\?\Volume{x}\a"), r"\\?\Volume{x}\a");
    }

    #[test]
    fn removal_retries_while_a_file_is_held_and_then_reports_locked() {
        let busy = || io::Error::from(io::ErrorKind::ResourceBusy);
        let mut calls = 0;
        let result = remove_with_retry(Path::new("x"), 3, Duration::ZERO, |_| {
            calls += 1;
            if calls < 3 { Err(busy()) } else { Ok(()) }
        });
        assert!(result.is_ok());
        assert_eq!(calls, 3);
        let result = remove_with_retry(Path::new("x"), 2, Duration::ZERO, |_| Err(busy()));
        assert!(matches!(result, Err(RemoveError::Locked { holder: None })));
        let result = remove_with_retry(Path::new("x"), 5, Duration::ZERO, |_| {
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert!(matches!(result, Err(RemoveError::Io(_))));
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("t");
        std::fs::create_dir_all(tree.join("a/b")).unwrap();
        std::fs::write(tree.join("a/b/f"), "x").unwrap();
        remove_dir_all_retry(&tree, 3, Duration::ZERO).unwrap();
        assert!(!tree.exists());
        remove_dir_all_retry(&tree, 3, Duration::ZERO).unwrap();
    }
}
