//! A fleet release is signed in the controller's custody process end to end: the controller's approvals service asks
//! the owner for a `release_sign` approval, the owner accepts it with a passkey assertion, the domain consumes it into a
//! permit that `fx` signs with its permit key, and `fx` signs the manifest with the fleet key on that permit only. The
//! signature verifies under the fleet key's public half, which is what workers pin; the approval yields one signature.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::sync::Arc;

use kordlet_controller::approvals_svc::{ApprovalsService, FxPermitSigner, fx_call};
use kordlet_controller::release::{self, Attestation, FxCustody, SignRequest};
use kordlet_domain::approval::{AssertionProof, Channel, Principal, t3_challenge};
use kordlet_domain::command::approval::{Cmd, pending};
use kordlet_domain::{Actor, Command, Submission, View as _};
use kordlet_journal::{Journal, OpenOpts};
use kordlet_secrets::custody::CustodyIsolation;
use kordlet_types::events::release::{ReleaseManifest, ReleaseTarget, SignedManifest};
use kordlet_worker::fx::{BrokerHost, FxControl, SealedLeases, SigningKeys, SpentFrames, serve_control};
use serde_json::{Value, json};

fn short_dir() -> tempfile::TempDir {
    // A Unix socket path is short; the system temporary directory may be long.
    tempfile::Builder::new().prefix("kcr").tempdir_in("/tmp").unwrap()
}

fn journal(dir: &std::path::Path) -> Journal {
    let mut o = OpenOpts::new(Arc::new(kordlet_proc::clock::SystemClock));
    o.indexes = kordlet_domain::indexes();
    o.pragmas.fs_check = |_| Ok(kordlet_proc::FsKind::Local);
    o.reserve_bytes = 64 * 1024;
    Journal::open(dir, o).unwrap()
}

/// `fx`'s control service with its signing keys in a custody store under `dir`, serving this test process as the
/// controller; answers its endpoint and the stopper.
fn fx(dir: &std::path::Path, epoch: u64) -> (kordlet_net::ipc::Endpoint, kordlet_net::ipc::Stopper) {
    let grant = kordlet_testkit::sut::test_grant();
    let keys = SigningKeys::new(kordlet_secrets::file::FileStore::new(dir.join("store")), grant, epoch);
    let seal = kordlet_secrets::seal::OpenKey::generate(&mut kordlet_secrets::sign::OsEntropy);
    let control = FxControl::new(
        BrokerHost::new(),
        Box::new(SealedLeases::new(seal)),
        Box::new(|_| None),
        kordlet_proc::tree::current().unwrap(),
        SpentFrames::open(&dir.join("spent")).unwrap(),
    )
    .with_keys(keys);
    kordlet_proc::private_dir(&dir.join("run")).unwrap();
    let endpoint = kordlet_net::ipc::Endpoint::Unix(dir.join("run/fx.sock"));
    let listener = kordlet_net::ipc::bind(&endpoint).unwrap();
    let stopper = listener.stopper();
    let control = Arc::new(control);
    std::thread::spawn(move || serve_control(listener, control));
    (endpoint, stopper)
}

fn request(dir: &std::path::Path) -> SignRequest {
    let binary = dir.join("kordlet");
    std::fs::write(&binary, b"release binary").unwrap();
    let sha = kordlet_types::hash::sha256_hex(b"release binary");
    let triple = "x86_64-unknown-linux-musl".to_string();
    let attest = |builder: &str| Attestation {
        commit: "abc123".into(),
        branch: "main".into(),
        ci_passed: true,
        builder: builder.into(),
        hashes: BTreeMap::from([(triple.clone(), sha.clone())]),
    };
    SignRequest {
        manifest: ReleaseManifest {
            version: "2.1.0".into(),
            sequence: 7,
            targets: BTreeMap::from([(
                triple.clone(),
                ReleaseTarget {
                    sha256: sha.clone(),
                    size: 14,
                },
            )]),
            min_launcher: "2.0.0".into(),
            protocols: vec![1],
        },
        build: attest("builder-a"),
        rebuild: attest("rebuilder-b"),
        artifacts: BTreeMap::from([(triple, binary)]),
    }
}

