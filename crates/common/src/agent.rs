use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub enum AgentPlan {
    Tool { tool: String, input: String },
    Tools { calls: Vec<PlannedToolCall> },
    Answer { text: String },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct PlannedToolCall {
    pub tool: String,
    pub input: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ToolObservation {
    pub iteration: usize,
    pub tool: String,
    pub input: String,
    pub ok: bool,
    pub output: String,
}
