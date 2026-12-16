//! The v1 board, project and brainstorm routes over HTTP against a real controller: query validation, brain scope
//! and project filtering, cards through Trash and back, project setup and its owner-only refusals, and
//! brainstorm drafts as a brain sees them (`tests/test_brainstorm_api_security.py` at the wire).

#[path = "p1_16_support/mod.rs"]
mod support;

use axum::http::{Method, StatusCode};
use kordlet_domain::entities::{brainstorm::Brainstorm, worker::Worker};
use serde_json::json;
use support::*;

fn draft(id: &str, project: &str) -> kordlet_types::EntityDoc {
    doc::<Brainstorm>(
        json!({"id": id, "project": project, "title": "Plan it", "brain_harness": "codex",
        "status": "drafting", "revision": 1, "messages": [], "questions": [], "answers": {}, "plan": null,
        "autopilot": false, "created_at": "2027-01-15T07:00:00+00:00", "updated_at": "2027-01-15T07:00:00+00:00"}),
    )
}

fn seed() -> Vec<kordlet_types::EntityDoc> {
    vec![
        demo_project(),
        doc::<Worker>(
            json!({"id": "worker-1", "machine": "host-a", "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 1, "registered_at": "2027-01-15T06:00:00+00:00"}),
        ),
        draft("brainstorm-1", "demo"),
    ]
}

fn ids(value: &serde_json::Value, key: &str) -> Vec<String> {
    value[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_string())
        .collect()
}

mod api {
    mod board {
        use super::super::*;

        #[tokio::test]
        async fn board_queries_are_validated_and_gated_like_v1() {
            let server = Server::start(seed()).await;
            for path in [
                "/api/v1/board",
                "/api/v1/trash",
                "/api/v1/brainstorms",
                "/api/v1/projects",
            ] {
                assert_eq!(
                    error_of(&server.get(path, WORKER_1).await),
                    "Controller credential required",
                    "{path}"
                );
            }
            for (path, text) in [
                ("/api/v1/board?other=1", "Invalid board query"),
                ("/api/v1/board?project=a&project=b", "Invalid board query"),
                ("/api/v1/board?history=2", "History visibility must be 0 or 1"),
                ("/api/v1/board?limit=0", "Board page limit must be 1–100"),
                ("/api/v1/board?project=nope", "Project is not enrolled"),
                ("/api/v1/trash?other=1", "Invalid Trash query"),
                ("/api/v1/brainstorms?other=1", "Invalid brainstorm query"),
            ] {
                let r = server.get(path, ADMIN).await;
                assert_eq!(
                    (r.status, error_of(&r).as_str()),
                    (StatusCode::BAD_REQUEST, text),
                    "{path}"
                );
            }
            let board = server.get("/api/v1/board", ADMIN).await;
            assert_eq!(board.status, StatusCode::OK, "{}", text(&board));
            let value = json_of(&board);
            assert_eq!(ids(&value, "brainstorms"), ["brainstorm-1"]);
            assert_eq!(
                value["lanes"],
                json!(["backlog", "plan", "implement", "test", "review", "done"])
            );
            // A brain needs runs:read for the project it names, and sees its drafts without the owner's actions.
            assert_eq!(
                error_of(&server.get("/api/v1/board?project=other", BRAIN).await),
                "Project is outside brain credential scope"
            );
            let scoped = json_of(&server.get("/api/v1/board", BRAIN).await);
            assert_eq!(scoped["brainstorms"][0]["can_commit"], false);
            assert_eq!(scoped["brainstorms"][0]["commit_requires_owner"], true);
            server.stop().await;
        }

        #[tokio::test]
        async fn a_card_goes_to_trash_and_back_and_a_brain_sees_it_without_owner_actions() {
            let server = Server::start(seed()).await;
            let created = server
                .post(
                    "/api/v1/cards",
                    json!({"project": "demo", "description": "Add a page", "title": "Add a page", "lane": "backlog",
                "autopilot": false}),
                    ADMIN,
                )
                .await;
            assert_eq!(created.status, StatusCode::OK, "{}", text(&created));
            let card = json_of(&created);
            let id = card["id"].as_str().unwrap().to_string();
            assert_eq!(
                (card["lane"].as_str(), card["project"].as_str()),
                (Some("backlog"), Some("demo"))
            );

            let board = json_of(&server.get("/api/v1/board", ADMIN).await);
            assert_eq!(ids(&board, "cards"), std::slice::from_ref(&id));
            assert_eq!(board["total"], 1);
            let brain_card = json_of(&server.get(&format!("/api/v1/cards/{id}"), BRAIN).await);
            assert_eq!(
                (brain_card["can_delete"].clone(), brain_card["can_restore"].clone()),
                (json!(false), json!(false))
            );
            assert_eq!(
                server.get("/api/v1/cards/card-nope", ADMIN).await.status,
                StatusCode::NOT_FOUND
            );

            let renamed = server
                .post(&format!("/api/v1/cards/{id}"), json!({"title": "Add two pages"}), ADMIN)
                .await;
            assert_eq!(renamed.status, StatusCode::OK, "{}", text(&renamed));
            assert_eq!(json_of(&renamed)["title"], "Add two pages");

            // Deleting is the owner's explicit action; the role is checked before the body is read.
            let refused = server
                .post(&format!("/api/v1/cards/{id}/delete"), json!({}), BRAIN)
                .await;
            assert_eq!(
                error_of(&refused),
                "Task deletion and restoration require an explicit owner action"
            );
            let deleted = server
                .post(
                    &format!("/api/v1/cards/{id}/delete"),
                    json!({"idempotency_key": "del-1"}),
                    ADMIN,
                )
                .await;
            assert_eq!(deleted.status, StatusCode::OK, "{}", text(&deleted));
            assert_eq!(
                ids(&json_of(&server.get("/api/v1/board", ADMIN).await), "cards"),
                Vec::<String>::new()
            );
            let trash = json_of(&server.get("/api/v1/trash", ADMIN).await);
            assert_eq!(
                (ids(&trash, "cards"), trash["total"].clone()),
                (vec![id.clone()], json!(1))
            );
            assert_eq!(trash["cards"][0]["status"], "deleted");
            assert_eq!(
                json_of(&server.get("/api/v1/trash", BRAIN).await)["cards"][0]["can_restore"],
                false
            );
            let restored = server
                .post(
                    &format!("/api/v1/cards/{id}/restore"),
                    json!({"idempotency_key": "res-1"}),
                    ADMIN,
                )
                .await;
            assert_eq!(restored.status, StatusCode::OK, "{}", text(&restored));
            assert_eq!(
                ids(&json_of(&server.get("/api/v1/trash", ADMIN).await), "cards"),
                Vec::<String>::new()
            );
            server.stop().await;
        }

        #[tokio::test]
        async fn the_owner_starts_a_card_without_waiting_for_a_cancelled_earlier_one() {
            use kordlet_domain::entities::{card::Card, run::Run};
            let mut docs = seed();
            docs.push(doc::<Run>(
                json!({"id": "run-early", "project": "demo", "status": "cancelled", "card_id": "card-early",
                "cycle": 0, "summary": "Cancelled by the operator"}),
            ));
            docs.push(doc::<Card>(
                json!({"id": "card-early", "project": "demo", "title": "Attach files", "description": "Attach files",
                "lane": "implement", "run_id": "run-early", "autopilot": false, "revision": 1,
                "created_at": "2027-01-15T06:00:00+00:00", "updated_at": "2027-01-15T06:00:00+00:00"}),
            ));
            docs.push(doc::<Card>(
                json!({"id": "card-later", "project": "demo", "title": "Show the files", "description": "Show the files",
                "lane": "backlog", "run_id": null, "autopilot": false, "revision": 1, "depends_on_cards": ["card-early"],
                "created_at": "2027-01-15T06:00:01+00:00", "updated_at": "2027-01-15T06:00:01+00:00"}),
            ));
            let server = Server::start(docs).await;
            let waiting = json_of(&server.get("/api/v1/cards/card-later", ADMIN).await);
            assert_eq!(waiting["status"], "waiting_dependencies");
            assert_eq!(
                waiting["dependency_blocked_reason"],
                "The task this waits for was cancelled: Attach files"
            );
            let action = &waiting["attention"]["actions"][0];
            assert_eq!(waiting["attention"]["title"], "An earlier task was cancelled");
            assert_eq!(
                (action["path"].as_str(), action["body"].clone()),
                (
                    Some("/api/v1/cards/card-later/start-without-waiting"),
                    json!({"prerequisite": "card-early"})
                )
            );
            let path = "/api/v1/cards/card-later/start-without-waiting";
            let refused = server.post(path, json!({"prerequisite": "card-early"}), BRAIN).await;
            assert_eq!(
                error_of(&refused),
                "Starting a task without waiting for an earlier one requires an explicit owner action"
            );
            let unknown = server
                .post(
                    "/api/v1/cards/card-nope/start-without-waiting",
                    json!({"prerequisite": "card-early"}),
                    ADMIN,
                )
                .await;
            assert_eq!(unknown.status, StatusCode::NOT_FOUND);
            let started = server
                .post(
                    path,
                    json!({"prerequisite": "card-early", "idempotency_key": "skip-1"}),
                    ADMIN,
                )
                .await;
            assert_eq!(started.status, StatusCode::OK, "{}", text(&started));
            let card = json_of(&started);
            assert_eq!(card["depends_on_cards"], json!([]));
            assert_eq!(card["dropped_prerequisites"][0]["because"], "cancelled");
            assert_eq!(card["status"], "planning", "its autopilot is off, so it starts now");
            server.stop().await;
        }

        #[tokio::test]
        async fn a_brain_writes_cards_only_inside_its_scope() {
            let server = Server::start(seed()).await;
            let none = server.post("/api/v1/cards", json!({"description": "x"}), BRAIN).await;
            assert_eq!(error_of(&none), "Brain requests require an explicit project");
            let outside = server
                .post("/api/v1/cards", json!({"project": "other", "description": "x"}), BRAIN)
                .await;
            assert_eq!(error_of(&outside), "Project is outside brain credential scope");
            let lacking = server
                .post("/api/v1/cards", json!({"project": "demo", "description": "x"}), BRAIN_B)
                .await;
            assert_eq!(error_of(&lacking), "Brain credential lacks scope: runs:create");
            let created = server
                .post(
                    "/api/v1/cards",
                    json!({"project": "demo", "description": "From a brain"}),
                    BRAIN,
                )
                .await;
            assert_eq!(created.status, StatusCode::OK, "{}", text(&created));
            let card = json_of(&created);
            assert_eq!(card["created_by"], "brain:brain-a");
            assert_eq!(card["terminal_permissions"], json!({"merge": false, "deploy": false}));
            // Finishing a card on its own needs the merge scope the brain does not hold.
            let id = card["id"].as_str().unwrap();
            let done = server
                .post(&format!("/api/v1/cards/{id}/move"), json!({"lane": "done"}), BRAIN)
                .await;
            assert_eq!(error_of(&done), "Brain credential lacks scope: cards:merge");
            server.stop().await;
        }
    }

    mod projects {
        use super::super::*;

        #[tokio::test]
        async fn project_setup_is_the_owners_and_a_brain_reads_its_own_projects() {
            let server = Server::start(seed()).await;
            assert_eq!(
                ids(&json_of(&server.get("/api/v1/projects", ADMIN).await), "projects"),
                ["demo"]
            );
            assert_eq!(
                ids(&json_of(&server.get("/api/v1/projects", BRAIN).await), "projects"),
                ["demo"]
            );
            assert_eq!(
                ids(
                    &json_of(&server.get("/api/v1/projects?archived=1", ADMIN).await),
                    "projects"
                ),
                Vec::<String>::new()
            );
            // Setup, preview, import, archive and directories are the owner's, each with v1's own text.
            for (path, text) in [
                ("/api/v1/projects", "Project setup requires owner access"),
                ("/api/v1/projects/preview", "Project setup requires owner access"),
                ("/api/v1/projects/import", "Project setup requires owner access"),
                ("/api/v1/projects/demo", "Project setup requires owner access"),
                (
                    "/api/v1/projects/demo/delete",
                    "Only the owner may delete or restore a project",
                ),
                (
                    "/api/v1/projects/demo/restore",
                    "Only the owner may delete or restore a project",
                ),
                (
                    "/api/v1/projects/demo/directories",
                    "Directory mappings require owner access",
                ),
            ] {
                assert_eq!(error_of(&server.post(path, json!({}), BRAIN).await), text, "{path}");
            }
            assert_eq!(
                error_of(&server.get("/api/v1/projects/demo/directories", WORKER_1).await),
                "Directory mappings require owner access"
            );
            // With no forge reader the preview is v1's "no command" answer, and a client cannot supply its own.
            let preview = server
                .post(
                    "/api/v1/projects/preview",
                    json!({"github_repo": "acme/demo", "github_preview": {"available": true}}),
                    ADMIN,
                )
                .await;
            assert_eq!(preview.status, StatusCode::OK, "{}", text(&preview));
            assert_eq!(json_of(&preview)["available"], false);
            let bad = server
                .post(
                    "/api/v1/projects/preview",
                    json!({"github_repo": "acme/demo", "x": 1}),
                    ADMIN,
                )
                .await;
            assert_eq!(error_of(&bad), "Preview accepts only github_repo");
            // History directories: the project must exist, the body must name machine and path only.
            let none = server.get("/api/v1/projects/demo/directories", ADMIN).await;
            assert_eq!(text(&none), r#"{"bindings": []}"#);
            assert_eq!(
                error_of(&server.get("/api/v1/projects/nope/directories", ADMIN).await),
                "Project is not enrolled"
            );
            let odd = server
                .post("/api/v1/projects/demo/directories", json!({"machine": "host-a"}), ADMIN)
                .await;
            assert_eq!(error_of(&odd), "Directory mapping accepts machine and path only");
            // Branches are never invented: without a fresh worker observation the answer says so.
            let branches = json_of(&server.get("/api/v1/projects/demo/branches", BRAIN).await);
            assert_eq!(branches["available"], false);
            assert_eq!(
                error_of(&server.get("/api/v1/projects/other/branches", BRAIN).await),
                "Project is outside brain credential scope"
            );
            // Archive and restore are the owner's explicit actions.
            let archived = server.post("/api/v1/projects/demo/delete", json!({}), ADMIN).await;
            assert_eq!(archived.status, StatusCode::OK, "{}", text(&archived));
            assert_eq!(
                ids(
                    &json_of(&server.get("/api/v1/projects?archived=1", ADMIN).await),
                    "projects"
                ),
                ["demo"]
            );
            assert_eq!(
                ids(&json_of(&server.get("/api/v1/projects", ADMIN).await), "projects"),
                Vec::<String>::new()
            );
            let back = server.post("/api/v1/projects/demo/restore", json!({}), ADMIN).await;
            assert_eq!(back.status, StatusCode::OK, "{}", text(&back));
            assert_eq!(
                ids(&json_of(&server.get("/api/v1/projects", ADMIN).await), "projects"),
                ["demo"]
            );
            server.stop().await;
        }
    }

    mod brainstorms {
        use super::super::*;

        #[tokio::test]
        async fn brainstorm_drafts_are_scoped_and_only_the_owner_commits() {
            let server = Server::start(seed()).await;
            let listed = json_of(&server.get("/api/v1/brainstorms", ADMIN).await);
            assert_eq!(ids(&listed, "drafts"), ["brainstorm-1"]);
            assert_eq!(listed["drafts"][0]["lane"], "brainstorm");
            assert_eq!(
                ids(
                    &json_of(&server.get("/api/v1/brainstorms?deleted=1", ADMIN).await),
                    "drafts"
                ),
                Vec::<String>::new()
            );
            let owner_view = json_of(&server.get("/api/v1/brainstorms/brainstorm-1", ADMIN).await);
            let brain_view = json_of(&server.get("/api/v1/brainstorms/brainstorm-1", BRAIN).await);
            assert_eq!(owner_view["id"], brain_view["id"]);
            assert_eq!(
                (
                    brain_view["can_commit"].clone(),
                    brain_view["commit_requires_owner"].clone()
                ),
                (json!(false), json!(true))
            );
            assert_eq!(brain_view["retry"]["available"], false);
            let unknown = server.get("/api/v1/brainstorms/brainstorm-9", ADMIN).await;
            assert_eq!(
                (unknown.status, error_of(&unknown).as_str()),
                (StatusCode::NOT_FOUND, "Not found")
            );
            let invalid = server.get("/api/v1/brainstorms/.bad", ADMIN).await;
            assert_eq!(
                (invalid.status, error_of(&invalid).as_str()),
                (StatusCode::BAD_REQUEST, "Invalid brainstorm id")
            );
            // What a brain may and may not do.
            let none = server.post("/api/v1/brainstorms", json!({"title": "x"}), BRAIN).await;
            assert_eq!(error_of(&none), "Brain requests require an explicit project");
            let auto = server
                .post(
                    "/api/v1/brainstorms",
                    json!({"project": "demo", "autopilot": true}),
                    BRAIN,
                )
                .await;
            assert_eq!(error_of(&auto), "Automatic task settings require owner access");
            let settings = server
                .post("/api/v1/brainstorms/brainstorm-1", json!({"title": "new"}), BRAIN)
                .await;
            assert_eq!(
                error_of(&settings),
                "Brain credentials can edit draft plans; task settings require the owner"
            );
            let lacking = server
                .post(
                    "/api/v1/brainstorms/brainstorm-1/messages",
                    json!({"text": "x"}),
                    BRAIN_B,
                )
                .await;
            assert_eq!(error_of(&lacking), "Brain credential lacks scope: runs:message");
            for (path, text) in [
                ("commit", "Only the owner can explicitly add a brainstorm plan to To do"),
                ("retry", "Only the owner may explicitly retry a failed planning round"),
                ("delete", "Only the owner may delete or restore a brainstorm"),
                ("restore", "Only the owner may delete or restore a brainstorm"),
            ] {
                let refused = server
                    .post(&format!("/api/v1/brainstorms/brainstorm-1/{path}"), json!({}), BRAIN)
                    .await;
                assert_eq!(error_of(&refused), text, "{path}");
            }
            // The owner deletes a draft; it leaves the list and shows in the deleted one.
            let deleted = server
                .post("/api/v1/brainstorms/brainstorm-1/delete", json!({}), ADMIN)
                .await;
            assert_eq!(deleted.status, StatusCode::OK, "{}", text(&deleted));
            assert_eq!(
                ids(&json_of(&server.get("/api/v1/brainstorms", ADMIN).await), "drafts"),
                Vec::<String>::new()
            );
            assert_eq!(
                ids(
                    &json_of(&server.get("/api/v1/brainstorms?deleted=1", ADMIN).await),
                    "drafts"
                ),
                ["brainstorm-1"]
            );
            let outside = server
                .call(
                    Method::GET,
                    "/api/v1/brainstorms?project=other",
                    None,
                    Cred::Bearer(BRAIN),
                )
                .await;
            assert_eq!(error_of(&outside), "Project is outside brain credential scope");
            server.stop().await;
        }

        /// IDEAS-01: a brain may ask for the pull request auto-merge, which waits for the owner; only the owner acts
        /// on an idea, and a draft with no idea has nothing to act on.
        #[tokio::test]
        async fn a_brain_asks_for_auto_merge_and_only_the_owner_acts_on_an_idea() {
            let server = Server::start(seed()).await;
            let asked = server
                .post(
                    "/api/v1/brainstorms/brainstorm-1",
                    json!({"pr_auto_merge": true, "revision": 1, "idempotency_key": "ask"}),
                    BRAIN,
                )
                .await;
            assert_eq!(asked.status, StatusCode::OK, "{}", text(&asked));
            let draft = json_of(&server.get("/api/v1/brainstorms/brainstorm-1", ADMIN).await);
            assert_eq!(draft["pr_auto_merge"], json!(false));
            assert!(draft["pr_auto_merge_pending"]["approval_id"].is_string());
            assert_eq!(draft["idea"], serde_json::Value::Null);
            let refused = server
                .post(
                    "/api/v1/brainstorms/brainstorm-1/idea",
                    json!({"action": "retry"}),
                    BRAIN,
                )
                .await;
            assert_eq!(error_of(&refused), "Only the owner may act on an idea");
            let none = server
                .post(
                    "/api/v1/brainstorms/brainstorm-1/idea",
                    json!({"action": "retry"}),
                    ADMIN,
                )
                .await;
            assert_eq!(
                (none.status, error_of(&none).as_str()),
                (StatusCode::CONFLICT, "This brainstorm has no idea")
            );
            server.stop().await;
        }
    }
}