#[test]
fn a_fleet_release_is_signed_in_fx_once_per_accepted_approval() {
    let dir = short_dir();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let j = journal(&dir.path().join("data"));
    let handle = {
        let _inside = rt.enter();
        kordlet_testkit::sut::start_controller(j.clone(), Arc::new(kordlet_proc::clock::SystemClock))
    };
    let epoch = release::epoch_of(&j);
    let (endpoint, stopper) = fx(dir.path(), epoch);

    // This test host runs agents as its own user: the controller makes no key on it.
    let refused = release::custody_op(
        &j,
        Some(&dir.path().join("run/fx.sock")),
        &json!({"op": "custody-key-init", "key": "fleet"}),
    );
    assert!(refused["error"].as_str().unwrap().contains("Owner action"), "{refused}");

    // On an isolated host the owner's command makes both keys inside fx; only their public halves come back.
    let fleet = fx_call(&endpoint, &json!({"op": "key-init", "key": "fleet"})).unwrap();
    fx_call(&endpoint, &json!({"op": "key-init", "key": "permit"})).unwrap();
    let fleet_key = kordlet_secrets::PublicKey::from_hex(fleet["public_key"].as_str().unwrap()).unwrap();

    let approvals = ApprovalsService::new(
        Box::new(FxPermitSigner {
            endpoint: endpoint.clone(),
            isolation: Box::new(|| CustodyIsolation::Isolated),
        }),
        handle.clone(),
        rt.handle().clone(),
    );
    let custody = FxCustody {
        endpoint: endpoint.clone(),
        isolation: CustodyIsolation::Isolated,
        epoch,
    };
    let req = request(dir.path());
    let now = || j.clock().now();

    // No approval yet: refused, and the owner is asked for one bound to this manifest.
    let first = release::sign_fleet(&j, &req, &custody, &approvals, "admin", now()).unwrap_err();
    assert!(first.to_string().contains("asks the owner"), "{first}");
    let asked = pending(&*handle.live());
    assert_eq!(asked.len(), 1);
    let (id, doc) = (asked[0].id.clone(), asked[0].doc.clone());
    assert_eq!(doc["kind"], release::APPROVAL_KIND);
    assert_eq!(doc["tier"], "T3");
    assert_eq!(doc["payload"], req.manifest.sign_payload());

    // The owner accepts it with a passkey assertion bound to it.
    let payload_sha = doc["payload_sha256"].as_str().unwrap().to_string();
    let nonce = "ceremony-nonce-0001".to_string();
    let decide = Cmd::Decide {
        id: id.clone(),
        accepted: true,
        principal: Principal::Owner(Channel::Web),
        assertion: Some(AssertionProof {
            challenge: t3_challenge(&id, &payload_sha, &nonce),
            nonce,
            started_us: now().0,
        }),
    };
    rt.block_on(handle.submit(Submission::new(Command::Approval(decide), Actor::new("owner"))))
        .unwrap();

    let signed: SignedManifest = release::sign_fleet(&j, &req, &custody, &approvals, "admin", now()).unwrap();
    assert!(
        kordlet_worker::update::verify(&signed, &fleet_key),
        "workers verify it with the pinned key"
    );
    assert_eq!(release::manifest(&j, "fleet").unwrap(), Some(signed));
    let consumed = handle
        .live()
        .entity(kordlet_domain::entities::approval::KIND, &id)
        .unwrap();
    assert_eq!(consumed["status"], Value::from("consumed"));

    // The approval is spent: the same manifest is not signed again without another.
    let again = release::sign_fleet(&j, &req, &custody, &approvals, "admin", now()).unwrap_err();
    assert!(again.to_string().contains("asks the owner"), "{again}");
    stopper.stop();
}
