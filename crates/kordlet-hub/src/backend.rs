//! The hub backend: one verb in, the reference's reply out (`BUILD_PLAN` P9-01).
//!
//! [`HubBackend`] is what the verb CLI runs against. [`FsBackend`] serves it from a hub-v1 tree with the
//! reference's primitives; the controller backend (P9-03) serves it from the journal. Opening an [`FsBackend`]
//! checks the channel gate first: the tree must hold `channel.json` whose `channel_id` is the one configured for
//! this machine (never a value from the repository), otherwise nothing is read or written ("refusing a local shadow
//! queue").

use std::path::{Path, PathBuf};

use crate::fs::index::Index;
use crate::fs::layout::{HubError, Json, identifier, normalise_root, read_json, read_text};
use crate::verbs::{Change, Verb};

/// What a verb answers: its JSON, and the warnings the reference prints to stderr first.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub value: Json,
    pub warnings: Vec<Json>,
}

/// A hub backend.
pub trait HubBackend {
    /// Runs one verb.
    fn run(&mut self, verb: &Verb) -> Result<Reply, HubError>;
}

/// The refusal of a tree that is not the configured channel.
pub const NOT_THE_CHANNEL: &str = "Shared channel unavailable or wrong mount; refusing a local shadow queue";

/// A hub-v1 tree on a file system.
pub struct FsBackend {
    /// The root as given, normalised the way Python's `Path` does (what `protocol` reports).
    pub root_text: String,
    pub root: PathBuf,
    pub machine: String,
    pub index: Index,
    pub warnings: Vec<Json>,
}

impl FsBackend {
    /// Opens a tree: the channel gate, then the machine id. `channel_id` is the configured expected id; `None`
    /// (not configured) refuses every tree.
    pub fn open(
        root: &str,
        machine: &str,
        channel_id: Option<&str>,
        state_dir: Option<&Path>,
    ) -> Result<FsBackend, HubError> {
        let root_text = normalise_root(root);
        let root_path = if root_text == "." {
            PathBuf::new()
        } else {
            PathBuf::from(&root_text)
        };
        let marker = root_path.join("channel.json");
        let matches = marker.is_file() && {
            let doc = read_json(&marker)?;
            let Json::Obj(o) = &doc else {
                return Err(HubError::Type(format!(
                    "'{}' object has no attribute 'get'",
                    doc.py_type()
                )));
            };
            match (o.get("channel_id"), channel_id) {
                (Some(Json::Str(found)), Some(expected)) => found == expected,
                _ => false,
            }
        };
        if !matches {
            return Err(HubError::value(NOT_THE_CHANNEL));
        }
        identifier(machine)?;
        Ok(FsBackend {
            index: Index::open(&root_path, state_dir),
            root_text,
            root: root_path,
            machine: machine.to_string(),
            warnings: Vec::new(),
        })
    }

    /// A path under the root.
    pub fn path(&self, parts: &[&str]) -> PathBuf {
        let mut p = self.root.clone();
        for part in parts {
            p.push(part);
        }
        p
    }

    /// Records a warning for stderr.
    pub fn warn(&mut self, warning: Json) {
        self.warnings.push(warning);
    }
}

impl HubBackend for FsBackend {
    fn run(&mut self, verb: &Verb) -> Result<Reply, HubError> {
        use crate::fs::{messages, registry, resources, tasks};
        self.warnings.clear();
        let value = match verb {
            Verb::Protocol => crate::fs::layout::obj(vec![
                ("protocol", Json::Str(read_text(&self.path(&["AGENTS.md"]))?)),
                ("root", Json::Str(self.root_text.clone())),
            ]),
            Verb::Register {
                agent,
                tool,
                project,
                thread,
                capability,
            } => registry::register(self, agent.as_deref(), tool, project, thread, capability)?,
            Verb::Agents => registry::agents(self)?,
            Verb::Tasks { status } => tasks::tasks(self, status.as_deref())?,
            Verb::TaskShow { task } => tasks::task_show(self, task)?,
            other => {
                // Every agent-scoped verb refreshes the caller's registration first, as the reference does.
                let named = other.agent().unwrap_or_default();
                let touched = registry::touch(self, named, None)?;
                let agent = touched.at("id")?.as_str().unwrap_or(named).to_string();
                match other {
                    Verb::Heartbeat { status, .. } => tasks::heartbeat(self, &agent, status)?,
                    Verb::Send {
                        to, topic, task, text, ..
                    } => messages::send(self, &agent, to, topic, task.as_deref(), text)?,
                    Verb::Inbox { all, limit, .. } => messages::inbox(self, &agent, *all, *limit)?,
                    Verb::Ack { message, .. } => messages::ack(self, &agent, message)?,
                    Verb::TaskCreate {
                        title,
                        description,
                        project,
                        assign,
                        capability,
                        authorization,
                        ..
                    } => tasks::create(
                        self,
                        &agent,
                        tasks::NewTask {
                            title,
                            description,
                            project,
                            assign: assign.as_deref(),
                            capability,
                            authorization,
                        },
                    )?,
                    Verb::Claim { task, .. } => tasks::claim(self, &agent, task)?,
                    Verb::Change {
                        change,
                        task,
                        text,
                        status,
                        ..
                    } => tasks::change(self, &agent, *change, task, text, status)?,
                    Verb::Resource {
                        acquire: true,
                        resource,
                        task,
                        ..
                    } => resources::acquire(self, &agent, resource, task.as_deref())?,
                    Verb::Resource { resource, .. } => resources::release(self, &agent, resource)?,
                    _ => return Err(HubError::value("Unknown command")),
                }
            }
        };
        self.index.save();
        Ok(Reply {
            value,
            warnings: std::mem::take(&mut self.warnings),
        })
    }
}

/// The verb name of a change.
pub fn change_name(change: Change) -> &'static str {
    match change {
        Change::Update => "task-update",
        Change::Complete => "complete",
        Change::Release => "release",
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
