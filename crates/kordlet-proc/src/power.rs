//! Keeping the machine awake while work runs.
//!
//! macOS: an IOKit power assertion (`PreventUserIdleSystemSleep`). Linux: a `systemd-inhibit` child that holds a
//! sleep inhibitor lock until its stdin closes. Windows: `SetThreadExecutionState` on a thread that lives as long as
//! the assertion. Dropping the `PowerAssertion` releases it.

use std::io;

/// Holds the machine awake until dropped.
#[derive(Debug)]
pub struct PowerAssertion {
    #[cfg(target_os = "macos")]
    id: u32,
    #[cfg(all(unix, not(target_os = "macos")))]
    child: Option<std::process::Child>,
    #[cfg(windows)]
    stop: Option<std::sync::mpsc::Sender<()>>,
}

impl PowerAssertion {
    /// Prevents idle system sleep. `reason` is shown by the OS tools that list assertions.
    pub fn hold(reason: &str) -> io::Result<Self> {
        imp::hold(reason)
    }
}

impl Drop for PowerAssertion {
    fn drop(&mut self) {
        imp::release(self);
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::PowerAssertion;
    use std::ffi::{CString, c_char, c_void};
    use std::io;

    type CFStringRef = *const c_void;
    const UTF8: u32 = 0x0800_0100; // kCFStringEncodingUTF8
    const LEVEL_ON: u32 = 255; // kIOPMAssertionLevelOn

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(alloc: *const c_void, s: *const c_char, encoding: u32) -> CFStringRef;
        fn CFRelease(value: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(kind: CFStringRef, level: u32, name: CFStringRef, id: *mut u32) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
    }

    fn cfstring(text: &str) -> io::Result<CFStringRef> {
        let c = CString::new(text.replace('\0', " ")).map_err(io::Error::other)?;
        // SAFETY: a NUL-terminated UTF-8 string; the default allocator.
        let s = unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8) };
        if s.is_null() {
            Err(io::Error::other("CFStringCreateWithCString failed"))
        } else {
            Ok(s)
        }
    }

    pub fn hold(reason: &str) -> io::Result<PowerAssertion> {
        let kind = cfstring("PreventUserIdleSystemSleep")?;
        let name = match cfstring(reason) {
            Ok(n) => n,
            Err(e) => {
                // SAFETY: created above, released once.
                unsafe { CFRelease(kind) };
                return Err(e);
            }
        };
        let mut id = 0u32;
        // SAFETY: two live CFStrings and a pointer to a local.
        let rc = unsafe { IOPMAssertionCreateWithName(kind, LEVEL_ON, name, &mut id) };
        // SAFETY: both strings were created above and are released once; IOKit retains what it keeps.
        unsafe {
            CFRelease(kind);
            CFRelease(name);
        }
        if rc != 0 {
            return Err(io::Error::other(format!("IOPMAssertionCreateWithName failed: {rc:#x}")));
        }
        Ok(PowerAssertion { id })
    }

    pub fn release(a: &mut PowerAssertion) {
        if a.id != 0 {
            // SAFETY: an assertion id returned by IOPMAssertionCreateWithName, released once.
            unsafe { IOPMAssertionRelease(a.id) };
            a.id = 0;
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use super::PowerAssertion;
    use std::io;
    use std::process::{Command, Stdio};

    pub fn hold(reason: &str) -> io::Result<PowerAssertion> {
        // `cat` exits when its stdin closes, which happens when the assertion is dropped or this process ends.
        let child = Command::new("systemd-inhibit")
            .args(["--what=sleep:idle", "--who=kordlet", "--mode=block"])
            .arg(format!("--why={reason}"))
            .arg("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(PowerAssertion { child: Some(child) })
    }

    pub fn release(a: &mut PowerAssertion) {
        if let Some(mut child) = a.child.take() {
            drop(child.stdin.take());
            if matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(std::time::Duration::from_millis(50));
                if matches!(child.try_wait(), Ok(None)) {
                    let _ = child.kill();
                }
            }
            let _ = child.wait();
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::PowerAssertion;
    use std::io;
    use std::sync::mpsc;

    pub fn hold(reason: &str) -> io::Result<PowerAssertion> {
        let _ = reason;
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<io::Result<()>>();
        std::thread::Builder::new()
            .name("kordlet-power".into())
            .spawn(move || {
                let held = crate::windows::keep_awake(true);
                let ok = held.is_ok();
                let _ = ready_tx.send(held);
                if ok {
                    let _ = stop_rx.recv();
                    let _ = crate::windows::keep_awake(false);
                }
            })?;
        ready_rx.recv().map_err(io::Error::other)??;
        Ok(PowerAssertion { stop: Some(stop_tx) })
    }

    pub fn release(a: &mut PowerAssertion) {
        if let Some(stop) = a.stop.take() {
            let _ = stop.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[test]
    fn an_assertion_is_held_and_released() {
        let held = super::PowerAssertion::hold("kordlet test").expect("IOKit assertion");
        drop(held);
    }
}
