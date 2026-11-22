//! `kordlet admin sign-release`: publishes a staging release, or asks the controller to sign a fleet release.
//!
//! - `--channel staging --staging-key <file>`: signs the manifest here with the staging key (a 0600 file holding a
//!   64-hex seed) and publishes it with its binaries through the controller's admin socket. Only the staging
//!   controller and the canary worker trust that key. `--public-key` prints the key's public half to pin.
//! - `--channel fleet` (the default): sends the unsigned manifest, the build and rebuild attestations and the binaries'
//!   paths to the controller, which signs in custody or refuses (`kordlet_controller::release::sign_fleet`). No fleet
//!   key is ever read here. Without an accepted `release_sign` approval the controller asks the owner for one and
//!   refuses; once the owner accepted it with a passkey, the same command signs (within 15 minutes).
//!
//! `kordlet admin custody` makes and shows the controller's signing keys, which live in its custody process (`fx`):
//! `fleet-key init` and `permit-key init` make a key there (refused unless custody isolation is `isolated`, and when
//! the key exists already), `fleet-key show`, `permit-key show` and `status` show what the custody process holds.
//! Each prints a public half and its fingerprint only; no private key passes through this process.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kordlet_controller::release::{Attestation, SignRequest};
use kordlet_secrets::sign::{self, Signer};
use kordlet_types::events::release::{ReleaseManifest, SignedManifest};
use serde_json::{Value, json};

use crate::config::{self, Failure};

/// The `sign-release` command.
pub fn command() -> Command {
    config::target_args(Command::new("sign-release"))
        .about("Publish a staging release, or have the controller sign a fleet release")
        .arg(
            Arg::new("manifest")
                .long("manifest")
                .value_name("PATH")
                .help("The unsigned manifest (JSON)"),
        )
        .arg(
            Arg::new("channel")
                .long("channel")
                .value_name("CHANNEL")
                .value_parser(["staging", "fleet"])
                .default_value("fleet"),
        )
        .arg(
            Arg::new("staging-key")
                .long("staging-key")
                .value_name("FILE")
                .help("The staging key (a private file holding a 64-hex seed)"),
        )
        .arg(
            Arg::new("public-key")
                .long("public-key")
                .action(ArgAction::SetTrue)
                .help("Print the staging key's public half and stop"),
        )
        .arg(
            Arg::new("build")
                .long("build")
                .value_name("PATH")
                .help("The build attestation (fleet)"),
        )
        .arg(
            Arg::new("rebuild")
                .long("rebuild")
                .value_name("PATH")
                .help("The independent rebuild's attestation (fleet)"),
        )
        .arg(
            Arg::new("artifact")
                .long("artifact")
                .value_name("TRIPLE=PATH")
                .action(ArgAction::Append)
                .help("A target's binary"),
        )
}

/// How long a release or custody command waits for the controller: it checks every binary and asks the custody
/// process and the writer in turn.
pub const CALL_WAIT: std::time::Duration = std::time::Duration::from_secs(160);

/// [`super::pause::call`] with [`CALL_WAIT`].
fn call(run_dir: &Path, request: &Value) -> Result<Value, Failure> {
    let endpoint = kordlet_controller::admin_sock::endpoint(run_dir);
    let answer = kordlet_net::ipc::call_within(&endpoint, request, CALL_WAIT).map_err(|e| {
        Failure(format!(
            "the controller did not answer on its admin socket in {} ({e}); is it running with this run directory?",
            run_dir.display()
        ))
    })?;
    if answer.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(answer)
    } else {
        let reason = answer
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the controller refused the request");
        Err(Failure(reason.to_string()))
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path, what: &str) -> Result<T, Failure> {
    let bytes = std::fs::read(path).map_err(|e| Failure(format!("cannot read {}: {}", path.display(), e.kind())))?;
    serde_json::from_slice(&bytes).map_err(|e| Failure(format!("{} is not a {what}: {e}", path.display())))
}

/// The staging signer from its key file, which must not be readable by others.
pub fn staging_signer(path: &Path) -> Result<Signer, Failure> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(path)
            .map_err(|e| Failure(format!("cannot read {}: {}", path.display(), e.kind())))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(Failure(format!("{} must be private (mode 0600)", path.display())));
        }
    }
    let text =
        std::fs::read_to_string(path).map_err(|e| Failure(format!("cannot read {}: {}", path.display(), e.kind())))?;
    let mut seed = [0u8; 32];
    let decoded = hex::decode_to_slice(text.trim(), &mut seed);
    let signer = decoded.map(|()| Signer::from_seed(&seed));
    seed.fill(0);
    signer.map_err(|_| Failure(format!("{} does not hold a 64-hex seed", path.display())))
}

