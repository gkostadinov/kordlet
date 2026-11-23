//! The `kordlet` binary: roles, launcher, service install, admin, owner commands, hub and MCP entry points.
//!
//! This file holds the complete command tree. Each command is built by its owning module's `command()` and
//! dispatched to that module's `run`; a package fills its module and may add flags inside its own `command()`.

use std::process::ExitCode;

use clap::{ArgMatches, Command};

/// The allocator of every role. The controller's v1 mirror build reads the whole journal into memory; with musl's own
/// allocator (the static Linux builds) a live controller kept most of what each build freed and grew from 1.8 GB to
/// over 6 GB in 11 hours, while with mimalloc the same controller stayed near 250 MB.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod admin;
mod config;
mod controller;
mod doctor;
mod eval_role;
mod fx;
mod hub;
mod launcher;
mod mcp_stdio;
mod owner;
mod sandbox_exec;
mod schema_dump;
mod sentinel;
mod service;
mod sidecar;
mod worker;

/// A command's entry point.
type Runner = fn(&ArgMatches) -> ExitCode;

/// Every top-level command with its entry point.
fn commands() -> Vec<(Command, Runner)> {
    vec![
        (controller::command(), controller::run),
        (worker::command(), worker::run),
        (fx::command(), fx::run),
        (eval_role::command(), eval_role::run),
        (sentinel::command(), sentinel::run),
        (launcher::slots::command(), launcher::slots::run),
        (launcher::selfcheck::command(), launcher::selfcheck::run),
        (sandbox_exec::command(), sandbox_exec::run),
        (schema_dump::command(), schema_dump::run),
        (hub::command(), hub::run),
        (mcp_stdio::command(), mcp_stdio::run),
        (service::switch::command(), service::switch::run),
        (doctor::command(), doctor::run),
        (owner::status::command(), owner::status::run),
        (owner::status::stops_command(), owner::status::run_stops),
        (owner::ask::command(), owner::ask::run),
        (owner::tail::command(), owner::tail::run),
        (owner::steer::command(), owner::steer::run),
        (owner::approve::command(), owner::approve::run),
        (owner::card::command(), owner::card::run),
        (owner::landing::command(), owner::landing::run),
        (owner::quota::command(), owner::quota::run),
        (owner::time::command(), owner::time::run),
        (owner::kit::command(), owner::kit::run),
        (owner::campaign::command(), owner::campaign::run),
        (owner::memory::command(), owner::memory::run),
        (owner::memory::import_command(), owner::memory::import_run),
        (owner::memory::export_command(), owner::memory::export_run),
    ]
}

/// Every `admin` verb with its entry point.
fn admin_commands() -> Vec<(Command, Runner)> {
    vec![
        (admin::import::command(), admin::import::run),
        (admin::rebuild::command(), admin::rebuild::run),
        (admin::backup::command(), admin::backup::run),
        (admin::flip::command(), admin::flip::run),
        (admin::handback::command(), admin::handback::run),
        (admin::handback::compat_command(), admin::handback::compat_run),
        (admin::replay::command(), admin::replay::run),
        (admin::pause::command(), admin::pause::run),
        (admin::pause::resume_command(), admin::pause::resume_run),
        (admin::pause::hub_reopen_command(), admin::pause::hub_reopen_run),
        (admin::preflight::command(), admin::preflight::cli),
        (admin::redact::command(), admin::redact::run),
        (admin::sign::command(), admin::sign::run),
        (admin::sign::custody_command(), admin::sign::custody_run),
        (admin::handover::command(), admin::handover::run),
    ]
}

/// The complete clap tree.
fn cli() -> Command {
    let mut admin = Command::new("admin")
        .about("Administer a controller: import, backup, flip, pause and sign")
        .subcommand_required(true)
        .arg_required_else_help(true);
    for (command, _) in admin_commands() {
        admin = admin.subcommand(command);
    }
    let mut root = Command::new("kordlet")
        .about("Orchestrates human-authorized work across machines, agents and providers")
        .version(env!("CARGO_PKG_VERSION"))
        .subcommand_required(true)
        .arg_required_else_help(true);
    for (command, _) in commands() {
        root = root.subcommand(command);
    }
    root.subcommand(admin)
}

/// Finds the entry point of a command by name.
fn runner(table: Vec<(Command, Runner)>, name: &str) -> Option<Runner> {
    table
        .into_iter()
        .find(|(command, _)| command.get_name() == name)
        .map(|(_, run)| run)
}

/// Runs the command that the arguments name.
fn dispatch(matches: &ArgMatches) -> ExitCode {
    let Some((name, sub)) = matches.subcommand() else {
        return ExitCode::from(2);
    };
    if name == "admin" {
        let Some((verb, args)) = sub.subcommand() else {
            return ExitCode::from(2);
        };
        return match runner(admin_commands(), verb) {
            Some(run) => run(args),
            None => ExitCode::from(2),
        };
    }
    match runner(commands(), name) {
        Some(run) => run(sub),
        None => ExitCode::from(2),
    }
}

fn main() -> ExitCode {
    dispatch(&cli().get_matches())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_tree_is_valid() {
        cli().debug_assert();
    }

    #[test]
    fn every_command_name_is_unique() {
        let mut names: Vec<String> = commands()
            .iter()
            .map(|(command, _)| command.get_name().to_string())
            .collect();
        names.push("admin".to_string());
        let count = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), count);
    }

    #[test]
    fn the_commands_the_plan_names_exist() {
        let root = cli();
        for name in [
            "controller",
            "worker",
            "fx",
            "eval",
            "sentinel",
            "run-current",
            "sandbox-exec",
            "schema-dump",
            "hub",
            "mcp",
            "service",
            "admin",
            "doctor",
            "status",
            "ask",
            "tail",
            "steer",
            "approve",
            "card",
            "landing",
            "quota",
            "time",
            "memory",
            "kit",
            "campaign",
            "import",
            "export",
            "stops",
            "self-check",
        ] {
            assert!(root.find_subcommand(name).is_some(), "missing command {name}");
        }
        let admin = root.find_subcommand("admin").expect("admin");
        for verb in [
            "import-v1",
            "rebuild",
            "backup",
            "flip",
            "handback",
            "compat",
            "replay",
            "pause",
            "resume",
            "preflight",
            "redact-event",
            "sign-release",
            "custody",
            "handover",
        ] {
            assert!(admin.find_subcommand(verb).is_some(), "missing admin verb {verb}");
        }
    }

    #[test]
    fn a_command_without_a_body_fails_instead_of_pretending() {
        let matches = cli().get_matches_from(["kordlet", "doctor"]);
        assert_eq!(dispatch(&matches), ExitCode::FAILURE);
    }
}
