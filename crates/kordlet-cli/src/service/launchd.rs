//! macOS: a LaunchAgent in the GUI domain (`~/Library/LaunchAgents/<label>.plist`), ported from v1.
//!
//! The plist runs the launcher with `KeepAlive` and `RunAtLoad`, a 5 s throttle, `Umask` 077 and the log as both
//! output streams. No shell is involved: `ProgramArguments` is the argv itself. It is written as XML by hand, every
//! string escaped.
//!
//! The process type is `Standard` with `Nice` 5, not `Background`: a background job and everything it starts (a
//! worker's agents, builds and trusted tests) is held to the efficiency cores with throttled I/O and coalesced timers,
//! which made card work take hours, ran test steps past their time limit and failed latency checks under no real
//! load. Nice 5 still lets the owner's own work go first.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::switch::{Commands, ServiceError, Spec, checked};

/// The plist of a label.
pub fn definition_path(home: &Path, name: &str) -> PathBuf {
    home.join("Library/LaunchAgents").join(format!("{name}.plist"))
}

fn esc(value: &str) -> Result<String, ServiceError> {
    Ok(checked(value)?
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;"))
}

fn string(value: &str) -> Result<String, ServiceError> {
    Ok(format!("<string>{}</string>", esc(value)?))
}

/// The plist text.
pub fn plist(spec: &Spec) -> Result<String, ServiceError> {
    let mut args = String::new();
    for a in spec.argv() {
        args.push_str(&format!("\t\t{}\n", string(&a)?));
    }
    let mut env = String::new();
    for (k, v) in &spec.env {
        env.push_str(&format!("\t\t<key>{}</key>\n\t\t{}\n", esc(k)?, string(v)?));
    }
    let log = spec.log.to_string_lossy();
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n\
         \t<key>Label</key>\n\t{label}\n\
         \t<key>ProgramArguments</key>\n\t<array>\n{args}\t</array>\n\
         \t<key>WorkingDirectory</key>\n\t{cwd}\n\
         \t<key>RunAtLoad</key>\n\t<true/>\n\
         \t<key>KeepAlive</key>\n\t<true/>\n\
         \t<key>ThrottleInterval</key>\n\t<integer>5</integer>\n\
         \t<key>ExitTimeOut</key>\n\t<integer>45</integer>\n\
         \t<key>ProcessType</key>\n\t<string>Standard</string>\n\
         \t<key>Nice</key>\n\t<integer>5</integer>\n\
         \t<key>Umask</key>\n\t<integer>63</integer>\n\
         \t<key>EnvironmentVariables</key>\n\t<dict>\n{env}\t</dict>\n\
         \t<key>StandardOutPath</key>\n\t{log}\n\
         \t<key>StandardErrorPath</key>\n\t{log}\n\
         </dict>\n</plist>\n",
        label = string(&spec.name)?,
        cwd = string(&spec.install.to_string_lossy())?,
        log = string(&log)?,
    ))
}

/// The service-manager commands of a label in the GUI domain of `uid`.
pub fn commands(name: &str, uid: u32, definition: &Path) -> Commands {
    let target = format!("gui/{uid}/{name}");
    let l = |args: &[&str]| -> Vec<String> {
        std::iter::once("launchctl")
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect()
    };
    let domain = format!("gui/{uid}");
    let plist = definition.to_string_lossy().to_string();
    Commands {
        load: Vec::new(),
        enable: vec![l(&["enable", &target])],
        start: vec![l(&["bootstrap", &domain, &plist])],
        stop: vec![l(&["bootout", &target])],
        disable: vec![l(&["disable", &target])],
        unload: Vec::new(),
    }
}

/// The `EnvironmentVariables` of a plist written by v1 (Python's `plistlib`) or by us.
pub fn environment(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(start) = text.find("<key>EnvironmentVariables</key>") else {
        return out;
    };
    let rest = &text[start..];
    let Some(open) = rest.find("<dict>") else {
        return out;
    };
    let Some(close) = rest[open..].find("</dict>") else {
        return out;
    };
    let body = &rest[open + 6..open + close];
    let unesc = |s: &str| s.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
    let mut key: Option<String> = None;
    for part in body.split('<').filter(|p| !p.trim().is_empty()) {
        if let Some(k) = part.strip_prefix("key>") {
            key = Some(unesc(k));
        } else if let Some(v) = part.strip_prefix("string>")
            && let Some(k) = key.take()
        {
            out.insert(k, unesc(v));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plist_keeps_the_argv_without_a_shell_and_its_environment_reads_back() {
        let mut spec = Spec::example();
        spec.args = vec!["--config".into(), "/a & b/<w>.toml".into()];
        let text = plist(&spec).unwrap();
        assert!(text.contains("<string>/a &amp; b/&lt;w&gt;.toml</string>"));
        assert!(text.contains("<key>KeepAlive</key>\n\t<true/>"));
        assert!(!text.contains("/bin/sh"));
        assert_eq!(environment(&text), spec.env);
    }

    // A service and the work it starts run at normal priority on every core, a little behind the owner's own work:
    // never as a throttled background job.
    #[test]
    fn the_plist_runs_the_service_as_a_standard_process_at_nice_5() {
        let text = plist(&Spec::example()).unwrap();
        assert!(
            text.contains("<key>ProcessType</key>\n\t<string>Standard</string>"),
            "{text}"
        );
        assert!(text.contains("<key>Nice</key>\n\t<integer>5</integer>"), "{text}");
        assert!(!text.contains("Background"), "{text}");
    }

    #[test]
    fn a_v1_plist_s_environment_is_read() {
        let v1 = "<plist version=\"1.0\"><dict><key>EnvironmentVariables</key><dict>\
                  <key>PATH</key><string>/opt/homebrew/bin:/usr/bin</string>\
                  <key>PYTHONUNBUFFERED</key><string>1</string></dict><key>KeepAlive</key><true/></dict></plist>";
        let env = environment(v1);
        assert_eq!(env["PATH"], "/opt/homebrew/bin:/usr/bin");
        assert_eq!(env.len(), 2);
    }

    #[test]
    fn the_commands_bootstrap_into_the_gui_domain() {
        let c = commands(
            "kordlet-worker",
            501,
            Path::new("/u/Library/LaunchAgents/kordlet-worker.plist"),
        );
        assert_eq!(c.start[0][1], "bootstrap");
        assert_eq!(c.start[0][2], "gui/501");
        assert_eq!(c.stop[0], ["launchctl", "bootout", "gui/501/kordlet-worker"]);
        assert_eq!(c.disable[0][1], "disable");
    }
}
