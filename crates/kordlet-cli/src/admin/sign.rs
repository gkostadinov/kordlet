//! `kordlet admin sign-release`: publishes a staging release, or asks the controller to sign a fleet release.
//!
//! - `--channel staging --staging-key <file>`: signs the manifest here with the staging key (a 0600 file holding a
//!   64-hex seed) and publishes it with its binaries through the controller's admin socket. Only the staging
//!   controller and the canary worker trust that key. `--public-key` prints the key's public half to pin.
//! - `--channel fleet` (the default): sends the unsigned manifest, the build and rebuild attestations and the binaries'
//!   paths to the controller, which signs in custody or refuses (`kordlet_controller::release::sign_fleet`). No fleet
//!   key is ever read here.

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
    let answer: Value = super::pause::call(&target.run_dir, &request)?;
    println!("{}", serde_json::to_string_pretty(&answer)?);
    Ok(())
}

/// Runs the `sign-release` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    config::finish("sign-release", sign_release(matches))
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
}
