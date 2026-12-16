//! Host facts a scheduler and a disk guard read: free disk, load, memory pressure, and whether the owner is at the
//! screen.
//!
//! Memory pressure is the OS's own signal: on macOS the `kern.memorystatus_vm_pressure_level` sysctl (the level the
//! `memory_pressure` tool reports), on Linux the PSI line `some avg10` from `/proc/pressure/memory`, on Windows the
//! commit charge as a share of the commit limit.
//!
//! Owner presence ([`presence`]) is the console session's lock state and the time since the last hardware input. On
//! macOS the idle time is `CGEventSourceSecondsSinceLastEventType(kCGEventSourceStateHIDSystemState,
//! kCGAnyInputEventType)`: the HID system state's clock of the last keyboard, mouse, trackpad or tablet event that
//! reached the HID system. Events an agent posts at the session or annotated-session tap (`kCGSessionEventTap`,
//! `kCGAnnotatedSessionEventTap`) or to one process (`CGEventPostToPid`) enter the event stream after the HID system
//! and are not expected to reset it. Events posted at the HID tap (`kCGHIDEventTap`) enter the HID system as if from a
//! device and can reset it, so a driver that posts there reads as an owner at the keyboard. Neither is checked here
//! (checking would mean posting input to the real display). The lock state is the window server's session dictionary
//! (`CGSessionCopyCurrentDictionary`). Other systems read as unknown, which never grants the screen.

use std::path::Path;
use std::time::Duration;

/// How hard the OS is pressed for memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressure {
    Normal,
    Warn,
    Critical,
    Unknown,
}

/// A snapshot of host facts.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SysFacts {
    /// Bytes free for an unprivileged user on the filesystem of the path asked about.
    pub disk_free_bytes: Option<u64>,
    /// The 1, 5 and 15 minute load averages (none on Windows).
    pub load: Option<[f64; 3]>,
    pub memory: MemoryPressure,
}

/// Reads the facts for the filesystem holding `path`.
pub fn read(path: &Path) -> SysFacts {
    SysFacts {
        disk_free_bytes: free_disk(path).ok(),
        load: load_average(),
        memory: memory_pressure(),
    }
}

/// Bytes free for an unprivileged user on the filesystem of a path.
pub fn free_disk(path: &Path) -> std::io::Result<u64> {
    #[cfg(unix)]
    {
        crate::posix::free_bytes(path)
    }
    #[cfg(windows)]
    {
        crate::windows::free_bytes(path)
    }
}

/// The 1, 5 and 15 minute load averages.
pub fn load_average() -> Option<[f64; 3]> {
    #[cfg(unix)]
    {
        crate::posix::load_average()
    }
    #[cfg(windows)]
    {
        None
    }
}

/// The OS memory-pressure level.
pub fn memory_pressure() -> MemoryPressure {
    #[cfg(target_vendor = "apple")]
    {
        crate::posix::sysctl_i32("kern.memorystatus_vm_pressure_level")
            .map(level_from_darwin)
            .unwrap_or(MemoryPressure::Unknown)
    }
    #[cfg(all(unix, not(target_vendor = "apple")))]
    {
        std::fs::read_to_string("/proc/pressure/memory")
            .ok()
            .and_then(|t| psi_some_avg10(&t))
            .map(level_from_psi)
            .unwrap_or(MemoryPressure::Unknown)
    }
    #[cfg(windows)]
    {
        crate::windows::commit_ratio()
            .map(level_from_commit)
            .unwrap_or(MemoryPressure::Unknown)
    }
}

/// macOS levels: 1 normal, 2 warn, 4 critical.
pub fn level_from_darwin(level: i32) -> MemoryPressure {
    match level {
        1 => MemoryPressure::Normal,
        2 => MemoryPressure::Warn,
        4 => MemoryPressure::Critical,
        _ => MemoryPressure::Unknown,
    }
}

/// Linux PSI `some avg10` (percent of time some task stalled on memory over 10 s): 10 % warns, 40 % is critical.
pub fn level_from_psi(avg10: f64) -> MemoryPressure {
    if avg10 >= 40.0 {
        MemoryPressure::Critical
    } else if avg10 >= 10.0 {
        MemoryPressure::Warn
    } else {
        MemoryPressure::Normal
    }
}

/// Windows commit charge over commit limit: 85 % warns, 95 % is critical.
pub fn level_from_commit(ratio: f64) -> MemoryPressure {
    if ratio >= 0.95 {
        MemoryPressure::Critical
    } else if ratio >= 0.85 {
        MemoryPressure::Warn
    } else {
        MemoryPressure::Normal
    }
}

/// Parses `some avg10=<x>` from `/proc/pressure/memory`.
pub fn psi_some_avg10(text: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.starts_with("some "))?;
    line.split_whitespace()
        .find_map(|f| f.strip_prefix("avg10="))
        .and_then(|v| v.parse().ok())
}

