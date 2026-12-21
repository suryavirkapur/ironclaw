use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl ToolSpec {
    pub fn new(name: impl Into<String>, description: impl Into<String>, parameters: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }
}

/// Host-only tools for the owner's personal assistant. They appear in the
/// shared catalog because host and guest runtimes both need their schemas, but
/// execution always happens on the host behind the owner-identity check.
pub const OWNER_ASSISTANT_TOOL_NAMES: [&str; 11] = [
    "routine_create",
    "routine_list",
    "routine_delete",
    "followup_add",
    "followup_list",
    "followup_done",
    "memory_remember",
    "skill_list",
    "skill_load",
    "skill_save",
    "skill_delete",
];

pub fn is_owner_assistant_tool(name: &str) -> bool {
    OWNER_ASSISTANT_TOOL_NAMES.contains(&name)
}

pub fn builtin_tool_names(allow_file: bool, allow_bash: bool, allow_browser: bool) -> Vec<String> {
    let mut names = [
        "code_exec",
        "tool_install",
        "tool_call",
        "schedule_job",
        "list_jobs",
        "weather",
        "publish_artifact",
    ]
    .map(str::to_string)
    .to_vec();
    if allow_file {
        names.extend(["file_read".to_string(), "file_write".to_string()]);
    }
    if allow_bash {
        names.push("bash".to_string());
    }
    if allow_browser {
        names.extend(["browser".to_string(), "browser_action".to_string()]);
    }
    names
}