/// Signs a manifest with the staging key.
pub fn sign_staging(manifest: ReleaseManifest, signer: &Signer) -> SignedManifest {
    SignedManifest {
        signature: signer.sign(sign::RELEASE, &manifest.signing_bytes()).to_hex(),
        manifest,
    }
}

fn artifacts(matches: &ArgMatches, cwd: &Path) -> Result<BTreeMap<String, PathBuf>, Failure> {
    let mut out = BTreeMap::new();
    for item in matches.get_many::<String>("artifact").into_iter().flatten() {
        let (triple, path) = item
            .split_once('=')
            .ok_or_else(|| Failure(format!("--artifact {item:?} is not TRIPLE=PATH")))?;
        let path = std::path::absolute(cwd.join(path)).unwrap_or_else(|_| cwd.join(path));
        out.insert(triple.to_string(), path);
    }
    Ok(out)
}

fn sign_release(matches: &ArgMatches) -> Result<(), Failure> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let channel = matches.get_one::<String>("channel").map_or("fleet", String::as_str);
    if matches.get_flag("public-key") {
        let key = matches
            .get_one::<String>("staging-key")
            .ok_or_else(|| Failure("--public-key needs --staging-key".into()))?;
        println!("{}", staging_signer(&cwd.join(key))?.public_key().to_hex());
        return Ok(());
    }
    let manifest: ReleaseManifest = read_json(
        &cwd.join(
            matches
                .get_one::<String>("manifest")
                .ok_or_else(|| Failure("--manifest is required".into()))?,
        ),
        "release manifest",
    )?;
    let artifacts = artifacts(matches, &cwd)?;
    let target = config::target(matches)?;
    let request = if channel == "staging" {
        let key = matches
            .get_one::<String>("staging-key")
            .ok_or_else(|| Failure("a staging release needs --staging-key".into()))?;
        let signed = sign_staging(manifest, &staging_signer(&cwd.join(key))?);
        json!({"op": "publish-release", "channel": "staging", "signed": signed, "artifacts": artifacts})
    } else {
        let attestation = |name: &str| -> Result<Attestation, Failure> {
            let path = matches
                .get_one::<String>(name)
                .ok_or_else(|| Failure(format!("a fleet release needs --{name}")))?;
            read_json(&cwd.join(path), "build attestation")
        };
        let request = SignRequest {
            manifest,
            build: attestation("build")?,
            rebuild: attestation("rebuild")?,
            artifacts,
        };
        json!({"op": "sign-release", "request": request})
    };
    let answer: Value = call(&target.run_dir, &request)?;
    println!("{}", serde_json::to_string_pretty(&answer)?);
    Ok(())
}

/// Runs the `sign-release` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    config::finish("sign-release", sign_release(matches))
}

/// The `custody` command: `fleet-key init|show`, `permit-key init|show`, `status`.
pub fn custody_command() -> Command {
    let key = |name: &'static str, what: &'static str| {
        Command::new(name)
            .about(what)
            .subcommand_required(true)
            .arg_required_else_help(true)
            .subcommand(Command::new("init").about(
                "Make the key inside the custody process (once; refused unless custody isolation is isolated) and \
                 print its public half and fingerprint",
            ))
            .subcommand(Command::new("show").about("Print the key's public half and fingerprint"))
    };
    config::target_args(Command::new("custody"))
        .about("Make and show the signing keys the controller's custody process holds")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(key(
            "fleet-key",
            "The key that signs fleet releases; workers pin its public half ([release] public_key)",
        ))
        .subcommand(key(
            "permit-key",
            "The key that signs permits for effects and fleet releases",
        ))
        .subcommand(Command::new("status").about("Print custody isolation and both keys' public halves"))
}

/// The request a `custody` command line sends, and the key whose answer it prints (`None`: the whole status).
pub fn custody_request(matches: &ArgMatches) -> Result<(Value, Option<&'static str>), Failure> {
    match matches.subcommand() {
        Some(("status", _)) => Ok((json!({"op": "custody-keys"}), None)),
        Some((name @ ("fleet-key" | "permit-key"), sub)) => {
            let key = if name == "fleet-key" { "fleet" } else { "permit" };
            match sub.subcommand_name() {
                Some("init") => Ok((json!({"op": "custody-key-init", "key": key}), Some(key))),
                Some("show") => Ok((json!({"op": "custody-keys"}), Some(key))),
                _ => Err(Failure(format!("custody {name} needs init or show"))),
            }
        }
        _ => Err(Failure("custody needs fleet-key, permit-key or status".into())),
    }
}

