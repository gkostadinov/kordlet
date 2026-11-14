//! `kordlet schema-dump`: writes the JSON schemas that `cargo xtask gen` turns into TypeScript.
//!
//! `--out <DIR>` receives `schemas.json` (the `$defs` of every `/api/v2` shape, draft 2020-12) and `openapi.json`
//! (OpenAPI 3.1 of the typed routes), and `config.json` (the reference of `kordlet.toml`, `crate::config::reference`). Both are written with sorted keys and a final newline, so a second run with the
//! same binary writes the same bytes and `gen --check` can compare them.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Arg, ArgMatches, Command};
use serde_json::Value;

/// The `schema-dump` command.
pub fn command() -> Command {
    Command::new("schema-dump")
        .about("Write the JSON schemas of the API and the events")
        .arg(
            Arg::new("out")
                .long("out")
                .value_name("DIR")
                .required(true)
                .help("Directory to write into"),
        )
}

/// A value with every object's keys sorted.
fn sorted(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), sorted(&map[k]))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// The documents and their file names.
pub fn documents() -> Vec<(&'static str, Value)> {
    vec![
        ("schemas.json", sorted(&kordlet_types::api::common::schemas())),
        ("openapi.json", sorted(&kordlet_api::v2::cards::openapi())),
        ("config.json", sorted(&crate::config::reference())),
    ]
}

/// Runs the `schema-dump` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let out = PathBuf::from(matches.get_one::<String>("out").map_or(".", String::as_str));
    if let Err(e) = std::fs::create_dir_all(&out) {
        eprintln!("kordlet schema-dump: cannot create {}: {e}", out.display());
        return ExitCode::FAILURE;
    }
    for (name, doc) in documents() {
        let mut text = serde_json::to_string_pretty(&doc).unwrap_or_default();
        text.push('\n');
        if let Err(e) = std::fs::write(out.join(name), text) {
            eprintln!("kordlet schema-dump: cannot write {name}: {e}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_documents_are_stable_and_the_openapi_refs_resolve() {
        let a = documents();
        let b = documents();
        assert_eq!(a, b, "the same binary writes the same bytes");
        let openapi = &a[1].1;
        let schemas = openapi["components"]["schemas"].as_object().unwrap();
        let text = openapi.to_string();
        for part in text.split("#/components/schemas/").skip(1) {
            let name: String = part.chars().take_while(|c| *c != '"').collect();
            assert!(schemas.contains_key(&name), "{name} resolves");
        }
        assert!(!text.contains("#/$defs/"), "every ref points into components");
    }
}