pub fn tool_spec(name: &str) -> ToolSpec {
    let (description, parameters) = match name {
        "file_read" => (
            "Read a UTF-8 file from the Firecracker guest workspace.",
            object(json!({"path": {"type": "string", "description": "Workspace-relative path"}}), &["path"]),
        ),
        "file_write" => (
            "Write text to a file in the Firecracker guest workspace.",
            object(
                json!({
                    "path": {"type": "string", "description": "Workspace-relative path"},
                    "contents": {"type": "string"}
                }),
                &["path", "contents"],
            ),
        ),
        "bash" => (
            "Run a shell command as root inside the Firecracker guest.",
            object(json!({"command": {"type": "string"}}), &["command"]),
        ),
        "code_exec" => (
            "Execute Python, JavaScript, or shell code inside the Firecracker guest workspace.",
            object(
                json!({
                    "language": {"type": "string", "enum": ["python", "python3", "javascript", "node", "bash", "sh"]},
                    "code": {"type": "string"},
                    "stdin": {"type": ["string", "null"]}
                }),
                &["language", "code"],
            ),
        ),
        "tool_install" => (
            "Install a reusable script tool inside the persistent Firecracker guest.",
            object(
                json!({
                    "name": {"type": "string"},
                    "language": {"type": "string", "enum": ["python", "python3", "javascript", "node", "bash", "sh"]},
                    "code": {"type": "string"},
                    "description": {"type": "string"}
                }),
                &["name", "language", "code"],
            ),
        ),
        "tool_call" => (
            "Call a reusable tool previously installed in the Firecracker guest.",
            object(
                json!({
                    "name": {"type": "string"},
                    "args": {"type": "string", "description": "Text passed to the tool on stdin"}
                }),
                &["name"],
            ),
        ),
        "schedule_job" => (
            "Create or update a cron-scheduled job executed inside the Firecracker guest.",
            object(
                json!({
                    "id": {"type": "string"},
                    "schedule": {
                        "type": "string",
                        "description": "One five-field cron expression. Every N minutes must use */N * * * * (for example, every 10 minutes is */10 * * * *). Do not create separate minute-offset jobs."
                    },
                    "description": {"type": "string"},
                    "task": {"type": "string", "description": "Shell command run inside the guest"}
                }),
                &["id", "schedule", "task"],
            ),
        ),
        "list_jobs" => (
            "List cron jobs configured inside the Firecracker guest.",
            object(json!({}), &[]),
        ),
        "computer" => (
            "Use the owner's desktop: see the screen and control mouse and keyboard. Every action except windows/wait/cursor_position returns a fresh screenshot. Coordinates are pixels in the latest screenshot.",
            object(
                json!({
                    "action": {
                        "type": "string",
                        "enum": ["screenshot", "click", "double_click", "right_click", "middle_click", "move", "drag", "type", "key", "scroll", "wait", "zoom", "windows", "focus_window", "open", "cursor_position"],
                        "description": "screenshot: look at the screen. click/double_click/right_click/middle_click/move: at x,y. drag: from x,y to to_x,to_y. type: text into the focused field. key: keys like \"ctrl+l\", \"Return\" or \"ctrl+shift+t Tab\". scroll: direction (+ optional x,y, amount). wait: seconds. zoom: region x,y,width,height at higher resolution to read small text. windows: list open windows. focus_window: window id or title. open: target URL or file. cursor_position: where the pointer is."
                    },
                    "x": {"type": "number"},
                    "y": {"type": "number"},
                    "to_x": {"type": "number"},
                    "to_y": {"type": "number"},
                    "width": {"type": "number"},
                    "height": {"type": "number"},
                    "text": {"type": "string"},
                    "keys": {"type": "string"},
                    "direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
                    "amount": {"type": "integer", "minimum": 1, "maximum": 30},
                    "seconds": {"type": "number", "minimum": 0, "maximum": 15},
                    "window": {"type": "string"},
                    "target": {"type": "string"},
                    "screenshot": {"type": "boolean", "description": "Set false to skip the screenshot after this action (faster when chaining keystrokes)."}
                }),
                &["action"],
            ),
        ),
        "view_image" => (
            "Look at an image file (PNG, JPEG, WebP or GIF), such as a screenshot you just took or a photo the user sent. The image itself is shown to you, so you can read on-screen text and describe what is visible. Paths are relative to your workspace unless absolute.",
            object(json!({"path": {"type": "string", "description": "Image file path"}}), &["path"]),
        ),
        "weather" => (
            "Fetch live weather from the allowlisted weather service without fallback data.",
            object(
                json!({"cities": {"type": "array", "items": {"type": "string"}, "minItems": 1}}),
                &["cities"],
            ),
        ),
        "publish_artifact" => (
            "Send an existing supported guest-workspace file to the user as an attachment. Use this after file_write whenever the user asks to receive or download the file.",
            artifact_schema(),
        ),
        "share_artifact" => (
            "Upload an immutable content-addressed copy of a workspace file without completing the current A2A task. Pass the returned artifact_id in a delegated task's input so that the child can import and verify the exact bytes.",
            artifact_schema(),
        ),
        "browser" => (
            "Search the live web or fetch an HTTP(S) page from inside the Firecracker guest. Use search first for current facts, then fetch an authoritative result URL. Never answer a current-fact question from model memory when this tool is available.",
            object(
                json!({
                    "action": {"type": "string", "enum": ["search", "fetch"]},
                    "query": {"type": "string", "description": "Required when action is search"},
                    "url": {"type": "string", "description": "Required when action is fetch"}
                }),
                &["action"],
            ),
        ),
        "browser_action" => (
            "Perform a browser action inside the Firecracker guest.",
            permissive_object(
                json!({
                    "action": {"type": "string"}, "url": {"type": "string"},
                    "ref": {"type": "string"}, "text": {"type": "string"},
                    "key": {"type": "string"}, "interactive": {"type": "boolean"},
                    "compact": {"type": "boolean"}, "depth": {"type": "integer"},
                    "selector": {"type": "string"}, "path": {"type": "string"}
                }),
                &["action"],
            ),
        ),
        "routine_create" => (
            "Create or replace a persistent owner routine. Use a 5-field cron schedule interpreted in the owner timezone, or `at <ISO time>` for a one-shot reminder.",
            object(
                json!({
                    "id": {"type": "string"},
                    "schedule": {"type": "string"},
                    "prompt": {"type": "string"},
                    "description": {"type": "string"}
                }),
                &["id", "schedule", "prompt", "description"],
            ),
        ),
        "routine_list" => (
            "List persistent owner routines and their next runs.",
            object(json!({}), &[]),
        ),
        "routine_delete" => (
            "Delete a persistent owner routine by id.",
            object(json!({"id": {"type": "string"}}), &["id"]),
        ),
        "followup_add" => (
            "Track an owner commitment or follow-up with what, who, and an ISO due time in the owner timezone.",
            object(
                json!({
                    "what": {"type": "string"},
                    "who": {"type": "string"},
                    "due": {"type": "string"}
                }),
                &["what", "who", "due"],
            ),
        ),
        "followup_list" => (
            "List owner follow-ups, open by default or including completed items when include_done is true.",
            object(json!({"include_done": {"type": "boolean"}}), &[]),
        ),
        "followup_done" => (
            "Mark an owner follow-up complete by id.",
            object(json!({"id": {"type": "string"}}), &["id"]),
        ),
        "memory_remember" => (
            "Remember a durable owner preference, constraint, person, or recurring decision in the owner memory store.",
            object(json!({"text": {"type": "string"}}), &["text"]),
        ),
        "skill_list" => (
            "List available owner skill playbooks with their names and descriptions.",
            object(json!({}), &[]),
        ),
        "skill_load" => (
            "Load a skill playbook before doing a task it covers. Optionally pass file to read one UTF-8 supporting file from the skill directory.",
            object(
                json!({
                    "name": {"type": "string", "description": "Lowercase kebab-case skill name"},
                    "file": {"type": "string", "description": "Optional skill-relative UTF-8 file to read"}
                }),
                &["name"],
            ),
        ),
        "skill_save" => (
            "Create or overwrite an owner skill playbook when the owner asks to remember how a recurring task should be done. The body is markdown and may be at most 20 KB.",
            object(
                json!({
                    "name": {"type": "string", "description": "Lowercase kebab-case skill name"},
                    "description": {"type": "string", "description": "One-line description used to select the skill"},
                    "body": {"type": "string", "description": "Markdown playbook body without YAML frontmatter"}
                }),
                &["name", "description", "body"],
            ),
        ),
        "skill_delete" => (
            "Delete an owner-authored skill override by name. Bundled skills cannot be deleted.",
            object(json!({"name": {"type": "string"}}), &["name"]),
        ),
        "mcp_call" => (
            "Call one MCP tool explicitly granted to this agent. Credentials remain on the host.",
            object(
                json!({
                    "server": {"type": "string"}, "tool": {"type": "string"},
                    "arguments": {"type": "object", "additionalProperties": true}
                }),
                &["server", "tool", "arguments"],
            ),
        ),
        "delegate_task" => (
            "Delegate a durable child task to an authorized specialist agent. Use await_task afterward when the parent result depends on the specialist's output.",
            object(
                json!({
                    "assignee": {"type": "string"}, "skill": {"type": "string"},
                    "input": {"type": "object", "additionalProperties": true}
                }),
                &["assignee", "skill", "input"],
            ),
        ),
        "await_task" => (
            "Wait for a child task created by this agent to finish and return its complete durable task record.",
            object(
                json!({
                    "task_id": {"type": "string"},
                    "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 300}
                }),
                &["task_id"],
            ),
        ),
        "import_artifact" => (
            "Import a content-addressed artifact from an authorized related task into this private workspace.",
            object(
                json!({
                    "artifact_id": {"type": "string", "description": "Artifact id returned by await_task"},
                    "destination": {"type": "string", "description": "Optional workspace-relative destination path"}
                }),
                &["artifact_id"],
            ),
        ),
        "whatsapp_react" => (
            "React to a WhatsApp message with an emoji. Defaults to the user's latest inbound message in this conversation; pass an empty emoji to remove a previous reaction.",
            object(
                json!({
                    "emoji": {"type": "string", "description": "Single emoji to react with, or an empty string to remove the reaction"},
                    "message_id": {"type": "string", "description": "Optional WhatsApp message id to react to; defaults to the message being answered"}
                }),
                &["emoji"],
            ),
        ),
        _ => (
            "Run an allowlisted custom tool inside the Firecracker guest.",
            object(json!({"input": {"type": "string"}}), &["input"]),
        ),
    };
    ToolSpec::new(name, description, parameters)
}

