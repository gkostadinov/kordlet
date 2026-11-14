//! P11-04: multi-user seams. Beside the owner, a second principal with a narrower scope (a brain token limited to
//! some projects) is identified as itself, sees only its projects, and never an owner-only field.

mod p1_15_support;

use std::sync::Arc;

use http::HeaderMap;
use kordlet_api::auth::identity::{Auth, BrainToken, Role, Tokens};
use kordlet_secrets::Secret;
use p1_15_support::{ADMIN, BRAIN, ManualClock, open_journal, settings};

const OTHER: &str = "second-brain-token-for-api-tests-0123456789";

fn bearer(token: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("authorization", format!("Bearer {token}").parse().unwrap());
    h
}

#[tokio::test]
async fn a_narrower_principal_is_itself_and_sees_only_its_projects() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::new();
    let journal = open_journal(dir.path(), clock.clone());
    let tokens = Tokens {
        admin: Some(Secret::from_string(ADMIN.into())),
        workers: vec![],
        brains: vec![
            BrainToken {
                name: "planner".into(),
                token: Secret::from_string(BRAIN.into()),
                scopes: vec!["runs:read".into()],
                projects: vec!["demo".into()],
            },
            BrainToken {
                name: "reviewer".into(),
                token: Secret::from_string(OTHER.into()),
                scopes: vec!["runs:read".into()],
                projects: vec!["other".into()],
            },
        ],
    };
    let auth = Auth::new(
        journal.clone(),
        Arc::clone(&clock) as Arc<dyn kordlet_types::Clock>,
        settings(p1_15_support::RP_ID, p1_15_support::ORIGIN),
        tokens,
        vec!["127.0.0.1".parse().unwrap()],
    );
    let owner = auth.identify(&bearer(ADMIN)).await.unwrap();
    assert_eq!(owner.role, Role::Admin);
    let planner = auth.identify(&bearer(BRAIN)).await.unwrap();
    assert_eq!((planner.role, planner.name.as_deref()), (Role::Brain, Some("planner")));
    let reviewer = auth.identify(&bearer(OTHER)).await.unwrap();
    assert_eq!(reviewer.name.as_deref(), Some("reviewer"));
    let projects = |name: &str| auth.brain(name).map(|(_, p)| p.to_vec()).unwrap_or_default();
    assert_eq!(projects("planner"), vec!["demo".to_string()], "only its own projects");
    assert_eq!(projects("reviewer"), vec!["other".to_string()]);
    assert!(projects("nobody").is_empty());
    assert!(
        auth.identify(&bearer("not-a-token-0123456789abcdef0123456789"))
            .await
            .is_err()
    );
    // Owner-only fields: a hub message's body and a session's details go to the owner, never to a brain.
    let status = kordlet_types::api::hub::HubStatus {
        snapshot: Some(kordlet_types::api::hub::HubSnapshot {
            messages: vec![kordlet_types::api::hub::HubMessage {
                id: "m1".into(),
                at: None,
                sender: "a".into(),
                recipient: "all".into(),
                topic: "general".into(),
                task: None,
                text: Some("private".into()),
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let as_brain =
        kordlet_api::v2::hub::listing(&status, "messages", kordlet_api::v2::hub::is_owner(&planner)).unwrap();
    assert!(as_brain["items"][0]["text"].is_null());
    let as_owner = kordlet_api::v2::hub::listing(&status, "messages", kordlet_api::v2::hub::is_owner(&owner)).unwrap();
    assert_eq!(as_owner["items"][0]["text"], "private");
}