/// Parses `/proc/loadavg`.
pub fn parse_loadavg(text: &str) -> Option<[f64; 3]> {
    let mut it = text.split_whitespace().map(|f| f.parse::<f64>().ok());
    Some([it.next()??, it.next()??, it.next()??])
}

// ------------------------------------------------------------------------------------------------ owner presence

/// The console session's lock state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleState {
    /// The session is on the console and its screen is not locked.
    Unlocked,
    /// The screen is locked, or the session is not on the console (another user's session is, by fast user
    /// switching).
    Locked,
    /// This process cannot tell: it has no window-server session (a daemon outside the console user's session), or
    /// the system is not macOS.
    Unknown,
}

/// One reading of whether the owner is at the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Presence {
    pub console: ConsoleState,
    /// Time since the last hardware input; `None` when it cannot be read.
    pub idle: Option<Duration>,
}

/// Where owner presence is read from: the OS ([`SystemPresence`]) or a double a test injects.
pub trait PresenceSource: Send + Sync {
    fn read(&self) -> Presence;
}

/// The OS's reading: the window-server session and the HID system's idle clock on macOS; elsewhere
/// `ConsoleState::Unknown` with no idle time, which never grants the screen.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemPresence;

impl PresenceSource for SystemPresence {
    fn read(&self) -> Presence {
        #[cfg(target_os = "macos")]
        {
            presence_imp::read()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Presence {
                console: ConsoleState::Unknown,
                idle: None,
            }
        }
    }
}

/// The OS's owner-presence reading ([`SystemPresence`]).
pub fn presence() -> Presence {
    SystemPresence.read()
}

/// The console state from the session dictionary's two flags: `kCGSSessionOnConsoleKey` false (the session is not
/// on the console) or `CGSSessionScreenIsLocked` true is locked. An unlocked session must positively be on the
/// console; absent or malformed session information is unknown. A flag that is absent or not a boolean is `None`.
pub fn console_from(on_console: Option<bool>, locked: Option<bool>) -> ConsoleState {
    if on_console == Some(false) || locked == Some(true) {
        ConsoleState::Locked
    } else if on_console == Some(true) {
        ConsoleState::Unlocked
    } else {
        ConsoleState::Unknown
    }
}

/// The idle time from the seconds the OS reports; a negative, NaN, infinite or unrepresentable reading is unknown.
pub fn idle_from(secs: f64) -> Option<Duration> {
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(secs).ok()
}

#[cfg(target_os = "macos")]
mod presence_imp {
    use super::{ConsoleState, Presence};
    use std::ffi::{CStr, c_char, c_ulong, c_void};

    type CFTypeRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    const UTF8: u32 = 0x0800_0100; // kCFStringEncodingUTF8
    const HID_SYSTEM_STATE: i32 = 1; // kCGEventSourceStateHIDSystemState
    const ANY_INPUT_EVENT: u32 = !0; // kCGAnyInputEventType
    const ON_CONSOLE_KEY: &CStr = c"kCGSSessionOnConsoleKey"; // kCGSessionOnConsoleKey
    const SCREEN_LOCKED_KEY: &CStr = c"CGSSessionScreenIsLocked";

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(alloc: *const c_void, s: *const c_char, encoding: u32) -> CFStringRef;
        fn CFDictionaryGetValue(dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
        fn CFGetTypeID(value: CFTypeRef) -> c_ulong;
        fn CFBooleanGetTypeID() -> c_ulong;
        fn CFBooleanGetValue(value: CFTypeRef) -> u8;
        fn CFRelease(value: *const c_void);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event: u32) -> f64;
        fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    }

    pub fn read() -> Presence {
        // SAFETY: plain values; the call only reads the HID system's event clock.
        let secs = unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, ANY_INPUT_EVENT) };
        Presence {
            console: console(),
            idle: super::idle_from(secs),
        }
    }

    fn console() -> ConsoleState {
        // SAFETY: no arguments; the result is NULL or a dictionary this process owns (Copy rule).
        let dict = unsafe { CGSessionCopyCurrentDictionary() };
        if dict.is_null() {
            return ConsoleState::Unknown;
        }
        let on_console = flag(dict, ON_CONSOLE_KEY);
        let locked = flag(dict, SCREEN_LOCKED_KEY);
        // SAFETY: the dictionary copied above, released once, after every value borrowed from it has been read.
        unsafe { CFRelease(dict) };
        super::console_from(on_console, locked)
    }

    /// The boolean under `name` in a live dictionary; `None` when it is absent or not a CFBoolean.
    fn flag(dict: CFDictionaryRef, name: &CStr) -> Option<bool> {
        // SAFETY: a NUL-terminated ASCII string; the default allocator.
        let key = unsafe { CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), UTF8) };
        if key.is_null() {
            return None;
        }
        // SAFETY: a live dictionary and a live CFString key; the value is borrowed from the dictionary (Get rule),
        // never released here, and its type is checked before it is read as a boolean.
        let value = unsafe {
            let value = CFDictionaryGetValue(dict, key);
            if value.is_null() || CFGetTypeID(value) != CFBooleanGetTypeID() {
                None
            } else {
                Some(CFBooleanGetValue(value) != 0)
            }
        };
        // SAFETY: the key was created above and is released once.
        unsafe { CFRelease(key) };
        value
    }
}

