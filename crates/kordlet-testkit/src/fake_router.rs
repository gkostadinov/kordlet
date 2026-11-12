//! The fake external scorer: a loopback endpoint that answers v1's route requests (the named Choice question
//! protocol of `swarmhub/routing.py`) from a script.
//!
//! Each `[[router_script]]` entry answers one request, in order; the last entry answers every later one. An answer
//! is a choice, a low-confidence choice, a delay beyond the caller's timeout, an HTTP error or a malformed body.
//! [`compile`] turns the script into a plan of concrete answers; the endpoint that serves the plan is a small child
//! process (see [`crate::trap`] for why this crate binds no socket), which also logs every request it receives.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::trap::PythonServer;

/// One scripted answer.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RouterScript {
    /// `choice`, `low_confidence`, `delay`, `error` or `malformed`.
    pub answer: String,
    /// The candidate to choose, by position in the request's sorted candidate keys (`w000`, `w001`, ...).
    #[serde(default)]
    pub choice: usize,
    /// The probability given to the chosen candidate (`choice` and `delay`).
    #[serde(default)]
    pub probability: Option<f64>,
    /// The model name in the answer.
    #[serde(default)]
    pub model: Option<String>,
    /// The HTTP status of an `error` answer.
    #[serde(default)]
    pub status: Option<u16>,
    /// Milliseconds to wait before a `delay` answer.
    #[serde(default)]
    pub delay_ms: Option<u64>,
}

/// One answer of the plan the endpoint serves: a status, a delay and a body template.
///
/// The body is final except for the candidate keys, which only the request names: `probabilities` holds
/// `{"chosen": p, "other": q}` and the server spreads them over the request's keys.
pub fn compile(script: &[RouterScript]) -> Result<Vec<Value>, String> {
    script
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let n = i + 1;
            let model = s.model.clone().unwrap_or_else(|| "router-fixture-1".to_string());
            let choice = |p: f64| {
                json!({"status": 200, "delay_ms": s.delay_ms.unwrap_or(0), "choice": s.choice, "chosen": p, "model": model})
            };
            match s.answer.as_str() {
                "choice" => {
                    let p = s.probability.unwrap_or(0.9);
                    if !(0.0..=1.0).contains(&p) {
                        return Err(format!("router_script {n}: probability must be between 0 and 1"));
                    }
                    Ok(choice(p))
                }
                "low_confidence" => Ok(json!({"status": 200, "delay_ms": 0, "choice": s.choice, "chosen": "uniform", "model": model})),
                "delay" => Ok(json!({"status": 200, "delay_ms": s.delay_ms.unwrap_or(5_000), "choice": s.choice,
                                      "chosen": s.probability.unwrap_or(0.9), "model": model})),
                "error" => Ok(json!({"status": s.status.unwrap_or(500), "delay_ms": 0, "error": true})),
                "malformed" => Ok(json!({"status": 200, "delay_ms": 0, "malformed": true})),
                other => Err(format!("router_script {n}: unknown answer `{other}`")),
            }
        })
        .collect()
}

const ROUTER_SERVER: &str = r#"
import json, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
plan = json.load(open(sys.argv[1], encoding="utf-8"))
log = sys.argv[2]
state = {"n": 0}
lock = threading.Lock()
class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        return
    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        with lock:
            index = min(state["n"], len(plan) - 1)
            state["n"] += 1
            with open(log, "a", encoding="utf-8") as out:
                out.write(json.dumps({"n": index, "authorization": bool(self.headers.get("Authorization")),
                                      "body": raw.decode("utf-8", "replace")}) + "\n")
        answer = plan[index]
        time.sleep(answer.get("delay_ms", 0) / 1000)
        if answer.get("error"):
            body = json.dumps({"error": "scripted failure"}).encode()
        elif answer.get("malformed"):
            body = b'{"model": "x", "answers": {"route": {"type": "choice"'
        else:
            request = json.loads(raw or b"{}")
            keys = sorted(request.get("state", {}).get("workers", {}))
            key = keys[min(answer["choice"], len(keys) - 1)] if keys else "w000"
            n = max(1, len(keys))
            if answer["chosen"] == "uniform":
                chosen = 1.0 / n + (0.01 if n > 1 else 0.0)
            else:
                chosen = float(answer["chosen"])
            other = (1.0 - chosen) / (n - 1) if n > 1 else 0.0
            probabilities = {k: (chosen if k == key else other) for k in keys} or {key: 1.0}
            body = json.dumps({"model": answer["model"], "answers": {"route": {"type": "choice", "choice": key,
                               "confidence": chosen, "probabilities": probabilities}},
                               "usage": {"input_tokens": 12, "output_tokens": 1}}).encode()
        try:
            self.send_response(answer.get("status", 200))
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        except OSError:
            pass
server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
server.daemon_threads = True
print(json.dumps({"port": server.server_address[1]}), flush=True)
server.serve_forever()
"#;

/// A running fake router.
pub struct RouterServer {
    server: PythonServer,
    log: PathBuf,
}

impl RouterServer {
    /// Starts the endpoint for a script; its files live in `dir`.
    pub fn start(dir: &Path, script: &[RouterScript]) -> Result<RouterServer, String> {
        let plan = compile(script)?;
        if plan.is_empty() {
            return Err("the router script is empty".to_string());
        }
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let plan_path = dir.join("router-plan.json");
        let log = dir.join("router-requests.jsonl");
        std::fs::write(&plan_path, serde_json::to_vec(&plan).unwrap_or_default()).map_err(|e| e.to_string())?;
        std::fs::write(&log, "").map_err(|e| e.to_string())?;
        let server = PythonServer::start(
            dir,
            "router",
            ROUTER_SERVER,
            &[&plan_path.to_string_lossy(), &log.to_string_lossy()],
        )
        .map_err(|e| e.to_string())?;
        Ok(RouterServer { server, log })
    }

    /// The endpoint to configure as v1's router `endpoint`.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/v1/route", self.server.port())
    }

    /// The request bodies the endpoint received, in order.
    pub fn requests(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_compile_to_concrete_answers() {
        let script = vec![
            RouterScript {
                answer: "choice".into(),
                choice: 1,
                probability: Some(0.95),
                model: None,
                status: None,
                delay_ms: None,
            },
            RouterScript {
                answer: "error".into(),
                choice: 0,
                probability: None,
                model: None,
                status: Some(500),
                delay_ms: None,
            },
            RouterScript {
                answer: "delay".into(),
                choice: 0,
                probability: None,
                model: None,
                status: None,
                delay_ms: Some(3000),
            },
        ];
        let plan = compile(&script).expect("compiles");
        assert_eq!(plan[0]["choice"], 1);
        assert_eq!(plan[0]["chosen"], 0.95);
        assert_eq!(plan[1]["status"], 500);
        assert_eq!(plan[2]["delay_ms"], 3000);
        let bad = RouterScript {
            answer: "maybe".into(),
            choice: 0,
            probability: None,
            model: None,
            status: None,
            delay_ms: None,
        };
        assert!(compile(&[bad]).is_err());
    }
}
