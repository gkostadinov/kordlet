//! Linux: a systemd user unit (`~/.config/systemd/user/<name>.service`), ported from v1's `install_service.py`.
//!
//! The unit runs the launcher (`kordlet run-current <role>`) with `Restart=always`, `KillMode=control-group` (a stop
//! takes the whole tree) and `UMask=0077`. Every argument and environment value is quoted for systemd: `\` and `"`
//! are escaped, `%` is doubled (a specifier) and, in `ExecStart`, `$` is doubled (an expansion). Control characters
//! are refused.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::switch::{Commands, ServiceError, Spec, checked};

/// The unit file of a service.
pub fn definition_path(home: &Path, name: &str) -> PathBuf {
    home.join(".config/systemd/user").join(format!("{name}.service"))
}

/// One quoted `ExecStart` argument (`exec`) or `Environment=` assignment.
pub fn quote(value: &str, exec: bool) -> Result<String, ServiceError> {
    let v = checked(value)?
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    Ok(format!("\"{}\"", if exec { v.replace('$', "$$") } else { v }))
}

/// The unit text.
pub fn unit(spec: &Spec) -> Result<String, ServiceError> {
    let argv: Vec<String> = spec.argv().iter().map(|a| quote(a, true)).collect::<Result<_, _>>()?;
    let mut out = format!(
        "# Managed by kordlet service install\n[Unit]\nDescription=Kordlet {role}\nStartLimitIntervalSec=0\n\
         [Service]\nType=simple\nExecStart={exec}\nWorkingDirectory={cwd}\nRestart=always\nRestartSec=5\n\
         TimeoutStopSec=45\nKillMode=control-group\nUMask=0077\n",
        role = spec.role,
        exec = argv.join(" "),
        // WorkingDirectory= takes the rest of the line as the path, without quotes; only `%` is special.
        cwd = checked(&spec.install.to_string_lossy())?.replace('%', "%%"),
    );
    for (k, v) in &spec.env {
        out.push_str(&format!("Environment={}\n", quote(&format!("{k}={v}"), false)?));
    }
    out.push_str("[Install]\nWantedBy=default.target\n");
    Ok(out)
}

fn ctl(args: &[&str]) -> Vec<String> {
    let mut argv = vec!["systemctl".to_string(), "--user".to_string()];
    argv.extend(args.iter().map(|s| s.to_string()));
    argv
}

/// The service-manager commands of a unit.
pub fn commands(name: &str) -> Commands {
    let unit = format!("{name}.service");
    Commands {
        load: vec![ctl(&["daemon-reload"])],
        enable: vec![ctl(&["enable", &unit])],
        start: vec![ctl(&["start", &unit])],
        stop: vec![ctl(&["stop", &unit])],
        disable: vec![ctl(&["disable", &unit])],
        unload: vec![ctl(&["daemon-reload"])],
    }
}

/// Detaches a command from the calling service, so stopping that service does not stop it.
pub fn detach(argv: &[String], tag: &str) -> Vec<String> {
    let mut out = vec![
        "systemd-run".to_string(),
        "--user".to_string(),
        "--no-block".to_string(),
        "--collect".to_string(),
        format!("--unit=kordlet-switch-{tag}"),
    ];
    out.extend(argv.iter().cloned());
    out
}

/// The `Environment=` assignments of a unit (v1's or ours), unquoted.
pub fn environment(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("Environment=") else {
            continue;
        };
        let raw = rest.trim();
        let inner = raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')).unwrap_or(raw);
        let mut value = String::new();
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    if let Some(n) = chars.next() {
                        value.push(n);
                    }
                }
                '%' if chars.peek() == Some(&'%') => {
                    chars.next();
                    value.push('%');
                }
                c => value.push(c),
            }
        }
        if let Some((k, v)) = value.split_once('=') {
            out.insert(k.to_string(), v.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specifiers_dollars_and_quotes_are_escaped_and_controls_refused() {
        assert_eq!(quote("a%b$c\"d\\e", true).unwrap(), "\"a%%b$$c\\\"d\\\\e\"");
        assert_eq!(quote("A=$HOME", false).unwrap(), "\"A=$HOME\"");
        assert!(quote("a\nb", true).is_err());
    }

    #[test]
    fn the_unit_restarts_kills_the_group_and_keeps_its_environment_readable_back() {
        let spec = Spec::example();
        let text = unit(&spec).unwrap();
        assert!(text.contains("Restart=always\n"));
        assert!(text.contains("KillMode=control-group\n"));
        assert!(text.contains("UMask=0077\n"));
        assert!(text.contains("\"run-current\" \"worker\""));
        assert_eq!(environment(&text), spec.env);
    }

    #[test]
    fn a_v1_unit_s_environment_is_read() {
        let v1 = "[Service]\nExecStart=\"/usr/bin/python3\" \"-u\" \"/s/run.py\"\n\
                  Environment=\"PYTHONUNBUFFERED=1\"\nEnvironment=\"PATH=/home/user/.cargo/bin:/usr/bin\"\n\
                  Environment=\"CARGO_BUILD_JOBS=4\"\n";
        let env = environment(v1);
        assert_eq!(env["PATH"], "/home/user/.cargo/bin:/usr/bin");
        assert_eq!(env["CARGO_BUILD_JOBS"], "4");
    }
}
