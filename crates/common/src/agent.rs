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

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct ToolObservation {
    pub iteration: usize,
    pub tool: String,
    pub input: String,
    pub ok: bool,
    pub output: String,
    /// Images a tool produced for the model to look at (e.g. `view_image`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ObservedImage>,
}

/// An image attached to a tool observation, sent to vision-capable models.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct ObservedImage {
    /// `image/png`, `image/jpeg`, `image/webp` or `image/gif`.
    pub mime_type: String,
    pub data_base64: String,
}