/// What a `custody` command prints of the controller's answer: for one key its public half and fingerprint (or that
/// none is held), else the status. Nothing else of the answer is printed.
pub fn custody_output(answer: &Value, key: Option<&str>) -> Value {
    let pick = |k: &Value| json!({"public_key": k.get("public_key"), "fingerprint": k.get("fingerprint")});
    match key {
        Some(key) if answer.get("public_key").is_some() => json!({"key": key, "public_key": answer["public_key"],
            "fingerprint": answer["fingerprint"]}),
        Some(key) => match answer.get(key) {
            Some(k) if !k.is_null() => {
                let mut out = pick(k);
                out["key"] = json!(key);
                out
            }
            _ => json!({"key": key, "held": false}),
        },
        None => {
            let held = |name: &str| match answer.get(name) {
                Some(k) if !k.is_null() => pick(k),
                _ => Value::Null,
            };
            json!({"custody_isolation": answer.get("custody_isolation"), "fx_epoch": answer.get("epoch"),
                "controller_epoch": answer.get("controller_epoch"), "fleet": held("fleet"), "permit": held("permit")})
        }
    }
}

fn custody(matches: &ArgMatches) -> Result<(), Failure> {
    let (request, key) = custody_request(matches)?;
    let target = config::target(matches)?;
    let answer = call(&target.run_dir, &request)?;
    println!("{}", serde_json::to_string_pretty(&custody_output(&answer, key))?);
    Ok(())
}

/// Runs the `custody` command.
pub fn custody_run(matches: &ArgMatches) -> ExitCode {
    config::finish("custody", custody(matches))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_staging_key_must_be_private_and_signs_what_the_updater_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("staging.key");
        std::fs::write(&path, "07".repeat(32)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(staging_signer(&path).is_err());
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let signer = staging_signer(&path).unwrap();
        let manifest: ReleaseManifest = serde_json::from_value(json!({"version": "2.1.0", "sequence": 1,
            "targets": {}, "min_launcher": "2.0.0", "protocols": [1]}))
        .unwrap();
        let signed = sign_staging(manifest, &signer);
        assert!(kordlet_worker::update::verify(&signed, &signer.public_key()));
        assert!(!kordlet_worker::update::verify(
            &signed,
            &Signer::from_seed(&[8; 32]).public_key()
        ));
    }

    fn custody_matches(args: &[&str]) -> ArgMatches {
        let mut argv = vec!["custody", "--data-dir", "/var/kordlet"];
        argv.extend_from_slice(args);
        custody_command().try_get_matches_from(argv).unwrap()
    }

    // Each custody command line sends one admin op; `init` makes the named key, `show` and `status` only read.
    #[test]
    fn the_custody_commands_send_one_op_each() {
        let ops = |args: &[&str]| custody_request(&custody_matches(args)).unwrap();
        assert_eq!(
            ops(&["fleet-key", "init"]),
            (json!({"op": "custody-key-init", "key": "fleet"}), Some("fleet"))
        );
        assert_eq!(
            ops(&["permit-key", "init"]),
            (json!({"op": "custody-key-init", "key": "permit"}), Some("permit"))
        );
        assert_eq!(
            ops(&["fleet-key", "show"]),
            (json!({"op": "custody-keys"}), Some("fleet"))
        );
        assert_eq!(ops(&["status"]), (json!({"op": "custody-keys"}), None));
        assert!(
            custody_command()
                .try_get_matches_from(["custody", "fleet-key"])
                .is_err()
        );
        assert!(
            custody_command()
                .try_get_matches_from(["custody", "staging-key", "init"])
                .is_err()
        );
    }

    // What a custody command prints is a public half and its fingerprint, or that no key is held: nothing else the
    // controller answered.
    #[test]
    fn a_custody_command_prints_public_halves_only() {
        let key = json!({"public_key": "aa".repeat(32), "fingerprint": "bb".repeat(16)});
        let made = json!({"ok": true, "key": "fleet", "public_key": key["public_key"], "fingerprint": key["fingerprint"],
            "extra": "not printed"});
        assert_eq!(
            custody_output(&made, Some("fleet")),
            json!({"key": "fleet", "public_key": key["public_key"], "fingerprint": key["fingerprint"]})
        );
        let status = json!({"ok": true, "custody_isolation": "isolated", "epoch": 2, "controller_epoch": 2,
            "fleet": key, "permit": null});
        assert_eq!(
            custody_output(&status, Some("fleet")),
            json!({"key": "fleet", "public_key": key["public_key"], "fingerprint": key["fingerprint"]})
        );
        assert_eq!(
            custody_output(&status, Some("permit")),
            json!({"key": "permit", "held": false})
        );
        let all = custody_output(&status, None);
        assert_eq!(all["custody_isolation"], "isolated");
        assert_eq!(all["fleet"], key);
        assert!(all["permit"].is_null());
    }
}
