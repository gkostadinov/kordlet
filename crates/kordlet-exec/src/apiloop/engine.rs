//! The API tool loop's engine (`ARCHITECTURE.md` 5.2, P5-03): Kordlet's own agent loop over a model API.
//!
//! The loop is pure: it holds the conversation, asks the model for the next turn ([`Next::CallModel`]), runs the one
//! tool call the model asked for ([`Next::RunTool`]), and ends when the model calls `finish` and the finish passes
//! its checks ([`crate::apiloop::finish`]). The transport (`anthropic`, `openai`) turns a [`ModelTurn`] to and from
//! the provider's wire format. A response the loop cannot apply is refused, never guessed at: a truncated answer
//! (the model hit its output limit), several tool calls at once, a call to a tool the session does not offer, or
//! text with no tool call when a tool call is required. Turns and tool calls are bounded.

use serde_json::Value;

use super::finish::{FinishCheck, check_finish};
use super::tools::ToolName;

/// The most model turns one session takes.
pub const MAX_TURNS: usize = 60;

/// One turn of the model, as a transport parsed it.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelTurn {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    /// The model stopped because it hit its output limit.
    pub truncated: bool,
}

/// A tool call the model made.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

/// A message of the conversation.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    User(String),
    Assistant(ModelTurn),
    ToolResult {
        call_id: String,
        output: String,
        is_error: bool,
    },
}

/// What the loop does next.
#[derive(Debug, Clone, PartialEq)]
pub enum Next {
    CallModel,
    RunTool(ToolCall),
    Finished(Value),
    Refused(String),
}

/// The loop's state.
#[derive(Debug, Clone)]
pub struct Loop {
    pub messages: Vec<Message>,
    pub tools: Vec<ToolName>,
    pub finish: FinishCheck,
    turns: usize,
    /// Commands the session ran since its last edit and their exit codes.
    pub observed: Vec<(String, i32)>,
    /// The phase's own check commands ([`super::finish::command_key`] form): a finish must name each of them.
    pub required: Vec<String>,
}

impl Loop {
    pub fn new(prompt: &str, tools: Vec<ToolName>, finish: FinishCheck) -> Loop {
        Loop {
            messages: vec![Message::User(prompt.to_string())],
            tools,
            finish,
            turns: 0,
            observed: Vec::new(),
            required: Vec::new(),
        }
    }

    /// Takes the model's turn; answers what to do next.
    pub fn on_turn(&mut self, turn: ModelTurn) -> Next {
        self.turns += 1;
        if turn.truncated {
            return Next::Refused("the model's answer was cut off at its output limit".into());
        }
        if turn.tool_calls.len() > 1 {
            return Next::Refused("the model asked for several tool calls at once".into());
        }
        let Some(call) = turn.tool_calls.first().cloned() else {
            return Next::Refused("the model answered without a tool call; every turn must call a tool".into());
        };
        self.messages.push(Message::Assistant(turn));
        if call.name == "finish" {
            return match check_finish(&self.finish, &call.input, &self.observed, &self.required) {
                Ok(result) => Next::Finished(result),
                Err(why) => {
                    // The model is told why and may continue; the turn budget still bounds it.
                    self.messages.push(Message::ToolResult {
                        call_id: call.id,
                        output: format!("finish refused: {why}"),
                        is_error: true,
                    });
                    self.over_budget().unwrap_or(Next::CallModel)
                }
            };
        }
        if !self.tools.iter().any(|t| t.as_str() == call.name) {
            return Next::Refused(format!(
                "the model called `{}`, which this session does not offer",
                call.name
            ));
        }
        if let Some(stop) = self.over_budget() {
            return stop;
        }
        Next::RunTool(call)
    }

    /// Takes a tool's result. A `run` result carries the command and its exit code, which `finish` can require; an edit
    /// clears what was observed before it.
    pub fn on_tool_result(
        &mut self,
        call: &ToolCall,
        output: String,
        is_error: bool,
        observed: Option<(String, i32)>,
    ) -> Next {
        if call.name == "edit" && !is_error {
            // An edit makes every earlier result stale: evidence must come after the last change.
            self.observed.clear();
        }
        if let Some(o) = observed {
            self.observed.push(o);
        }
        self.messages.push(Message::ToolResult {
            call_id: call.id.clone(),
            output,
            is_error,
        });
        self.over_budget().unwrap_or(Next::CallModel)
    }

    fn over_budget(&self) -> Option<Next> {
        (self.turns >= MAX_TURNS).then(|| Next::Refused(format!("the session used its {MAX_TURNS} turns")))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn call(name: &str, input: Value) -> ModelTurn {
        ModelTurn {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: name.into(),
                input,
            }],
            truncated: false,
        }
    }

    #[test]
    fn a_success_without_an_observed_command_is_refused_and_one_with_it_finishes() {
        let mut l = Loop::new(
            "fix the test",
            vec![ToolName::Read, ToolName::Run],
            FinishCheck::NeedsCommand,
        );
        let early = l.on_turn(call("finish", json!({"summary": "done", "commands": ["make test"]})));
        assert_eq!(early, Next::CallModel, "refused finish goes back to the model");
        assert!(matches!(
            l.messages.last(),
            Some(Message::ToolResult { is_error: true, .. })
        ));
        let run = l.on_turn(call("run", json!({"argv": ["make", "test"]})));
        let Next::RunTool(c) = run else { panic!("{run:?}") };
        assert_eq!(
            l.on_tool_result(&c, "ok".into(), false, Some(("make test".into(), 0))),
            Next::CallModel
        );
        let done = l.on_turn(call("finish", json!({"summary": "done", "commands": ["make test"]})));
        assert!(matches!(done, Next::Finished(_)), "{done:?}");
    }

    #[test]
    fn responses_the_loop_cannot_apply_are_refused() {
        let mut l = Loop::new("x", vec![ToolName::Read], FinishCheck::None);
        let mut cut = call("read", json!({"path": "a"}));
        cut.truncated = true;
        assert!(matches!(l.on_turn(cut), Next::Refused(_)));
        let mut two = call("read", json!({"path": "a"}));
        two.tool_calls.push(two.tool_calls[0].clone());
        assert!(matches!(l.on_turn(two), Next::Refused(_)));
        assert!(
            matches!(l.on_turn(call("edit", json!({}))), Next::Refused(_)),
            "not offered"
        );
        let prose = ModelTurn {
            text: "I think it works".into(),
            tool_calls: vec![],
            truncated: false,
        };
        assert!(matches!(l.on_turn(prose), Next::Refused(_)));
    }
}