fn artifact_schema() -> Value {
    object(
        json!({
            "path": {"type": "string", "description": "Workspace-relative artifact path"},
            "caption": {"type": "string"}
        }),
        &["path"],
    )
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

fn permissive_object(properties: Value, required: &[&str]) -> Value {
    let mut schema = object(properties, required);
    schema["additionalProperties"] = json!(true);
    schema
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_has_an_object_schema() {
        for name in [
            "file_read",
            "file_write",
            "bash",
            "code_exec",
            "tool_install",
            "tool_call",
            "schedule_job",
            "list_jobs",
            "weather",
            "publish_artifact",
            "share_artifact",
            "browser",
            "browser_action",
            "routine_create",
            "routine_list",
            "routine_delete",
            "followup_add",
            "followup_list",
            "followup_done",
            "memory_remember",
            "mcp_call",
            "delegate_task",
            "await_task",
            "import_artifact",
            "whatsapp_react",
        ] {
            let spec = tool_spec(name);
            assert_eq!(spec.name, name);
            assert!(!spec.description.is_empty());
            assert_eq!(spec.parameters["type"], "object");
        }
    }

    #[test]
    fn enabled_builtin_names_follow_capability_flags() {
        let names = builtin_tool_names(true, false, true);
        assert!(names.iter().any(|name| name == "file_read"));
        assert!(!names.iter().any(|name| name == "bash"));
        assert!(names.iter().any(|name| name == "browser"));
        assert!(names.iter().any(|name| name == "browser_action"));
    }

    #[test]
    fn whatsapp_react_requires_emoji_and_allows_optional_message_id() {
        let spec = tool_spec("whatsapp_react");
        assert_eq!(spec.parameters["required"], json!(["emoji"]));
        assert_eq!(
            spec.parameters["properties"]["message_id"]["type"],
            "string"
        );
        assert_eq!(spec.parameters["additionalProperties"], false);
    }
}