/// COMPUTER-USE-01: the name of the executable of this process, the one that starts sessions. macOS asks Screen
/// Recording and Accessibility of exactly this process (or the app that launched it), so a reason names it.
pub fn process_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "the worker".to_string())
}

#[cfg(target_os = "macos")]
mod macos_gui {
    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        /// `SessionGetInfo(callerSecuritySession, &id, &attributes)`: the caller's security session.
        fn SessionGetInfo(session: u32, session_id: *mut u32, attributes: *mut u32) -> i32;
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        /// Whether this process may capture the screen; never shows the system prompt.
        fn CGPreflightScreenCaptureAccess() -> bool;
    }
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        /// Whether this process is a trusted accessibility client; the plain form never prompts.
        fn AXIsProcessTrusted() -> bool;
    }

    const CALLER_SECURITY_SESSION: u32 = u32::MAX;
    const SESSION_HAS_GRAPHIC_ACCESS: u32 = 0x0010;

    pub fn has_graphic_access() -> Option<bool> {
        let mut id = 0u32;
        let mut attributes = 0u32;
        // SAFETY: both out-pointers are valid for writes for the call; the function only fills them.
        let status = unsafe { SessionGetInfo(CALLER_SECURITY_SESSION, &mut id, &mut attributes) };
        (status == 0).then_some(attributes & SESSION_HAS_GRAPHIC_ACCESS != 0)
    }

    pub fn screen_recording() -> bool {
        // SAFETY: a plain query with no arguments and no side effect.
        unsafe { CGPreflightScreenCaptureAccess() }
    }

    pub fn accessibility() -> bool {
        // SAFETY: a plain query with no arguments and no side effect.
        unsafe { AXIsProcessTrusted() }
    }
}

/// Local GUI server sockets named by the session environment. A forwarded SSH display is not a local GUI login,
/// and a variable alone is no evidence that a display server actually exists.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn gui_socket_candidates(env: impl Fn(&str) -> Option<String>) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    if let (Some(runtime), Some(display)) = (env("XDG_RUNTIME_DIR"), env("WAYLAND_DISPLAY")) {
        let runtime = std::path::PathBuf::from(runtime);
        let display = Path::new(&display);
        if runtime.is_absolute() && display.components().count() == 1 && display.file_name().is_some() {
            paths.push(runtime.join(display));
        }
    }
    if let Some(display) = env("DISPLAY")
        && let Some(local) = display.strip_prefix(':').or_else(|| display.strip_prefix("unix:"))
        && let Some(number) = local.split('.').next().and_then(|n| n.parse::<u32>().ok())
    {
        paths.push(std::path::PathBuf::from(format!("/tmp/.X11-unix/X{number}")));
    }
    paths
}

/// COMPUTER-USE-01: whether this process runs in a GUI login session, so a screen exists for it to capture. `Err`
/// is the plain reason when not.
pub fn gui_session() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        match macos_gui::has_graphic_access() {
            Some(true) => Ok(()),
            Some(false) => Err("No GUI login session: the worker runs over SSH or as a LaunchDaemon".into()),
            None => Err("No GUI login session: the worker cannot read its security session".into()),
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::os::unix::fs::FileTypeExt;
        let sockets = gui_socket_candidates(|key| std::env::var(key).ok());
        if sockets
            .iter()
            .any(|path| std::fs::metadata(path).is_ok_and(|m| m.file_type().is_socket()))
        {
            Ok(())
        } else {
            Err("No GUI login session: no local display server socket is available to the worker".into())
        }
    }
    #[cfg(windows)]
    {
        Err("No GUI login session check exists on Windows yet, so computer use reads as none".into())
    }
}

