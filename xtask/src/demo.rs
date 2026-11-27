//! `cargo xtask demo`: the README's screenshots, GIF and video, made from a seeded demo controller.
//!
//! ```text
//! cargo xtask demo [--out <dir>]    capture every asset into docs/assets (or <dir>)
//! cargo xtask demo --open           serve the demo and open mission control in a browser window
//! ```
//!
//! It builds the test kit's `kordlet-demo` binary (a Rust controller on loopback with made-up projects, cards,
//! machines, transcripts and approvals; nothing real is read or reached), starts it, and runs
//! `web/tests/capture-demo.mjs`, which drives Playwright's Chromium against it and turns the recordings into a GIF
//! and an MP4 with `ffmpeg`. Needs `npm --prefix web ci`, `npx --prefix web playwright install chromium` and
//! `ffmpeg` on the PATH. The demo stops when the capture ends.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

use crate::{cargo, repo_root};

const USAGE: &str = "usage: cargo xtask demo [--out <dir>] [--open]\n\
\n\
  --out <dir>   where the assets go (default docs/assets)\n\
  --open        serve the demo and open it in a browser window instead of capturing\n";

/// The capture script, relative to the repository.
pub const SCRIPT: &str = "web/tests/capture-demo.mjs";

pub fn run(args: &[String]) -> ExitCode {
    match run_inner(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("demo: {error}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug, Default, PartialEq)]
struct Options {
    out: Option<PathBuf>,
    open: bool,
    help: bool,
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--out" => options.out = Some(it.next().ok_or("--out needs a directory")?.into()),
            "--open" => options.open = true,
            "--help" | "-h" => options.help = true,
            other => return Err(format!("unknown argument `{other}`\n\n{USAGE}")),
        }
    }
    Ok(options)
}

/// Builds `kordlet-demo` and returns the path of its executable.
fn build(root: &std::path::Path) -> Result<PathBuf, String> {
    println!("    $ cargo build --locked -p kordlet-testkit --bin kordlet-demo");
    let out = Command::new(cargo())
        .args([
            "build",
            "--locked",
            "-q",
            "-p",
            "kordlet-testkit",
            "--bin",
            "kordlet-demo",
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("cannot run cargo: {e}"))?;
    if !out.status.success() {
        return Err("cargo could not build kordlet-demo".into());
    }
    executable(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| "cargo named no kordlet-demo executable".into())
}

/// The `kordlet-demo` executable named by cargo's JSON messages.
fn executable(messages: &str) -> Option<PathBuf> {
    messages
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == "kordlet-demo")
        .find_map(|m| m["executable"].as_str().map(PathBuf::from))
}

fn run_inner(args: &[String]) -> Result<(), String> {
    let options = parse_args(args)?;
    if options.help {
        print!("{USAGE}");
        return Ok(());
    }
    let root = repo_root()?;
    if !root.join("web/node_modules/@playwright/test").is_dir() {
        return Err("run `npm --prefix web ci` and `npx --prefix web playwright install chromium` first".into());
    }
    let exe = build(&root)?;
    // The demo serves until its standard input closes: it is held open here and dropped when the capture ends.
    let mut demo = Command::new(&exe)
        .args(["--port", "0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
    let first = demo
        .stdout
        .take()
        .and_then(|s| BufReader::new(s).lines().next())
        .and_then(Result::ok)
        .unwrap_or_default();
    let info: serde_json::Value = match serde_json::from_str(&first) {
        Ok(v) => v,
        Err(_) => {
            let _ = demo.kill();
            return Err(format!("the demo did not start: {first:?}"));
        }
    };
    let base = info["base_url"].as_str().unwrap_or_default().to_string();
    println!("    demo controller at {base}/app/");
    let mut node = Command::new("node");
    node.arg(root.join(SCRIPT))
        .arg("--base")
        .arg(&base)
        .env("KORDLET_SESSION", info["session"].as_str().unwrap_or_default())
        .env(
            "KORDLET_WORKER_TOKEN",
            info["worker_token"].as_str().unwrap_or_default(),
        )
        .current_dir(root.join("web"));
    if options.open {
        node.arg("--open");
    } else {
        let out = options.out.unwrap_or_else(|| root.join("docs/assets"));
        node.arg("--out").arg(out);
    }
    let status = node.status().map_err(|e| format!("cannot run node: {e}"));
    drop(demo.stdin.take());
    let _ = demo.wait();
    match status? {
        s if s.success() => Ok(()),
        s => Err(format!("the capture failed ({s})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_options_parse() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_args(&args(&[])).unwrap(), Options::default());
        let o = parse_args(&args(&["--out", "x", "--open"])).unwrap();
        assert_eq!((o.out, o.open), (Some(PathBuf::from("x")), true));
        assert!(parse_args(&args(&["--nope"])).is_err());
        assert!(parse_args(&args(&["--out"])).is_err());
    }

    #[test]
    fn the_executable_comes_from_cargos_messages() {
        let messages = concat!(
            "{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"other\"},\"executable\":\"/x/other\"}\n",
            "not json\n",
            "{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"kordlet-demo\"},\"executable\":\"/x/kordlet-demo\"}\n",
        );
        assert_eq!(executable(messages), Some(PathBuf::from("/x/kordlet-demo")));
        assert_eq!(executable("{}"), None);
    }

    #[test]
    fn the_capture_script_exists() {
        let root = repo_root().expect("the tests run inside the repository");
        assert!(root.join(SCRIPT).is_file());
    }
}
