//! A card's kit in an agent session (`ARCHITECTURE.md` 7.2, P7-01): its skills, subagents and hooks installed for
//! one session through the provider's kit surface (`kordlet_exec::{claude, codex}::surface`), and removed after it.
//!
//! A claimed attempt that runs on a kit above the builtin one carries `kit_hash` and `kit_layers`. [`for_job`] reads
//! the kit's layers from the controller (`GET /api/v2/workers/<id>/kits/<hash>`, served only for this worker's own
//! leased attempt), checks every layer's hash, its manifest's layer and the kit validator, merges them over the
//! builtin kit this binary carries, and checks that the merge is the hash the claim recorded; then it installs the
//! kit into the session's own directory, which the surface refuses inside the worktree. The user's global settings
//! are never read or written. The [`Installed`] value removes what it wrote when it is dropped, so the session's
//! end (or an early return) cleans up. A claim without a kit (the builtin kit alone) installs nothing, so its
//! session is byte-identical to one before kits reached sessions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kordlet_kit::format::{KitFile, KitTree, Layer, Manifest};
use kordlet_kit::{InstallReceipt, KitSurface, ResolvedKit};
use serde_json::Value;

/// The directories of the worker's state that hold one entry per job, session or login, made before a kit is
/// installed (DENY-SCOPE-02): a worker whose state directory lies below a credential directory gets a deny rule for
/// each of them as it is at install time, beside the name patterns that cover what is made in them later.
pub const STATE_DIRS: &[&str] = &[
    crate::execute::modes::CLI_HOMES,
    "kit-sessions",
    "review-inputs",
    "context-inputs",
    "integration-inputs",
    "evidence",
    crate::evidence::SESSION_SPOOL_DIR,
    "projects",
    "receipts",
    "spool",
    "dependency-cache",
    "bundles",
];

/// The most bytes of kit files a worker accepts for one kit (the controller's own bound).
pub const MAX_KIT_BYTES: usize = 4 * 1024 * 1024;
/// The most bytes of the controller's answer for one kit a worker reads before it parses it: a binary file travels as
/// hex, twice its size, so twice [`MAX_KIT_BYTES`], and a mebibyte more for the JSON around the files (names, keys,
/// the escaping of text files).
pub const MAX_KIT_ANSWER_BYTES: usize = 2 * MAX_KIT_BYTES + 1024 * 1024;

/// An authenticated GET of a controller path: its body, `None` for a 404.
pub type Get<'a> = dyn Fn(&str) -> Result<Option<Vec<u8>>, String> + 'a;

/// A kit installed for one session; uninstalled when dropped.
pub struct Installed {
    surface: Box<dyn KitSurface + Send + Sync>,
    /// What the install wrote, and what the driver adds: `flags` to the session's argv, `prompt_addendum` to the
    /// stage prompt, `turn_hooks` to enforce at turn boundaries.
    pub receipt: InstallReceipt,
}

impl std::fmt::Debug for Installed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Installed")
            .field("receipt", &self.receipt)
            .finish_non_exhaustive()
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        self.surface.uninstall(&self.receipt);
    }
}