/// COMPUTER-USE-01: whether macOS Screen Recording is granted to this process, asked without the system prompt
/// (`CGPreflightScreenCaptureAccess`). `None` where the permission does not exist (not macOS).
pub fn screen_recording_granted() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        Some(macos_gui::screen_recording())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// COMPUTER-USE-01: whether macOS Accessibility is granted to this process, asked without the system prompt
/// (`AXIsProcessTrusted`). `None` where the permission does not exist (not macOS).
pub fn accessibility_granted() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        Some(macos_gui::accessibility())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_sources_are_parsed() {
        let psi = "some avg10=12.50 avg60=3.00 avg300=1.00 total=123\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
        assert_eq!(psi_some_avg10(psi), Some(12.5));
        assert_eq!(level_from_psi(12.5), MemoryPressure::Warn);
        assert_eq!(level_from_psi(0.1), MemoryPressure::Normal);
        assert_eq!(level_from_psi(55.0), MemoryPressure::Critical);
        assert_eq!(psi_some_avg10("garbage"), None);
        assert_eq!(level_from_darwin(4), MemoryPressure::Critical);
        assert_eq!(level_from_darwin(9), MemoryPressure::Unknown);
        assert_eq!(level_from_commit(0.9), MemoryPressure::Warn);
        assert_eq!(parse_loadavg("0.52 0.58 0.59 1/467 12345\n"), Some([0.52, 0.58, 0.59]));
        assert_eq!(parse_loadavg("x"), None);
    }

    #[test]
    fn the_gui_and_permission_preflights_answer_without_a_prompt() {
        // Only the preflight calls, which never prompt; their values depend on the machine and are not asserted.
        let _ = gui_session();
        let _ = screen_recording_granted();
        let _ = accessibility_granted();
        #[cfg(not(target_os = "macos"))]
        assert_eq!((screen_recording_granted(), accessibility_granted()), (None, None));
        assert!(!process_name().is_empty());
        let paths = |display: &str, wayland: &str| {
            gui_socket_candidates(|key| match key {
                "DISPLAY" => Some(display.into()),
                "WAYLAND_DISPLAY" => Some(wayland.into()),
                "XDG_RUNTIME_DIR" => Some("/run/user/1000".into()),
                _ => None,
            })
        };
        assert_eq!(
            paths(":0.0", "wayland-0"),
            [
                std::path::PathBuf::from("/run/user/1000/wayland-0"),
                std::path::PathBuf::from("/tmp/.X11-unix/X0")
            ]
        );
        assert!(
            paths("localhost:10.0", "../outside").is_empty(),
            "SSH forwarding and traversing paths are not local GUI proof"
        );
    }

    #[test]
    fn real_facts_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let facts = read(dir.path());
        assert!(facts.disk_free_bytes.is_some_and(|b| b > 0));
        #[cfg(unix)]
        assert!(facts.load.is_some());
        #[cfg(target_vendor = "apple")]
        assert_ne!(facts.memory, MemoryPressure::Unknown);
    }

    #[test]
    fn the_session_flags_decode_to_a_console_state() {
        assert_eq!(console_from(Some(true), None), ConsoleState::Unlocked);
        assert_eq!(console_from(Some(true), Some(false)), ConsoleState::Unlocked);
        assert_eq!(console_from(Some(true), Some(true)), ConsoleState::Locked);
        // A session switched away from the console (fast user switching) is locked, whatever its own lock flag.
        assert_eq!(console_from(Some(false), None), ConsoleState::Locked);
        assert_eq!(console_from(Some(false), Some(false)), ConsoleState::Locked);
        assert_eq!(console_from(None, Some(true)), ConsoleState::Locked);
        assert_eq!(console_from(None, None), ConsoleState::Unknown);
        assert_eq!(console_from(None, Some(false)), ConsoleState::Unknown);
    }

    #[test]
    fn an_impossible_idle_reading_is_unknown() {
        assert_eq!(idle_from(0.0), Some(Duration::ZERO));
        assert_eq!(idle_from(612.25), Some(Duration::from_millis(612_250)));
        assert_eq!(idle_from(-0.5), None);
        assert_eq!(idle_from(f64::NAN), None);
        assert_eq!(idle_from(f64::INFINITY), None);
        assert_eq!(idle_from(f64::NEG_INFINITY), None);
        assert_eq!(idle_from(f64::MAX), None, "beyond what a Duration holds");
    }

    #[test]
    fn a_presence_source_is_a_shareable_trait_object() {
        fn shareable<T: Send + Sync + ?Sized>() {}
        shareable::<dyn PresenceSource>();
        let source: std::sync::Arc<dyn PresenceSource> = std::sync::Arc::new(SystemPresence);
        let reading = source.read();
        #[cfg(not(target_os = "macos"))]
        assert_eq!(
            reading,
            Presence {
                console: ConsoleState::Unknown,
                idle: None
            }
        );
        let _ = reading;
    }

    // Reads the real session and idle clock without asserting the owner's state, which this test cannot know.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_system_presence_is_read_without_panicking() {
        let reading = presence();
        if reading.console != ConsoleState::Unknown {
            let idle = reading.idle.expect("a known console session has an idle time");
            assert!(idle.as_secs_f64().is_finite());
        }
    }
}
