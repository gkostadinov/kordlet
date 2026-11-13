//! Windows: a per-user Scheduled Task at logon, ported from v1.
//!
//! The task runs `conhost.exe --headless kordlet.exe run-current <role> ...` so no window ever shows and every child
//! shares that hidden console. It runs as the user's SID with an interactive token and least privilege, restarts on
//! failure every minute, has no time limit, and is written as UTF-16 XML (what `schtasks /Create /XML` reads).
//! Arguments are quoted the way `CommandLineToArgvW` reads them back.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::switch::{Commands, ServiceError, Spec, checked};

/// Where the task XML is kept (beside the receipt).
pub fn definition_path(state: &Path) -> PathBuf {
    state.join("task.xml")
}

/// Whether a string is a SID (`S-1-5-21-...`).
pub fn sid_ok(sid: &str) -> bool {
    let mut parts = sid.split('-');
    parts.next() == Some("S") && parts.next() == Some("1") && {
        let rest: Vec<&str> = parts.collect();
        rest.len() >= 2
            && rest
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    }
}

/// One argument quoted for `CommandLineToArgvW` (Python's `subprocess.list2cmdline`).
pub fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

fn esc(value: &str) -> Result<String, ServiceError> {
    Ok(checked(value)?
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;"))
}

/// The task XML as text (before UTF-16 encoding).
pub fn task_xml(spec: &Spec, sid: &str) -> Result<String, ServiceError> {
    if !sid_ok(sid) {
        return Err(ServiceError::Invalid("the account is not a SID".into()));
    }
    let argv = spec.argv();
    let arguments: Vec<String> = std::iter::once("--headless".to_string())
        .chain(argv.iter().map(|a| quote_arg(a)))
        .collect();
    let user = esc(sid)?;
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n\
         <Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
         <RegistrationInfo><Description>Kordlet {role}</Description></RegistrationInfo>\n\
         <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>\n\
         <Principals><Principal id=\"Author\"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType>\
         <RunLevel>LeastPrivilege</RunLevel></Principal></Principals>\n\
         <Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\
         <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\
         <AllowHardTerminate>true</AllowHardTerminate><StartWhenAvailable>true</StartWhenAvailable><Enabled>true</Enabled>\
         <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\
         <RestartOnFailure><Interval>PT1M</Interval><Count>999</Count></RestartOnFailure></Settings>\n\
         <Actions Context=\"Author\"><Exec><Command>%SystemRoot%\\System32\\conhost.exe</Command>\
         <Arguments>{args}</Arguments><WorkingDirectory>{cwd}</WorkingDirectory></Exec></Actions>\n\
         </Task>\n",
        role = esc(&spec.role)?,
        args = esc(&arguments.join(" "))?,
        cwd = esc(&spec.install.to_string_lossy())?,
    ))
}

/// UTF-16LE with a byte-order mark.
pub fn utf16(text: &str) -> Vec<u8> {
    let mut out = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// The service-manager commands of a task.
pub fn commands(name: &str, definition: &Path) -> Commands {
    let s = |args: &[&str]| -> Vec<String> {
        std::iter::once("schtasks.exe")
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect()
    };
    let xml = definition.to_string_lossy().to_string();
    Commands {
        load: vec![s(&["/Create", "/TN", name, "/XML", &xml, "/F"])],
        enable: vec![s(&["/Change", "/TN", name, "/ENABLE"])],
        start: vec![s(&["/Run", "/TN", name])],
        stop: vec![s(&["/End", "/TN", name])],
        disable: vec![s(&["/Change", "/TN", name, "/DISABLE"])],
        unload: Vec::new(),
    }
}

/// Detaches a command from the calling task with a one-shot task that runs it once, now.
pub fn detach(argv: &[String], tag: &str) -> Vec<Vec<String>> {
    let name = format!("kordlet-switch-{tag}");
    let line: Vec<String> = argv.iter().map(|a| quote_arg(a)).collect();
    vec![
        [
            "schtasks.exe",
            "/Create",
            "/TN",
            &name,
            "/SC",
            "ONCE",
            "/ST",
            "00:00",
            "/TR",
            &line.join(" "),
            "/F",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
        ["schtasks.exe", "/Run", "/TN", &name]
            .iter()
            .map(|s| s.to_string())
            .collect(),
    ]
}

/// A v1 task carries no environment (v1 put it in its `run.py`): what [`super::switch`] reads from there.
pub fn environment(_text: &str) -> BTreeMap<String, String> {
    BTreeMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_quoted_as_windows_reads_them() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg("C:\\Program Files\\k.exe"), "\"C:\\Program Files\\k.exe\"");
        assert_eq!(quote_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_arg("ends\\ "), "\"ends\\ \"");
        assert_eq!(quote_arg("dir\\ x\\"), "\"dir\\ x\\\\\"");
        assert_eq!(quote_arg(""), "\"\"");
    }

    #[test]
    fn the_task_runs_headless_with_least_privilege_and_restarts() {
        let spec = Spec::example();
        let xml = task_xml(&spec, "S-1-5-21-1-2-3-1001").unwrap();
        assert!(xml.contains("conhost.exe</Command><Arguments>--headless "));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel>"));
        assert!(xml.contains("<RestartOnFailure><Interval>PT1M</Interval>"));
        assert!(xml.contains("run-current worker"));
        assert!(task_xml(&spec, "WORKGROUP\\user").is_err());
        let bytes = utf16(&xml);
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
    }

    #[test]
    fn a_sid_is_recognised() {
        assert!(sid_ok("S-1-5-21-3623811015-3361044348-30300820-1013"));
        assert!(!sid_ok("S-1-5"));
        assert!(!sid_ok("S-1-5-x"));
    }
}