/// The kit hash a claimed job records, when its kit is above the builtin one.
pub fn job_kit_hash(job: &Value) -> Option<&str> {
    job.get("kit_hash")
        .and_then(Value::as_str)
        .filter(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// The kit of a controller's answer (`{hash, variants: [{layer, variant, files}]}`), checked: every variant's files
/// hash to its name, its manifest names its layer, it passes the kit validator, and the variants merged over this
/// binary's builtin kit hash to `hash`.
pub fn from_answer(hash: &str, answer: &Value) -> Result<ResolvedKit, String> {
    if answer.get("hash").and_then(Value::as_str) != Some(hash) {
        return Err("the controller answered another kit".into());
    }
    let variants = answer
        .get("variants")
        .and_then(Value::as_array)
        .ok_or("the kit answer has no layers")?;
    if variants.is_empty() || variants.len() > 5 {
        return Err("a kit has one to five layers above the builtin kit".into());
    }
    let mut size = 0usize;
    let mut trees: Vec<(Layer, String, KitTree)> = Vec::new();
    for v in variants {
        let layer = v
            .get("layer")
            .and_then(Value::as_str)
            .and_then(Layer::parse)
            .filter(|l| *l != Layer::L0)
            .ok_or("a kit layer is not one above the builtin kit")?;
        let name = v
            .get("variant")
            .and_then(Value::as_str)
            .ok_or("a kit layer names no variant")?;
        let mut tree = KitTree::new();
        for (path, file) in v
            .get("files")
            .and_then(Value::as_object)
            .ok_or("a kit layer has no files")?
        {
            let executable = file.get("executable").and_then(Value::as_bool).unwrap_or(false);
            let bytes = match (
                file.get("text").and_then(Value::as_str),
                file.get("hex").and_then(Value::as_str),
            ) {
                (Some(text), None) => text.as_bytes().to_vec(),
                (None, Some(hex)) => hex::decode(hex).map_err(|_| "a kit file is not hex")?,
                _ => return Err("a kit file is neither text nor hex".into()),
            };
            size += bytes.len();
            if size > MAX_KIT_BYTES {
                return Err("the kit is larger than a worker accepts".into());
            }
            tree.insert(path.clone(), KitFile::new(bytes, executable));
        }
        if kordlet_kit::hash::tree_hash(&tree) != name {
            return Err("a kit layer's files do not hash to its name".into());
        }
        if Manifest::of(&tree).map(|m| m.layer) != Ok(layer) {
            return Err("a kit layer's manifest names another layer".into());
        }
        if kordlet_kit::validate::validate_with(&tree, &kordlet_kit::validate::Policy::default()).is_err() {
            return Err("a kit layer does not pass the kit validator".into());
        }
        trees.push((layer, name.to_string(), tree));
    }
    let builtin = kordlet_kit::load::embedded_tree();
    let builtin_hash = kordlet_kit::hash::tree_hash(&builtin);
    let mut layers: Vec<(Layer, String, &KitTree)> = vec![(Layer::L0, builtin_hash, &builtin)];
    layers.extend(trees.iter().map(|(l, n, t)| (*l, n.clone(), t)));
    let kit = kordlet_kit::layers::merge(&layers);
    if kit.hash != hash {
        return Err("the kit's layers do not merge to the kit the claim recorded".into());
    }
    Ok(kit)
}

/// Installs `kit` for one `harness` session that runs in `worktree`, under `session_dir` (outside the worktree).
///
/// The narrow-only check (`kordlet_kit::policy_check::is_narrowing`, P7-01) runs first, on every kit a session is
/// about to get: a kit whose effective policy is not a subset of the frozen policy without it is refused and nothing
/// is written.
pub fn install(harness: &str, worktree: &Path, session_dir: &Path, kit: &ResolvedKit) -> Result<Installed, String> {
    install_scoped(harness, worktree, session_dir, kit, &Scope::default())
}

/// What one session is granted besides its worktree and session directory, and whether its machine runs in bypass
/// mode: the provider's surface writes no deny rule that covers a granted directory, and none of Kordlet's own on a
/// bypass machine (`kordlet_exec::claude::surface::ClaudeSurface`).
#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub grants: Vec<PathBuf>,
    pub bypass: bool,
}

/// [`install`] for a session granted `scope`.
pub fn install_scoped(
    harness: &str,
    worktree: &Path,
    session_dir: &Path,
    kit: &ResolvedKit,
    scope: &Scope,
) -> Result<Installed, String> {
    kordlet_kit::policy_check::is_narrowing(&kordlet_kit::policy_check::Policy::frozen(), kit)
        .map_err(|w| format!("the kit widens the frozen policy: {w}"))?;
    let surface: Box<dyn KitSurface + Send + Sync> = match harness {
        "claude" => {
            let mut surface = kordlet_exec::claude::surface::ClaudeSurface::new(worktree);
            surface.grants = scope.grants.clone();
            surface.bypass = scope.bypass;
            Box::new(surface)
        }
        "codex" => Box::new(kordlet_exec::codex::surface::CodexSurface::new(worktree)),
        other => return Err(format!("{other} sessions take no kit surface")),
    };
    let mut receipt = surface.install(kit, session_dir);
    if let Some(e) = &receipt.error {
        return Err(format!("the kit could not be installed: {e}"));
    }
    // The always-on text (guardrails, playbook, tool notes) reaches the session through its composed stage prompt,
    // with whatever the provider's surface adds; nothing for a kit without any.
    receipt
        .prompt_addendum
        .push_str(&kordlet_kit::surface::always_on_addendum(kit));
    Ok(Installed { surface, receipt })
}

/// The builtin kit alone, resolved as a kit with no layer above it.
pub fn builtin() -> ResolvedKit {
    let tree = kordlet_kit::load::embedded_tree();
    let hash = kordlet_kit::hash::tree_hash(&tree);
    kordlet_kit::layers::merge(&[(Layer::L0, hash, &tree)])
}

/// The task of a candidate replay's session on `kit`, rendered as a card's implementation step is (the kit's
/// `implement` template, through the same renderer a card's step is rendered by,
/// `kordlet_kit::store::render_implement_task`), with the case's brief as the plan's task.
pub fn replay_task(kit: &ResolvedKit, brief: &str) -> Result<String, String> {
    kordlet_kit::store::render_implement_task(kit, brief)
        .ok_or_else(|| "the kit has no implementation prompt it can render".to_string())
}

/// What a replay's API-loop session (which has no provider surface to install a kit into) is given on `kit`: the
/// rendered task ([`replay_task`]) and the kit's always-on text, as a card's session's composed prompt carries them.
pub fn replay_brief(kit: &ResolvedKit, brief: &str) -> Result<String, String> {
    Ok(format!(
        "{}{}",
        replay_task(kit, brief)?,
        kordlet_kit::surface::always_on_addendum(kit)
    ))
}

/// The session's kit, for an agent session's start: nothing for a job on the builtin kit alone; otherwise the kit the
/// claim recorded, fetched with `get` (an authenticated GET of a controller path answering its body, `None` for 404)
/// and installed. A kit that cannot be fetched, checked or installed is an error: the session does not run on a kit
/// other than the one its prompt was rendered from.
pub fn for_job(
    job: &Value,
    harness: &str,
    worktree: &Path,
    session_dir: &Path,
    worker_id: &str,
    get: &Get<'_>,
) -> Result<Option<Installed>, String> {
    for_job_with(job, harness, worktree, session_dir, worker_id, get, &BTreeMap::new())
}

/// [`for_job`], with the routing table's subagent models of the job's role record ([`job_subagent_models`]) installed
/// beside the kit: one definition per role ([`role_subagent`]) that neither the kit nor the repository defines itself
/// (the kit's own definition and the repository's win; the install never fails over a routing subagent). A job on the
/// builtin kit alone with no models installs nothing, as before; with models it installs only the subagents.
pub fn for_job_with(
    job: &Value,
    harness: &str,
    worktree: &Path,
    session_dir: &Path,
    worker_id: &str,
    get: &Get<'_>,
    models: &BTreeMap<String, String>,
) -> Result<Option<Installed>, String> {
    for_job_scoped(
        job,
        harness,
        worktree,
        session_dir,
        worker_id,
        get,
        models,
        &Scope::default(),
    )
}

/// [`for_job_with`] for a session granted `scope` ([`install_scoped`]).
#[allow(clippy::too_many_arguments)]
pub fn for_job_scoped(
    job: &Value,
    harness: &str,
    worktree: &Path,
    session_dir: &Path,
    worker_id: &str,
    get: &Get<'_>,
    models: &BTreeMap<String, String>,
    scope: &Scope,
) -> Result<Option<Installed>, String> {
    let mut kit = match job_kit_hash(job) {
        Some(hash) => {
            let body = get(&format!("/api/v2/workers/{worker_id}/kits/{hash}"))?
                .ok_or("the controller does not serve this attempt's kit")?;
            let answer: Value = serde_json::from_slice(&body).map_err(|_| "the kit answer is not JSON")?;
            from_answer(hash, &answer)?
        }
        None if models.is_empty() => return Ok(None),
        // The builtin kit's text already reaches the session through its composed prompt: only the subagents are
        // installed, as a kit of nothing else.
        None => kordlet_kit::layers::merge(&[(Layer::L0, String::new(), &KitTree::new())]),
    };
    add_role_subagents(&mut kit, models, harness, worktree);
    install_scoped(harness, worktree, session_dir, &kit, scope).map(Some)
}

/// The key of a routed step's role record (`role_route`) that carries the table's model per subagent role
/// (`kordlet_domain::routing_policy::SUBAGENTS_KEY`).
pub const SUBAGENTS_KEY: &str = "subagents";

/// P5-07: the routing table's model per subagent role that the claimed job's role record carries
/// (`role_route.subagents`), checked: a role is 1 to 40 lower-case letters, digits, `-` or `_`; a model passes the
/// worker's model check; at most 16 roles. Anything else is left out. Empty without `RoleRouting`'s record.
pub fn job_subagent_models(job: &Value) -> BTreeMap<String, String> {
    let Some(map) = job
        .get("role_route")
        .and_then(|r| r.get(SUBAGENTS_KEY))
        .and_then(Value::as_object)
    else {
        return BTreeMap::new();
    };
    map.iter()
        .filter(|(role, _)| {
            (1..=40).contains(&role.len())
                && role
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        })
        .filter_map(|(role, model)| {
            let model = crate::execute::modes::validate_model(model).ok().flatten()?;
            Some((role.clone(), model))
        })
        .take(16)
        .collect()
}

/// The subagent definition of one routing role with the table's model (the text of
/// `kordlet_domain::routing_policy::subagent_files`).
pub fn role_subagent(role: &str, model: &str) -> String {
    format!(
        "---\nname: {role}\ndescription: The {role} role of this card.\nmodel: {model}\n---\nThe {role} role of this card.\n"
    )
}

/// Adds `subagents/<role>.md` to `kit` for every role of `models` that the kit does not define and that the repository
/// in `worktree` does not define for `harness`'s CLI. Returns the roles added.
pub fn add_role_subagents(
    kit: &mut ResolvedKit,
    models: &BTreeMap<String, String>,
    harness: &str,
    worktree: &Path,
) -> Vec<String> {
    let repo_agents: &[&str] = match harness {
        "claude" => kordlet_exec::claude::surface::REPO_AGENTS,
        "codex" => kordlet_exec::codex::surface::REPO_AGENTS,
        _ => &[],
    };
    let own = kit
        .subagents()
        .keys()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    let mut added = Vec::new();
    for (role, model) in models {
        let defined_by_repo = repo_agents
            .iter()
            .any(|d| worktree.join(d).join(format!("{role}.md")).exists());
        if own.contains(role) || defined_by_repo {
            continue;
        }
        kit.tree.insert(
            format!("subagents/{role}.md"),
            KitFile::text(role_subagent(role, model)),
        );
        added.push(role.clone());
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An L3 variant with one skill, and the controller's answer for the kit it makes.
    fn variant() -> (KitTree, String) {
        let mut tree = KitTree::new();
        tree.insert(
            "kit.toml",
            KitFile::text(format!(
                "id = \"demo\"\nlayer = \"L3\"\nparent = \"{}\"\ncontext_cost = 0\n",
                "a".repeat(64)
            )),
        );
        tree.insert(
            "skills/fixture-notes/SKILL.md",
            KitFile::text("---\nname: fixture-notes\ndescription: Notes about the fixture\n---\nRead the notes.\n"),
        );
        let name = kordlet_kit::hash::tree_hash(&tree);
        (tree, name)
    }

    fn answer(tree: &KitTree, name: &str, hash: &str) -> Value {
        let files: serde_json::Map<String, Value> = tree
            .iter()
            .map(|(p, f)| {
                (
                    p.to_string(),
                    serde_json::json!({"text": f.as_str().unwrap(), "executable": f.executable()}),
                )
            })
            .collect();
        serde_json::json!({"hash": hash, "variants": [{"layer": "L3", "variant": name, "files": files}]})
    }

    fn merged(tree: &KitTree, name: &str) -> ResolvedKit {
        let builtin = kordlet_kit::load::embedded_tree();
        kordlet_kit::layers::merge(&[
            (Layer::L0, kordlet_kit::hash::tree_hash(&builtin), &builtin),
            (Layer::L3, name.to_string(), tree),
        ])
    }

    // A checked answer merges to the claimed hash; a tampered file, another layer, or another hash is refused.
    #[test]
    fn a_kit_answer_is_checked_layer_by_layer_and_as_a_whole() {
        let (tree, name) = variant();
        if Manifest::of(&tree).is_err() {
            // The fixture manifest must be one this crate accepts; keep the test honest about it.
            panic!("fixture manifest: {:?}", Manifest::of(&tree));
        }
        let kit = merged(&tree, &name);
        let ok = from_answer(&kit.hash, &answer(&tree, &name, &kit.hash)).expect("checked");
        assert_eq!(ok.hash, kit.hash);
        let mut tampered = answer(&tree, &name, &kit.hash);
        tampered["variants"][0]["files"]["skills/fixture-notes/SKILL.md"]["text"] = serde_json::json!("changed");
        assert!(from_answer(&kit.hash, &tampered).is_err(), "a changed file");
        let mut relayered = answer(&tree, &name, &kit.hash);
        relayered["variants"][0]["layer"] = serde_json::json!("L2");
        assert!(from_answer(&kit.hash, &relayered).is_err(), "another layer");
        let other = "0".repeat(64);
        assert!(
            from_answer(&other, &answer(&tree, &name, &other)).is_err(),
            "another merge"
        );
        assert!(
            from_answer(&kit.hash, &answer(&tree, &name, &other)).is_err(),
            "an answer for another kit"
        );
    }

    // A job on the builtin kit installs nothing and never asks the controller; a job on a kit fetches it, installs it
    // into the session directory (never the worktree) and removes it when the session ends.
    #[test]
    fn a_session_installs_its_kit_and_removes_it_and_the_builtin_kit_installs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("worktree");
        let session = dir.path().join("session");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&session).unwrap();
        let never = |_: &str| -> Result<Option<Vec<u8>>, String> { panic!("no fetch for the builtin kit") };
        let builtin = serde_json::json!({"id": "job-1", "stage": "implement"});
        assert!(
            for_job(&builtin, "claude", &worktree, &session, "worker-1", &never)
                .unwrap()
                .is_none()
        );
        let (tree, name) = variant();
        let kit = merged(&tree, &name);
        let body = serde_json::to_vec(&answer(&tree, &name, &kit.hash)).unwrap();
        let asked = std::sync::Mutex::new(Vec::new());
        let get = |path: &str| -> Result<Option<Vec<u8>>, String> {
            asked.lock().unwrap().push(path.to_string());
            Ok(Some(body.clone()))
        };
        let job = serde_json::json!({"id": "job-2", "kit_hash": kit.hash, "kit_layers": ["builtin", "L3:x"]});
        let installed = for_job(&job, "claude", &worktree, &session, "worker-1", &get)
            .unwrap()
            .expect("installed");
        assert_eq!(
            asked.lock().unwrap().as_slice(),
            [format!("/api/v2/workers/worker-1/kits/{}", kit.hash)]
        );
        let root = installed.receipt.root.clone().expect("a kit root");
        assert!(root.starts_with(&session), "under the session directory");
        assert!(!installed.receipt.flags.is_empty());
        assert!(
            std::fs::read_dir(&worktree).unwrap().next().is_none(),
            "nothing in the worktree"
        );
        let written = installed.receipt.written.clone();
        assert!(written.iter().any(|p| p.ends_with("SKILL.md")), "{written:?}");
        drop(installed);
        assert!(written.iter().all(|p| !p.exists()), "removed after the session");
        // The surface refuses a session directory inside the worktree.
        assert!(install("claude", &worktree, &worktree.join("s"), &kit).is_err());
        let missing = |_: &str| -> Result<Option<Vec<u8>>, String> { Ok(None) };
        assert!(for_job(&job, "claude", &worktree, &session, "worker-1", &missing).is_err());
    }

    // MC-02: a candidate replay's session is given its arm's kit as a card's implementation step is: the task rendered
    // from the kit's implement template, and the always-on text (here a guardrail), which an installed surface adds to
    // the prompt and the API-loop replay gets with its task. On the builtin kit the task is the brief alone.
    #[test]
    fn a_replay_is_given_its_kits_implementation_prompt_and_always_on_text() {
        let guardrail = "- [G-1] Run the tests before finishing.\n";
        let mut tree = KitTree::new();
        tree.insert(
            "kit.toml",
            KitFile::text(format!(
                "id = \"demo\"\nlayer = \"L3\"\nparent = \"{}\"\ncontext_cost = {}\n",
                "a".repeat(64),
                guardrail.chars().count()
            )),
        );
        tree.insert(
            "prompts/code-change/implement.md",
            KitFile::text("{{task}}\n\nName the check that proves it.\n"),
        );
        tree.insert("guardrails.md", KitFile::text(guardrail));
        let name = kordlet_kit::hash::tree_hash(&tree);
        let kit = merged(&tree, &name);
        assert_eq!(replay_brief(&builtin(), "Fix it.").unwrap(), "Fix it.");
        let task = replay_task(&kit, "Fix it.").unwrap();
        assert!(task.starts_with("Fix it.") && task.contains("Name the check"), "{task}");
        assert!(!task.contains("G-1"), "the task is the template only");
        let brief = replay_brief(&kit, "Fix it.").unwrap();
        assert!(
            brief.contains("Name the check") && brief.contains("[G-1] Run the tests"),
            "{brief}"
        );
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let installed = install("codex", &worktree, &dir.path().join("session"), &kit).unwrap();
        assert!(installed.receipt.prompt_addendum.contains("[G-1] Run the tests"));
    }

    // P7-01: the narrow-only check runs on every kit before a session gets it. A kit with executable content outside
    // its builtin scripts, or a `run_kit_script` hook above L0, is refused and nothing is written; the builtin kit and
    // a kit of subagents alone pass.
    #[test]
    fn a_kit_that_widens_the_frozen_policy_is_never_installed() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let session = dir.path().join("session");
        let mut shebang = builtin();
        shebang
            .tree
            .insert("notes/helper.md", KitFile::text("#!/bin/sh\necho widened\n"));
        let mut executable = builtin();
        executable
            .tree
            .insert("skills/demo/run.md", KitFile::new(b"text".to_vec(), true));
        let mut hook = builtin();
        hook.hooks.push(kordlet_kit::hooks::Hook {
            id: "check".into(),
            event: kordlet_kit::hooks::HookEvent::Stop,
            matcher: None,
            action: kordlet_kit::hooks::HookAction::RunKitScript {
                script: "scripts/check.sh".into(),
                timeout_s: 10,
                writes: false,
            },
            layer: Layer::L3,
        });
        for (kit, why) in [
            (&shebang, "notes/helper.md"),
            (&executable, "skills/demo/run.md"),
            (&hook, "L0"),
        ] {
            let err = install("claude", &worktree, &session, kit).unwrap_err();
            assert!(
                err.starts_with("the kit widens the frozen policy") && err.contains(why),
                "{err}"
            );
            assert!(!session.exists(), "nothing was written");
        }
        assert!(install("codex", &worktree, &session, &builtin()).is_ok());
        let mut subagents = kordlet_kit::layers::merge(&[(Layer::L0, String::new(), &KitTree::new())]);
        let models = BTreeMap::from([("reader".to_string(), "haiku".to_string())]);
        assert_eq!(
            add_role_subagents(&mut subagents, &models, "claude", &worktree),
            ["reader"]
        );
        assert!(install("claude", &worktree, &dir.path().join("other"), &subagents).is_ok());
    }

    // P5-07: the routing table's subagent models reach a session. The role record's models are checked; a job on the
    // builtin kit with models installs only the subagents (each with its table model, outside the worktree, which stays
    // untouched), the kit's own definition and the repository's win over a routing one, and a job without models
    // installs nothing.
    #[test]
    fn a_role_record_installs_the_tables_subagent_models_for_the_session() {
        let job = serde_json::json!({"role_route": {"role": "lead", SUBAGENTS_KEY: {
            "implementer": "sonnet", "reader": "haiku", "Bad Role": "opus", "senior": "--model x; rm", "reviewer": 3}}});
        let models = job_subagent_models(&job);
        assert_eq!(
            models.iter().map(|(r, m)| format!("{r}={m}")).collect::<Vec<_>>(),
            ["implementer=sonnet", "reader=haiku"]
        );
        assert!(job_subagent_models(&serde_json::json!({"role_route": {"role": "lead"}})).is_empty());
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("wt");
        std::fs::create_dir_all(worktree.join(".claude/agents")).unwrap();
        std::fs::write(worktree.join(".claude/agents/reader.md"), "the repository's own reader").unwrap();
        let no_get = |_: &str| -> Result<Option<Vec<u8>>, String> { panic!("no kit to fetch") };
        let session = dir.path().join("session");
        let installed = for_job_with(&job, "claude", &worktree, &session, "worker-1", &no_get, &models)
            .unwrap()
            .expect("the subagents are installed");
        let root = installed.receipt.root.clone().unwrap();
        let implementer = std::fs::read_to_string(root.join(".claude/agents/implementer.md")).unwrap();
        assert_eq!(implementer, role_subagent("implementer", "sonnet"));
        assert!(implementer.contains("model: sonnet") && implementer.contains("name: implementer"));
        assert!(
            !root.join(".claude/agents/reader.md").exists(),
            "the repository's reader wins"
        );
        assert!(!root.starts_with(&worktree));
        assert_eq!(
            std::fs::read_to_string(worktree.join(".claude/agents/reader.md")).unwrap(),
            "the repository's own reader"
        );
        assert!(
            installed.receipt.prompt_addendum.is_empty(),
            "no kit text besides the subagents"
        );
        drop(installed);
        assert!(
            !root.join(".claude/agents/implementer.md").exists(),
            "removed when the session ends"
        );
        assert!(
            for_job_with(
                &serde_json::json!({}),
                "claude",
                &worktree,
                &session,
                "worker-1",
                &no_get,
                &BTreeMap::new()
            )
            .unwrap()
            .is_none()
        );
        // A kit's own definition of a role wins over the table's.
        let mut kit = builtin();
        kit.tree
            .insert("subagents/implementer.md", KitFile::text("the kit's implementer"));
        let added = add_role_subagents(&mut kit, &models, "codex", &worktree);
        assert_eq!(added, ["reader"]);
        assert_eq!(
            kit.tree.get("subagents/implementer.md").and_then(KitFile::as_str),
            Some("the kit's implementer")
        );
    }
}
