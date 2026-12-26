use crate::logging::LogLevel;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostConfig {
    pub server: HostServerConfig,
    /// Retained so existing `ironclawd.toml` files with `[ui]` still parse.
    /// The host no longer serves a web frontend.
    #[serde(default)]
    pub ui: HostUiConfig,
    pub firecracker: HostFirecrackerConfig,
    pub storage: HostStorageConfig,
    pub llm: HostLlmConfig,
    #[serde(default)]
    pub telegram: HostTelegramConfig,
    #[serde(default)]
    pub whatsapp: HostWhatsAppConfig,
    #[serde(default = "default_execution_mode")]
    pub execution_mode: HostExecutionMode,
    #[serde(default = "default_idle_timeout_minutes")]
    pub idle_timeout_minutes: u64,
    #[serde(default = "default_log_level")]
    pub log_level: LogLevel,
    #[serde(default)]
    pub daemon: HostDaemonConfig,
    #[serde(default)]
    pub gateway: HostGatewayConfig,
    #[serde(default)]
    pub security: HostSecurityConfig,
    #[serde(default)]
    pub farm: HostFarmConfig,
    #[serde(default)]
    pub sandbox: HostSandboxConfig,
    #[serde(default)]
    pub traces: HostTracesConfig,
    #[serde(default)]
    pub assistant: HostAssistantConfig,
    #[serde(default)]
    pub credentials: HostCredentialsConfig,
    #[serde(default)]
    pub permissions: HostPermissionsConfig,
    #[serde(default)]
    pub computer: HostComputerConfig,
    #[serde(default)]
    pub memory: HostMemoryConfig,
    #[serde(default)]
    pub skills: HostSkillsConfig,
}

/// Which finished turns are saved as training examples.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct HostTracesConfig {
    /// Work delegated to farm agents.
    pub tasks: bool,
    /// Conversations, briefs and check-ins: personal, so off by default.
    pub chats: bool,
}

impl Default for HostTracesConfig {
    fn default() -> Self {
        Self {
            tasks: true,
            chats: false,
        }
    }
}

/// Where agents run their own tools when `[firecracker]` is off.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostSandboxConfig {
    #[serde(default)]
    pub backend: SandboxBackend,
    /// The `irowclaw` guest program; found next to the daemon or on `PATH`
    /// when unset.
    #[serde(default)]
    pub guest_bin: Option<PathBuf>,
    /// Give agents the host's network. Off, they reach the outside only
    /// through tools the daemon runs for them.
    #[serde(default)]
    pub network: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxBackend {
    /// Firecracker if `[firecracker]` is enabled, otherwise no agent tools.
    #[default]
    Auto,
    /// One bubblewrap container per agent; Linux, no VM image needed.
    Bubblewrap,
}

/// Desktop the `computer` tool drives. Unset fields fall back to the
/// daemon's own `DISPLAY` / `XAUTHORITY` environment.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct HostComputerConfig {
    #[serde(default)]
    pub display: Option<String>,
    #[serde(default)]
    pub xauthority: Option<String>,
    /// Longest edge of screenshots sent to the model; the model's click
    /// coordinates are scaled back to the real screen.
    #[serde(default = "default_computer_screenshot_max_edge")]
    pub screenshot_max_edge: u32,
    /// Most planner steps in one turn, so a long desktop task cannot loop forever.
    #[serde(default = "default_max_turn_steps")]
    pub max_turn_steps: usize,
}

impl Default for HostComputerConfig {
    fn default() -> Self {
        Self {
            display: None,
            xauthority: None,
            screenshot_max_edge: default_computer_screenshot_max_edge(),
            max_turn_steps: default_max_turn_steps(),
        }
    }
}

fn default_computer_screenshot_max_edge() -> u32 {
    1920
}

fn default_max_turn_steps() -> usize {
    80
}

/// Host-command and filesystem permissions for host-only personal-assistant execution.
///
/// The defaults are deliberately restrictive so an existing configuration does
/// not gain new host privileges merely by upgrading IronClaw.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct HostPermissionsConfig {
    /// Allow the owner identity unrestricted host filesystem and command access.
    #[serde(default)]
    pub owner_unrestricted_host: bool,
    /// Timeout for owner shell commands.
    #[serde(default = "default_owner_command_timeout_seconds")]
    pub owner_command_timeout_seconds: u64,
    /// Permit curl/wget/ssh/scp/netcat-style commands for the owner when command
    /// execution is otherwise restricted.
    #[serde(default)]
    pub owner_allow_network_commands: bool,
    /// Additional host directories the owner may read.
    #[serde(default)]
    pub owner_extra_read_dirs: Vec<String>,
    /// Additional host directories the owner may write.
    #[serde(default)]
    pub owner_extra_write_dirs: Vec<String>,
    /// Allow the owner-facing assistant to use delegated sub-agent tasks.
    #[serde(default)]
    pub owner_subagents_enabled: bool,
    /// Permit non-owner WhatsApp contacts/groups to execute sandboxed shell commands.
    #[serde(default)]
    pub non_owner_allow_bash: bool,
    /// Let the owner assistant see and drive the desktop (X11) with the
    /// `computer` tool: screenshots, mouse, keyboard and windows.
    #[serde(default)]
    pub owner_computer_use: bool,
}

impl Default for HostPermissionsConfig {
    fn default() -> Self {
        Self {
            owner_unrestricted_host: false,
            owner_command_timeout_seconds: default_owner_command_timeout_seconds(),
            owner_allow_network_commands: false,
            owner_extra_read_dirs: Vec::new(),
            owner_extra_write_dirs: Vec::new(),
            owner_subagents_enabled: false,
            non_owner_allow_bash: false,
            owner_computer_use: false,
        }
    }
}

fn default_owner_command_timeout_seconds() -> u64 {
    120
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct HostSkillsConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub extra_dirs: Vec<PathBuf>,
}

impl Default for HostSkillsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            extra_dirs: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostExecutionMode {
    Auto,
    HostOnly,
    GuestTools,
    GuestAutonomous,
}

fn default_execution_mode() -> HostExecutionMode {
    HostExecutionMode::Auto
}

fn default_idle_timeout_minutes() -> u64 {
    5
}

fn default_log_level() -> LogLevel {
    LogLevel::Info
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostLlmApi {
    ChatCompletions,
    Responses,
    Message,
    Anthropic,
}

impl HostLlmApi {
    pub fn path(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/chat/completions",
            Self::Responses => "/responses",
            Self::Message => "/message",
            Self::Anthropic => "/v1/messages",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostLlmConfig {
    pub model: String,
    pub base_url: String,
    #[serde(default = "default_host_llm_api")]
    pub api: HostLlmApi,
    /// The model accepts image input; enables the host-only `view_image` tool.
    #[serde(default = "default_true")]
    pub vision: bool,
}

fn default_whatsapp_burst_window_ms() -> u64 {
    2500
}

fn default_whatsapp_progress_note_seconds() -> u64 {
    90
}

fn default_true() -> bool {
    true
}

fn default_host_llm_api() -> HostLlmApi {
    HostLlmApi::Responses
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostServerConfig {
    pub bind: String,
    pub port: u16,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HostUiConfig {
    #[serde(default)]
    pub mount: String,
    #[serde(default)]
    pub index_file: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostFirecrackerConfig {
    pub enabled: bool,
    /// Attach a TAP network device to each guest. Disable this for vsock-only deployments.
    #[serde(default = "default_firecracker_network")]
    pub enable_network: bool,
    pub kernel_path: PathBuf,
    pub rootfs_path: PathBuf,
    pub api_socket_dir: PathBuf,
    /// Directory for Firecracker vsock UDS endpoints.
    #[serde(default)]
    pub vsock_uds_dir: Option<PathBuf>,
    /// Guest listens/connects on this vsock port.
    #[serde(default)]
    pub vsock_port: Option<u32>,
    /// Number of vCPUs allocated to each VM.
    #[serde(default = "default_vcpus")]
    pub vcpus: u8,
    /// Memory in MiB allocated to each VM.
    #[serde(default = "default_memory_mib")]
    pub memory_mib: u32,
    /// Disk quota in MB for each tenant's brain storage.
    #[serde(default = "default_disk_quota_mb")]
    pub disk_quota_mb: u32,
}

fn default_vcpus() -> u8 {
    2
}

fn default_firecracker_network() -> bool {
    true
}

fn default_memory_mib() -> u32 {
    2048
}

fn default_disk_quota_mb() -> u32 {
    512
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostStorageConfig {
    pub users_root: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostDaemonConfig {
    #[serde(default)]
    pub pid_file: Option<PathBuf>,
    #[serde(default)]
    pub log_file: Option<PathBuf>,
    #[serde(default = "default_graceful_timeout_ms")]
    pub graceful_timeout_ms: u64,
    #[serde(default = "default_log_rotate_keep")]
    pub log_rotate_keep: usize,
    #[serde(default = "default_log_rotate_max_bytes")]
    pub log_rotate_max_bytes: u64,
}

fn default_graceful_timeout_ms() -> u64 {
    5000
}

fn default_log_rotate_keep() -> usize {
    5
}

fn default_log_rotate_max_bytes() -> u64 {
    10 * 1024 * 1024
}

impl Default for HostDaemonConfig {
    fn default() -> Self {
        Self {
            pid_file: None,
            log_file: None,
            graceful_timeout_ms: default_graceful_timeout_ms(),
            log_rotate_keep: default_log_rotate_keep(),
            log_rotate_max_bytes: default_log_rotate_max_bytes(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostTelegramConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub bot_token: Option<String>,
    #[serde(default)]
    pub owner_chat_id: Option<i64>,
    #[serde(default = "default_telegram_poll_timeout_seconds")]
    pub poll_timeout_seconds: u64,
}

fn default_telegram_poll_timeout_seconds() -> u64 {
    30
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostWhatsAppProvider {
    #[default]
    LinkedDevice,
    CloudApi,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostWhatsAppRole {
    Owner,
    Family,
    #[default]
    Friend,
    Guest,
}

/// Group participation for the WhatsApp assistant.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WhatsAppGroupReplies {
    /// Only see and answer messages that mention it or reply to it.
    Mention,
    /// See every message for context; answer when addressed or clearly
    /// useful and otherwise stay silent, like a thoughtful member.
    Smart,
    /// See and answer every message.
    All,
}

impl HostWhatsAppConfig {
    pub fn effective_group_replies(&self) -> WhatsAppGroupReplies {
        match (self.group_replies, self.require_mention) {
            (Some(mode), _) => mode,
            (None, Some(true)) => WhatsAppGroupReplies::Mention,
            (None, Some(false)) => WhatsAppGroupReplies::All,
            (None, None) => WhatsAppGroupReplies::Smart,
        }
    }

    /// Participation mode for one group: its own override, else the default.
    pub fn group_replies_for(&self, group_jid: &str) -> WhatsAppGroupReplies {
        self.chat_settings(&[group_jid])
            .and_then(|chat| chat.replies)
            .unwrap_or_else(|| self.effective_group_replies())
    }

    /// Per-chat settings for a chat known under any of `ids` (group JID, phone
    /// number or LID, in any common format).
    pub fn chat_settings<S: AsRef<str>>(&self, ids: &[S]) -> Option<&HostWhatsAppChatConfig> {
        self.chats.iter().find_map(|(key, chat)| {
            ids.iter()
                .any(|id| same_whatsapp_id(key, id.as_ref()))
                .then_some(chat)
        })
    }

    /// The chat proactive messages go to: `home_chat`, else the owner's first
    /// other number. `None` leaves only the linked account's own self-chat.
    pub fn home_number(&self) -> Option<&str> {
        self.home_chat
            .as_deref()
            .into_iter()
            .chain(self.owner_numbers.iter().map(String::as_str))
            .map(str::trim)
            .find(|number| !number.is_empty())
    }
}

/// Bare identity behind a phone number, LID or JID: `+1 555-123-4567` and
/// `15551234567:3@s.whatsapp.net` are the same person.
pub fn whatsapp_id_key(value: &str) -> String {
    let user = value.trim().split('@').next().unwrap_or_default();
    user.split(':')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '+' | '(' | ')'))
        .collect::<String>()
        .to_ascii_lowercase()
}

pub fn same_whatsapp_id(left: &str, right: &str) -> bool {
    let left = whatsapp_id_key(left);
    !left.is_empty() && left == whatsapp_id_key(right)
}

/// Settings for one WhatsApp group or contact, keyed in `[whatsapp.chats]` by
/// group JID or phone number.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct HostWhatsAppChatConfig {
    /// Human-readable name, so the config stays legible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Overrides `group_replies` for this group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replies: Option<WhatsAppGroupReplies>,
    /// How the owner wants the assistant to behave in this chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Group members whose messages are dropped unread, such as other bots:
    /// never answered and never part of the chat's history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    /// MCP servers the owner may use by writing in this group. They serve the
    /// owner's own messages only, never those of other members.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_servers: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostWhatsAppConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub provider: HostWhatsAppProvider,
    #[serde(default = "default_whatsapp_session_dir", alias = "session_db_path")]
    pub session_dir: String,
    #[serde(default = "default_whatsapp_auth_method")]
    pub auth_method: String,
    #[serde(default = "default_whatsapp_qr_timeout_ms")]
    pub qr_timeout_ms: u64,
    #[serde(default)]
    pub allowlist: Vec<String>,
    #[serde(default = "default_whatsapp_self_chat")]
    pub self_chat_enabled: bool,
    /// Link by phone number instead of QR: WhatsApp sends an 8-character code
    /// to enter under Linked devices > Link with phone number. Digits with
    /// country code. `WHATSAPP_PAIR_PHONE` overrides it.
    #[serde(default)]
    pub pair_phone_number: Option<String>,
    /// The owner's other WhatsApp numbers. Their direct messages are admitted
    /// and get the personal-assistant identity, exactly like the self-chat.
    #[serde(default)]
    pub owner_numbers: Vec<String>,
    /// Which of `owner_numbers` gets briefs, reminders and check-ins. Defaults
    /// to the first one; without any, the linked account's self-chat is used.
    #[serde(default)]
    pub home_chat: Option<String>,
    /// Per-chat behavior, keyed by group JID or phone number.
    #[serde(default)]
    pub chats: BTreeMap<String, HostWhatsAppChatConfig>,
    /// Quiet period (ms) after a message before the agent answers, so several
    /// quick messages become one turn. 0 answers every message separately.
    #[serde(default = "default_whatsapp_burst_window_ms")]
    pub burst_window_ms: u64,
    /// In a direct chat, say once that a request is still being worked on
    /// after this many seconds. 0 never does.
    #[serde(default = "default_whatsapp_progress_note_seconds")]
    pub progress_note_seconds: u64,
    #[serde(default)]
    pub phone_number_id: Option<String>,
    #[serde(default = "default_whatsapp_graph_api_version")]
    pub graph_api_version: String,
    #[serde(default = "default_whatsapp_access_token_env")]
    pub access_token_env: String,
    #[serde(default = "default_whatsapp_app_secret_env")]
    pub app_secret_env: String,
    #[serde(default = "default_whatsapp_verify_token_env")]
    pub verify_token_env: String,
    #[serde(default)]
    pub verify_token: Option<String>,
    /// Group JIDs (or bare group ids) the linked account may answer in.
    #[serde(default)]
    pub groups: Vec<String>,
    /// Legacy switch: `true` behaves like `group_replies = "mention"`,
    /// `false` like `"all"`. Ignored when `group_replies` is set.
    #[serde(default)]
    pub require_mention: Option<bool>,
    /// How the assistant takes part in allowlisted groups. Defaults to
    /// `smart` unless the legacy `require_mention` is set.
    #[serde(default)]
    pub group_replies: Option<WhatsAppGroupReplies>,
    /// Maximum inbound or outbound media payload accepted by the WhatsApp channel.
    #[serde(default = "default_whatsapp_max_media_bytes")]
    pub max_media_bytes: u64,
    /// Optional OpenAI-compatible audio transcription endpoint configuration.
    #[serde(default)]
    pub transcription: HostWhatsAppTranscriptionConfig,
    /// Role assignments keyed by raw JID, normalized phone/LID, or group JID.
    #[serde(default)]
    pub roles: BTreeMap<String, HostWhatsAppRole>,
    /// Role used for a group conversation without an explicit role assignment.
    #[serde(default)]
    pub default_group_role: HostWhatsAppRole,
    /// Role used for an allowlisted direct contact without an explicit role assignment.
    #[serde(default)]
    pub default_allowlist_role: HostWhatsAppRole,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostWhatsAppTranscriptionConfig {
    /// Base URL of an OpenAI-compatible API. `/audio/transcriptions` is appended
    /// unless the value already ends with that path. Empty disables transcription.
    #[serde(default)]
    pub base_url: String,
    #[serde(default = "default_whatsapp_transcription_model")]
    pub model: String,
    #[serde(default = "default_whatsapp_transcription_api_key_env")]
    pub api_key_env: String,
}

impl Default for HostWhatsAppTranscriptionConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            model: default_whatsapp_transcription_model(),
            api_key_env: default_whatsapp_transcription_api_key_env(),
        }
    }
}

fn default_whatsapp_session_dir() -> String {
    "data/whatsapp".to_string()
}

fn default_whatsapp_auth_method() -> String {
    "md5".to_string()
}

fn default_whatsapp_qr_timeout_ms() -> u64 {
    120_000
}

fn default_whatsapp_self_chat() -> bool {
    true
}

fn default_whatsapp_max_media_bytes() -> u64 {
    8 * 1024 * 1024
}

fn default_whatsapp_transcription_model() -> String {
    "whisper-1".to_string()
}

fn default_whatsapp_transcription_api_key_env() -> String {
    "OPENAI_API_KEY".to_string()
}

fn default_whatsapp_graph_api_version() -> String {
    "v24.0".to_string()
}

fn default_whatsapp_access_token_env() -> String {
    "WHATSAPP_ACCESS_TOKEN".to_string()
}

fn default_whatsapp_app_secret_env() -> String {
    "WHATSAPP_APP_SECRET".to_string()
}

fn default_whatsapp_verify_token_env() -> String {
    "WHATSAPP_VERIFY_TOKEN".to_string()
}

impl Default for HostWhatsAppConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: HostWhatsAppProvider::default(),
            session_dir: default_whatsapp_session_dir(),
            auth_method: default_whatsapp_auth_method(),
            qr_timeout_ms: default_whatsapp_qr_timeout_ms(),
            allowlist: vec![],
            self_chat_enabled: default_whatsapp_self_chat(),
            pair_phone_number: None,
            owner_numbers: vec![],
            home_chat: None,
            chats: BTreeMap::new(),
            burst_window_ms: default_whatsapp_burst_window_ms(),
            progress_note_seconds: default_whatsapp_progress_note_seconds(),
            groups: vec![],
            require_mention: None,
            group_replies: None,
            max_media_bytes: default_whatsapp_max_media_bytes(),
            transcription: HostWhatsAppTranscriptionConfig::default(),
            phone_number_id: None,
            graph_api_version: default_whatsapp_graph_api_version(),
            access_token_env: default_whatsapp_access_token_env(),
            app_secret_env: default_whatsapp_app_secret_env(),
            verify_token_env: default_whatsapp_verify_token_env(),
            verify_token: None,
            roles: BTreeMap::new(),
            default_group_role: HostWhatsAppRole::Friend,
            default_allowlist_role: HostWhatsAppRole::Friend,
        }
    }
}

impl Default for HostTelegramConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bot_token: None,
            owner_chat_id: None,
            poll_timeout_seconds: default_telegram_poll_timeout_seconds(),
        }
    }
}

/// Resolve a path from a config file. Absolute paths stay unchanged; relative
/// paths are joined onto `root` (the directory that contains the config file).
pub fn resolve_against_root(path: &Path, root: &Path) -> PathBuf {
    if path.as_os_str().is_empty() {
        return root.to_path_buf();
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

impl HostConfig {
    /// Make every relative filesystem path in this config live under `root`.
    pub fn resolve_relative_paths(&mut self, root: &Path) {
        self.firecracker.kernel_path = resolve_against_root(&self.firecracker.kernel_path, root);
        self.firecracker.rootfs_path = resolve_against_root(&self.firecracker.rootfs_path, root);
        self.firecracker.api_socket_dir =
            resolve_against_root(&self.firecracker.api_socket_dir, root);
        if let Some(path) = &self.firecracker.vsock_uds_dir {
            self.firecracker.vsock_uds_dir = Some(resolve_against_root(path, root));
        }
        if let Some(path) = &self.sandbox.guest_bin {
            self.sandbox.guest_bin = Some(resolve_against_root(path, root));
        }
        self.storage.users_root = resolve_against_root(&self.storage.users_root, root);
        if let Some(path) = &self.daemon.pid_file {
            self.daemon.pid_file = Some(resolve_against_root(path, root));
        }
        if let Some(path) = &self.daemon.log_file {
            self.daemon.log_file = Some(resolve_against_root(path, root));
        }
        self.farm.manifests_dir = resolve_against_root(&self.farm.manifests_dir, root);
        self.credentials.store = resolve_against_root(&self.credentials.store, root);
        self.skills.extra_dirs = self
            .skills
            .extra_dirs
            .iter()
            .map(|path| resolve_against_root(path, root))
            .collect();
        let session_dir = PathBuf::from(&self.whatsapp.session_dir);
        self.whatsapp.session_dir = resolve_against_root(&session_dir, root)
            .to_string_lossy()
            .into_owned();
    }

    pub fn default_for_local(users_root: PathBuf) -> Self {
        Self {
            server: HostServerConfig {
                bind: "127.0.0.1".to_string(),
                port: 9938,
            },
            ui: HostUiConfig::default(),
            firecracker: HostFirecrackerConfig {
                enabled: false,
                enable_network: default_firecracker_network(),
                kernel_path: PathBuf::from("kernels/vmlinux"),
                rootfs_path: PathBuf::from("rootfs/ironclaw.ext4"),
                api_socket_dir: PathBuf::from("/tmp/ironclaw-fc"),
                vsock_uds_dir: Some(PathBuf::from("/tmp/ironclaw/vsock")),
                vsock_port: Some(5000),
                vcpus: default_vcpus(),
                memory_mib: default_memory_mib(),
                disk_quota_mb: default_disk_quota_mb(),
            },
            storage: HostStorageConfig { users_root },
            llm: HostLlmConfig {
                model: "gpt-5-mini".to_string(),
                base_url: "https://api.openai.com/v1".to_string(),
                api: HostLlmApi::Responses,
                vision: true,
            },
            telegram: HostTelegramConfig::default(),
            whatsapp: HostWhatsAppConfig::default(),
            execution_mode: HostExecutionMode::Auto,
            idle_timeout_minutes: default_idle_timeout_minutes(),
            log_level: default_log_level(),
            daemon: HostDaemonConfig::default(),
            gateway: HostGatewayConfig::default(),
            security: HostSecurityConfig::default(),
            farm: HostFarmConfig::default(),
            sandbox: HostSandboxConfig::default(),
            traces: HostTracesConfig::default(),
            assistant: HostAssistantConfig::default(),
            credentials: HostCredentialsConfig::default(),
            permissions: HostPermissionsConfig::default(),
            computer: HostComputerConfig::default(),
            memory: HostMemoryConfig::default(),
            skills: HostSkillsConfig::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostFarmConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_agent_manifests_dir")]
    pub manifests_dir: PathBuf,
    #[serde(default)]
    pub public_base_url: Option<String>,
    /// Agent selected when an interactive channel first opens. Channels may
    /// subsequently switch to another registered agent.
    #[serde(default)]
    pub entry_agent: Option<String>,
    /// Maps logical MCP credential names to environment-variable names. The
    /// environment value is read only at invocation time and is never sent to
    /// an agent guest.
    #[serde(default)]
    pub mcp_credential_env: std::collections::BTreeMap<String, String>,
    /// Farm-wide marketplace allowlist. Empty means every listing is eligible
    /// unless denied or restricted by the listing itself.
    #[serde(default)]
    pub marketplace_allow: Vec<String>,
    /// Farm-wide marketplace denylist. These listing ids cannot be installed.
    #[serde(default)]
    pub marketplace_deny: Vec<String>,
}

fn default_agent_manifests_dir() -> PathBuf {
    PathBuf::from("agents")
}

impl Default for HostFarmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            manifests_dir: default_agent_manifests_dir(),
            public_base_url: None,
            entry_agent: None,
            mcp_credential_env: std::collections::BTreeMap::new(),
            marketplace_allow: Vec::new(),
            marketplace_deny: Vec::new(),
        }
    }
}

/// Delivery channel used for proactive owner-facing assistant messages.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostAssistantDeliveryChannel {
    #[serde(rename = "whatsapp")]
    WhatsApp,
    #[serde(rename = "telegram")]
    Telegram,
}

impl HostAssistantDeliveryChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WhatsApp => "whatsapp",
            Self::Telegram => "telegram",
        }
    }
}

fn default_assistant_persona() -> String {
    "chief_of_staff".to_string()
}

fn default_owner_timezone() -> String {
    "UTC".to_string()
}

fn default_morning_brief_time() -> String {
    "08:00".to_string()
}

fn default_evening_wrap_time() -> String {
    "18:00".to_string()
}

/// Configurable preset for a host-side agent routine. `time` is local wall
/// time in the owner's configured IANA timezone, in `HH:MM` form.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct HostAssistantRoutinePresetConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_morning_brief_time")]
    pub time: String,
    /// Optional replacement for the built-in prompt. The built-in prompts are
    /// deliberately operational and reference the owner's mail, calendar, and
    /// open follow-ups through the host tools available to the assistant.
    #[serde(default)]
    pub prompt: Option<String>,
}

impl Default for HostAssistantRoutinePresetConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            time: default_morning_brief_time(),
            prompt: None,
        }
    }
}

fn default_evening_wrap_preset() -> HostAssistantRoutinePresetConfig {
    HostAssistantRoutinePresetConfig {
        enabled: false,
        time: default_evening_wrap_time(),
        prompt: None,
    }
}

/// `[assistant.heartbeat]`: every `interval_minutes` within the active
/// window the assistant reviews the owner's check-in list (HEARTBEAT.md in its
/// workspace) and messages the owner only if something needs attention.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct HostAssistantHeartbeatConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_heartbeat_interval_minutes")]
    pub interval_minutes: u64,
    /// Owner-local `HH:MM` at which check-ins start each day.
    #[serde(default = "default_heartbeat_active_from")]
    pub active_from: String,
    /// Owner-local `HH:MM` after which check-ins stop for the day.
    #[serde(default = "default_heartbeat_active_until")]
    pub active_until: String,
    /// Skip a check-in while the owner is mid-conversation.
    #[serde(default = "default_heartbeat_skip_if_active_minutes")]
    pub skip_if_owner_active_minutes: u64,
}

impl Default for HostAssistantHeartbeatConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_minutes: default_heartbeat_interval_minutes(),
            active_from: default_heartbeat_active_from(),
            active_until: default_heartbeat_active_until(),
            skip_if_owner_active_minutes: default_heartbeat_skip_if_active_minutes(),
        }
    }
}

fn default_heartbeat_interval_minutes() -> u64 {
    30
}

fn default_heartbeat_active_from() -> String {
    "08:00".to_string()
}

fn default_heartbeat_active_until() -> String {
    "22:30".to_string()
}

fn default_heartbeat_skip_if_active_minutes() -> u64 {
    10
}

/// `[memory]`: how conversations turn into long-term memory.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct HostMemoryConfig {
    /// After every few owner messages, have the model pull durable facts
    /// (people, preferences, projects, plans) out of the conversation.
    #[serde(default = "default_true")]
    pub auto_extract: bool,
    /// Owner messages between extraction passes.
    #[serde(default = "default_memory_extract_every")]
    pub extract_every_messages: usize,
    /// Summarize chat history that falls out of the recent-turn window
    /// instead of dropping it.
    #[serde(default = "default_true")]
    pub summarize_old_turns: bool,
}

impl Default for HostMemoryConfig {
    fn default() -> Self {
        Self {
            auto_extract: true,
            extract_every_messages: default_memory_extract_every(),
            summarize_old_turns: true,
        }
    }
}

fn default_memory_extract_every() -> usize {
    4
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct HostAssistantRoutinesConfig {
    pub morning_brief: HostAssistantRoutinePresetConfig,
    pub evening_wrap: HostAssistantRoutinePresetConfig,
}

impl<'de> Deserialize<'de> for HostAssistantRoutinesConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawPreset {
            #[serde(default)]
            enabled: bool,
            #[serde(default)]
            time: Option<String>,
            #[serde(default)]
            prompt: Option<String>,
        }

        #[derive(Default, Deserialize)]
        struct RawRoutines {
            #[serde(default)]
            morning_brief: Option<RawPreset>,
            #[serde(default)]
            evening_wrap: Option<RawPreset>,
        }

        fn preset(raw: Option<RawPreset>, default_time: &str) -> HostAssistantRoutinePresetConfig {
            let raw = raw.unwrap_or(RawPreset {
                enabled: false,
                time: None,
                prompt: None,
            });
            HostAssistantRoutinePresetConfig {
                enabled: raw.enabled,
                time: raw.time.unwrap_or_else(|| default_time.to_string()),
                prompt: raw.prompt,
            }
        }

        let raw = RawRoutines::deserialize(deserializer)?;
        Ok(Self {
            morning_brief: preset(raw.morning_brief, &default_morning_brief_time()),
            evening_wrap: preset(raw.evening_wrap, &default_evening_wrap_time()),
        })
    }
}

impl Default for HostAssistantRoutinesConfig {
    fn default() -> Self {
        Self {
            morning_brief: HostAssistantRoutinePresetConfig::default(),
            evening_wrap: default_evening_wrap_preset(),
        }
    }
}

/// Personal-assistant configuration owned by the host operator.
///
/// Personalization, proactive routines, follow-ups, and MCP grants here apply
/// only to the configured channel assistant identity. They intentionally live
/// in the host config, not in an agent manifest, because they also select
/// host-held credentials, delivery policy, and side-effect policy.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostAssistantConfig {
    /// Agent identity used on owner channels. When omitted, `farm.entry_agent`
    /// is used if present, otherwise the historic `owner` identity is used.
    #[serde(default)]
    pub agent: Option<String>,
    /// Owner-only assistant persona. The default is `chief_of_staff`; `none`
    /// disables persona injection without disabling MCP or host tools.
    #[serde(default = "default_assistant_persona")]
    pub persona: String,
    #[serde(default)]
    pub owner_name: Option<String>,
    /// IANA timezone used for prompt rendering, routine cron evaluation, and
    /// user-visible dates. Examples: `Asia/Kolkata`, `America/New_York`.
    #[serde(default = "default_owner_timezone")]
    pub timezone: String,
    /// Free-form working-hours policy, for example `Mon-Fri 09:00-18:00`.
    #[serde(default)]
    pub working_hours: String,
    #[serde(default)]
    pub priorities: Vec<String>,
    #[serde(default)]
    pub vip_contacts: Vec<String>,
    /// Additional owner-written standing instructions for the persona.
    #[serde(default)]
    pub instructions: String,
    /// Preferred proactive delivery channel. When unset, running WhatsApp and
    /// Telegram owner channels share a serialized durable outbox, so exactly
    /// one running channel delivers each notification.
    #[serde(default)]
    pub delivery_channel: Option<HostAssistantDeliveryChannel>,
    #[serde(default)]
    pub routines: HostAssistantRoutinesConfig,
    /// Periodic background check-ins that message the owner only when
    /// something needs attention.
    #[serde(default)]
    pub heartbeat: HostAssistantHeartbeatConfig,
    /// MCP servers available to the personal assistant. TOML uses
    /// `[[assistant.mcp]]` entries.
    #[serde(default)]
    pub mcp: Vec<HostMcpGrant>,
}

impl Default for HostAssistantConfig {
    fn default() -> Self {
        Self {
            agent: None,
            persona: default_assistant_persona(),
            owner_name: None,
            timezone: default_owner_timezone(),
            working_hours: String::new(),
            priorities: Vec::new(),
            vip_contacts: Vec::new(),
            instructions: String::new(),
            delivery_channel: None,
            routines: HostAssistantRoutinesConfig::default(),
            heartbeat: HostAssistantHeartbeatConfig::default(),
            mcp: Vec::new(),
        }
    }
}

impl HostAssistantConfig {
    /// Whether any explicit personal-assistant configuration is present. The
    /// persona default itself does not count: this keeps team/farm deployments
    /// that never configure `[assistant]` on their legacy shared identity.
    pub fn owner_features_configured(&self) -> bool {
        self.agent.is_some()
            || !self.mcp.is_empty()
            || self.owner_name.is_some()
            || self.timezone.trim() != default_owner_timezone()
            || !self.working_hours.trim().is_empty()
            || !self.priorities.is_empty()
            || !self.vip_contacts.is_empty()
            || !self.instructions.trim().is_empty()
            || self.delivery_channel.is_some()
            || self.routines.morning_brief.enabled
            || self.routines.morning_brief.prompt.is_some()
            || self.routines.evening_wrap.enabled
            || self.routines.evening_wrap.prompt.is_some()
    }

    pub fn persona_enabled(&self) -> bool {
        !self.persona.trim().eq_ignore_ascii_case("none")
    }

    pub fn validate_personalization(&self) -> Result<(), String> {
        if let Some(agent) = self.agent.as_deref() {
            let agent = agent.trim();
            if agent.is_empty() {
                return Err("assistant agent must be non-empty when configured".to_string());
            }
            if agent.starts_with("whatsapp-contact-") {
                return Err(
                    "assistant agent must not use the reserved whatsapp-contact-* identity namespace"
                        .to_string(),
                );
            }
        }
        if !matches!(self.persona.trim(), "chief_of_staff" | "none") {
            return Err(format!(
                "assistant persona must be chief_of_staff or none, got {}",
                self.persona
            ));
        }
        if self.timezone.trim().is_empty() {
            return Err("assistant timezone must be non-empty".to_string());
        }
        validate_routine_time("morning_brief", &self.routines.morning_brief.time)?;
        validate_routine_time("evening_wrap", &self.routines.evening_wrap.time)?;
        Ok(())
    }
}

fn validate_routine_time(name: &str, value: &str) -> Result<(), String> {
    let mut parts = value.split(':');
    let valid = match (parts.next(), parts.next(), parts.next()) {
        (Some(hour), Some(minute), None) => {
            hour.len() == 2
                && minute.len() == 2
                && hour.bytes().all(|byte| byte.is_ascii_digit())
                && minute.bytes().all(|byte| byte.is_ascii_digit())
                && hour.parse::<u32>().is_ok_and(|hour| hour < 24)
                && minute.parse::<u32>().is_ok_and(|minute| minute < 60)
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(format!(
            "assistant routine {name} time must be HH:MM, got {value}"
        ))
    }
}

/// Host-controlled MCP access for the personal assistant.
///
/// `tools` is the exhaustive allowlist. Every allowlisted tool must also be
/// classified exactly once: `read_only` tools execute directly, while `confirm`
/// tools are parked for explicit user approval. A tool may not appear in both
/// lists. This fail-closed classification prevents an unreviewed write tool
/// from becoming direct merely because it was omitted from `confirm`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct HostMcpGrant {
    pub id: String,
    pub server: String,
    #[serde(default = "default_host_mcp_protocol_version")]
    pub protocol_version: String,
    /// Logical credential resolved by the host credential broker or the static
    /// environment mapping. Never put a token in the config file.
    #[serde(default)]
    pub credential: Option<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub resources: Vec<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub data_classes: Vec<String>,
    /// Side-effecting tools that execute only after a user-ingressed
    /// `YES <code>` confirmation.
    #[serde(default)]
    pub confirm: Vec<String>,
    /// Read-only tools that may execute directly. Every entry in `tools` must
    /// appear either here or in `confirm`.
    #[serde(default, alias = "readonly")]
    pub read_only: Vec<String>,
}

fn default_host_mcp_protocol_version() -> String {
    "2025-06-18".to_string()
}

fn is_secure_mcp_server_url(server: &str) -> bool {
    let Ok(url) = url::Url::parse(server) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    match url.scheme() {
        "https" => true,
        "http" => match url.host() {
            Some(url::Host::Ipv4(address)) => address.is_loopback(),
            Some(url::Host::Ipv6(address)) => address.is_loopback(),
            Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            _ => false,
        },
        _ => false,
    }
}

impl HostMcpGrant {
    pub fn validate(&self) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err("assistant MCP grant id must be non-empty".to_string());
        }
        if self.server.trim().is_empty() {
            return Err(format!(
                "assistant MCP grant {} server must be non-empty",
                self.id
            ));
        }
        if !is_secure_mcp_server_url(&self.server) {
            return Err(format!(
                "assistant MCP grant {} server must use HTTPS (HTTP is allowed only for loopback)",
                self.id
            ));
        }
        if self.protocol_version.trim().is_empty() {
            return Err(format!(
                "assistant MCP grant {} protocol_version must be non-empty",
                self.id
            ));
        }
        if self
            .credential
            .as_deref()
            .is_some_and(|credential| credential.trim().is_empty())
        {
            return Err(format!(
                "assistant MCP grant {} credential must be non-empty when present",
                self.id
            ));
        }
        if self.tools.is_empty() {
            return Err(format!(
                "assistant MCP grant {} must allowlist at least one tool",
                self.id
            ));
        }
        validate_unique(&self.id, "tools", &self.tools)?;
        validate_unique(&self.id, "confirm", &self.confirm)?;
        validate_unique(&self.id, "read_only", &self.read_only)?;
        for tool in &self.confirm {
            if tool.trim().is_empty() || !self.tools.iter().any(|allowed| allowed == tool) {
                return Err(format!(
                    "assistant MCP grant {} confirm tool {} is not in its tools allowlist",
                    self.id, tool
                ));
            }
            if self.read_only.iter().any(|read_only| read_only == tool) {
                return Err(format!(
                    "assistant MCP grant {} tool {} cannot be both confirm and read_only",
                    self.id, tool
                ));
            }
        }
        for tool in &self.read_only {
            if tool.trim().is_empty() || !self.tools.iter().any(|allowed| allowed == tool) {
                return Err(format!(
                    "assistant MCP grant {} read_only tool {} is not in its tools allowlist",
                    self.id, tool
                ));
            }
        }
        for tool in &self.tools {
            if tool.trim().is_empty() {
                return Err(format!(
                    "assistant MCP grant {} contains an empty tool name",
                    self.id
                ));
            }
            if !self.confirm.iter().any(|candidate| candidate == tool)
                && !self.read_only.iter().any(|candidate| candidate == tool)
            {
                return Err(format!(
                    "assistant MCP grant {} tool {} must be classified as confirm or read_only",
                    self.id, tool
                ));
            }
        }
        Ok(())
    }

    pub fn requires_confirmation(&self, tool: &str) -> bool {
        self.confirm.iter().any(|candidate| candidate == tool)
    }
}

fn validate_unique(grant_id: &str, field: &str, values: &[String]) -> Result<(), String> {
    let mut seen = std::collections::BTreeSet::new();
    for value in values {
        if !seen.insert(value) {
            return Err(format!(
                "assistant MCP grant {grant_id} has duplicate {field} entry {value}"
            ));
        }
    }
    Ok(())
}

/// Host-local credential broker configuration.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostCredentialsConfig {
    /// OAuth credential store. Relative paths resolve against the config home.
    /// The daemon writes it atomically with owner-only permissions.
    #[serde(default = "default_credential_store")]
    pub store: PathBuf,
}

fn default_credential_store() -> PathBuf {
    PathBuf::from("credentials/oauth.json")
}

impl Default for HostCredentialsConfig {
    fn default() -> Self {
        Self {
            store: default_credential_store(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HostGatewayConfig {
    #[serde(default)]
    pub pairing: HostGatewayPairingConfig,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostGatewayPairingConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(
        default = "default_gateway_pairing_otp_expiry_seconds",
        alias = "otpExpirySeconds"
    )]
    pub otp_expiry_seconds: u64,
}

fn default_gateway_pairing_otp_expiry_seconds() -> u64 {
    300
}

impl Default for HostGatewayPairingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            otp_expiry_seconds: default_gateway_pairing_otp_expiry_seconds(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HostSecurityConfig {
    #[serde(default)]
    pub allowed_channels: Vec<String>,
    #[serde(default)]
    pub webhook_secret: String,
    #[serde(default)]
    pub rate_limit: HostRateLimitConfig,
    #[serde(default)]
    pub network: HostNetworkConfig,
    #[serde(default)]
    pub control_plane: HostControlPlaneConfig,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HostControlPlaneConfig {
    /// Require an authenticated principal for control-plane REST and WebSocket access.
    #[serde(default)]
    pub enabled: bool,
    /// Static principals whose bearer tokens are loaded from host environment variables.
    #[serde(default)]
    pub principals: Vec<HostControlPlanePrincipalConfig>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostControlPlanePrincipalConfig {
    pub id: String,
    pub organization_id: String,
    pub role: HostControlPlaneRole,
    pub token_env: String,
    /// Agent identity used as the requester for tasks created by this principal.
    pub default_agent: String,
    /// Agents visible to this principal. Administrators may use an empty list for all agents.
    #[serde(default)]
    pub allowed_agents: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostControlPlaneRole {
    Admin,
    Operator,
    Viewer,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HostNetworkConfig {
    /// Domains allowed for network access from generated code.
    /// Empty list means all domains are allowed.
    #[serde(default)]
    pub allowed_domains: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostRateLimitConfig {
    #[serde(default = "default_requests_per_minute")]
    pub requests_per_minute: u32,
    #[serde(default = "default_requests_per_hour")]
    pub requests_per_hour: u32,
    #[serde(default)]
    pub cost_per_day_cap: u64,
}

fn default_requests_per_minute() -> u32 {
    60
}

fn default_requests_per_hour() -> u32 {
    10_000
}

impl Default for HostRateLimitConfig {
    fn default() -> Self {
        Self {
            requests_per_minute: default_requests_per_minute(),
            requests_per_hour: default_requests_per_hour(),
            cost_per_day_cap: 0,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GuestConfig {
    pub default_agent: String,
    pub tools: GuestToolsConfig,
    #[serde(default)]
    pub browser: GuestBrowserConfig,
    pub indexing: GuestIndexingConfig,
    pub scheduler: GuestSchedulerConfig,
    #[serde(default = "default_log_level")]
    pub log_level: LogLevel,
    #[serde(default)]
    pub execution: GuestExecutionConfig,
    #[serde(default)]
    pub network: GuestNetworkConfig,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GuestExecutionConfig {
    /// Timeout in seconds for code execution.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u32,
    /// Deprecated compatibility field. The native tool loop now runs until completion.
    #[serde(default = "default_max_tool_iterations")]
    pub max_tool_iterations: u8,
}

fn default_timeout_secs() -> u32 {
    30
}

fn default_max_tool_iterations() -> u8 {
    8
}

impl Default for GuestExecutionConfig {
    fn default() -> Self {
        Self {
            timeout_secs: default_timeout_secs(),
            max_tool_iterations: default_max_tool_iterations(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct GuestNetworkConfig {
    /// Domains allowed for network access from generated code.
    /// Empty list means all domains are allowed.
    #[serde(default)]
    pub allowed_domains: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GuestToolsConfig {
    pub allow_bash: bool,
    pub allow_file: bool,
    #[serde(default)]
    pub allow_browser: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GuestBrowserConfig {
    #[serde(default)]
    pub binary_path: Option<PathBuf>,
    #[serde(default = "default_browser_headless")]
    pub headless: bool,
    #[serde(default = "default_browser_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    #[serde(default = "default_browser_max_memory_mb")]
    pub max_memory_mb: u64,
    #[serde(default = "default_browser_max_cpu_seconds")]
    pub max_cpu_seconds: u64,
}

fn default_browser_headless() -> bool {
    true
}

fn default_browser_timeout_ms() -> u64 {
    30_000
}

fn default_browser_max_memory_mb() -> u64 {
    512
}

fn default_browser_max_cpu_seconds() -> u64 {
    20
}

impl Default for GuestBrowserConfig {
    fn default() -> Self {
        Self {
            binary_path: None,
            headless: default_browser_headless(),
            timeout_ms: default_browser_timeout_ms(),
            allowed_domains: Vec::new(),
            max_memory_mb: default_browser_max_memory_mb(),
            max_cpu_seconds: default_browser_max_cpu_seconds(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GuestIndexingConfig {
    #[serde(default = "default_max_chunk_bytes")]
    pub max_chunk_bytes: usize,
    #[serde(default = "default_embedding_model", alias = "embedding_model_name")]
    pub embedding_model: String,
    #[serde(default = "default_vector_weight", alias = "semantic_weight")]
    pub vector_weight: f32,
    #[serde(default = "default_keyword_weight", alias = "lexical_weight")]
    pub keyword_weight: f32,
    #[serde(default = "default_embedding_cache_size")]
    pub embedding_cache_size: usize,
}

fn default_max_chunk_bytes() -> usize {
    2048
}

fn default_embedding_model() -> String {
    "text-embedding-3-small".to_string()
}

fn default_vector_weight() -> f32 {
    0.7
}

fn default_keyword_weight() -> f32 {
    0.3
}

fn default_embedding_cache_size() -> usize {
    1000
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GuestSchedulerConfig {
    pub jobs_path: PathBuf,
}

impl Default for GuestConfig {
    fn default() -> Self {
        Self {
            default_agent: "default".to_string(),
            tools: GuestToolsConfig {
                allow_bash: false,
                allow_file: true,
                allow_browser: false,
            },
            browser: GuestBrowserConfig::default(),
            indexing: GuestIndexingConfig {
                max_chunk_bytes: default_max_chunk_bytes(),
                embedding_model: default_embedding_model(),
                vector_weight: default_vector_weight(),
                keyword_weight: default_keyword_weight(),
                embedding_cache_size: default_embedding_cache_size(),
            },
            scheduler: GuestSchedulerConfig {
                jobs_path: PathBuf::from("/mnt/brain/cron/jobs.toml"),
            },
            log_level: default_log_level(),
            execution: GuestExecutionConfig::default(),
            network: GuestNetworkConfig::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AgentProfile {
    pub name: String,
    pub persona_path: PathBuf,
    pub model_provider: String,
    pub model_name: String,
    pub tool_permissions: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct JobsConfig {
    pub jobs: Vec<JobDefinition>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct JobDefinition {
    pub id: String,
    pub schedule: String,
    pub description: Option<String>,
    pub task: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engineering_team_telegram_config_is_valid() {
        let config: HostConfig = toml::from_str(include_str!(
            "../../../configs/ironclawd.engineering-team.telegram.toml"
        ))
        .expect("engineering team config");
        assert!(config.farm.enabled);
        assert_eq!(config.farm.entry_agent.as_deref(), Some("product-manager"));
        assert!(config.telegram.enabled);
        assert_eq!(config.execution_mode, HostExecutionMode::GuestTools);
    }

    #[test]
    fn whatsapp_example_config_is_valid() {
        let config: HostConfig =
            toml::from_str(include_str!("../../../configs/ironclawd.whatsapp.toml"))
                .expect("whatsapp example config");
        assert!(config.whatsapp.enabled);
        assert!(config.whatsapp.self_chat_enabled);
        assert!(config.whatsapp.groups.is_empty());
        assert_eq!(
            config.whatsapp.effective_group_replies(),
            WhatsAppGroupReplies::Smart
        );
        let legacy = HostWhatsAppConfig {
            require_mention: Some(true),
            ..Default::default()
        };
        assert_eq!(
            legacy.effective_group_replies(),
            WhatsAppGroupReplies::Mention
        );
        assert_eq!(
            HostWhatsAppConfig::default().effective_group_replies(),
            WhatsAppGroupReplies::Smart
        );
        assert_eq!(config.whatsapp.max_media_bytes, 8 * 1024 * 1024);
        assert!(config.whatsapp.transcription.base_url.is_empty());
        assert_eq!(config.whatsapp.transcription.model, "whisper-1");
        assert_eq!(config.whatsapp.transcription.api_key_env, "OPENAI_API_KEY");
    }

    #[test]
    fn whatsapp_existing_config_defaults_to_linked_device() {
        let config: HostConfig =
            toml::from_str(include_str!("../../../configs/ironclawd.whatsapp.toml"))
                .expect("existing whatsapp config");
        assert!(config.whatsapp.enabled);
        assert_eq!(config.whatsapp.provider, HostWhatsAppProvider::LinkedDevice);
    }

    #[test]
    fn whatsapp_roles_and_host_permissions_have_safe_backwards_compatible_defaults() {
        let config: HostConfig =
            toml::from_str(include_str!("../../../configs/ironclawd.whatsapp.toml"))
                .expect("existing whatsapp config");
        assert!(config.whatsapp.roles.is_empty());
        assert_eq!(config.whatsapp.default_group_role, HostWhatsAppRole::Friend);
        assert_eq!(
            config.whatsapp.default_allowlist_role,
            HostWhatsAppRole::Friend
        );
        assert!(!config.permissions.owner_unrestricted_host);
        assert_eq!(config.permissions.owner_command_timeout_seconds, 120);
        assert!(!config.permissions.owner_allow_network_commands);
        assert!(config.permissions.owner_extra_read_dirs.is_empty());
        assert!(config.permissions.owner_extra_write_dirs.is_empty());
        assert!(!config.permissions.owner_subagents_enabled);
        assert!(!config.permissions.non_owner_allow_bash);
        assert!(config.skills.enabled);
        assert!(config.skills.extra_dirs.is_empty());
    }

    #[test]
    fn skills_config_deserializes_and_resolves_extra_dirs() {
        let mut config = HostConfig::default_for_local(PathBuf::from("/tmp/ironclaw-test-users"));
        assert!(config.skills.enabled);
        assert!(config.skills.extra_dirs.is_empty());
        config.skills = toml::from_str(
            r#"
enabled = true
extra_dirs = ["skills-extra", "/opt/ironclaw-skills"]
"#,
        )
        .expect("skills config");
        config.resolve_relative_paths(Path::new("/opt/ironclaw-home"));
        assert_eq!(
            config.skills.extra_dirs,
            vec![
                PathBuf::from("/opt/ironclaw-home/skills-extra"),
                PathBuf::from("/opt/ironclaw-skills")
            ]
        );

        config.skills = toml::from_str("enabled = false").expect("disabled skills config");
        assert!(!config.skills.enabled);
        assert!(config.skills.extra_dirs.is_empty());
    }

    #[test]
    fn whatsapp_roles_and_host_permissions_deserialize_snake_case() {
        let mut config = HostConfig::default_for_local(PathBuf::from("/tmp/ironclaw-test-users"));
        let raw = r#"
default_group_role = "guest"
default_allowlist_role = "family"

[roles]
"15551234567" = "family"
"120363000000000000@g.us" = "guest"
"#;
        config.whatsapp = toml::from_str(raw).expect("whatsapp roles config");
        assert_eq!(config.whatsapp.default_group_role, HostWhatsAppRole::Guest);
        assert_eq!(
            config.whatsapp.default_allowlist_role,
            HostWhatsAppRole::Family
        );
        assert_eq!(
            config.whatsapp.roles.get("15551234567"),
            Some(&HostWhatsAppRole::Family)
        );

        config.permissions = toml::from_str(
            r#"
owner_unrestricted_host = true
owner_command_timeout_seconds = 45
owner_allow_network_commands = true
owner_extra_read_dirs = ["/opt/templates"]
owner_extra_write_dirs = ["/opt/output"]
owner_subagents_enabled = true
non_owner_allow_bash = true
"#,
        )
        .expect("permissions config");
        assert!(config.permissions.owner_unrestricted_host);
        assert_eq!(config.permissions.owner_command_timeout_seconds, 45);
        assert!(config.permissions.owner_allow_network_commands);
        assert_eq!(
            config.permissions.owner_extra_read_dirs,
            vec!["/opt/templates".to_string()]
        );
        assert_eq!(
            config.permissions.owner_extra_write_dirs,
            vec!["/opt/output".to_string()]
        );
        assert!(config.permissions.owner_subagents_enabled);
        assert!(config.permissions.non_owner_allow_bash);
    }

    #[test]
    fn whatsapp_cloud_config_is_valid() {
        let config: HostConfig = toml::from_str(include_str!(
            "../../../configs/ironclawd.whatsapp-cloud.toml"
        ))
        .expect("whatsapp cloud config");
        assert!(config.whatsapp.enabled);
        assert_eq!(config.whatsapp.provider, HostWhatsAppProvider::CloudApi);
        assert_eq!(config.whatsapp.graph_api_version, "v24.0");
        assert_eq!(config.whatsapp.access_token_env, "WHATSAPP_ACCESS_TOKEN");
        assert!(config.whatsapp.verify_token.is_none());
        assert!(config
            .security
            .allowed_channels
            .iter()
            .any(|channel| channel == "whatsapp"));
    }

    #[test]
    fn farm_loopback_config_is_valid() {
        let config: HostConfig =
            toml::from_str(include_str!("../../../configs/ironclawd.farm.toml"))
                .expect("farm config");
        assert!(config.farm.enabled);
        assert_eq!(config.farm.entry_agent.as_deref(), Some("product-manager"));
        assert!(!config.telegram.enabled);
        assert!(!config.security.control_plane.enabled);
        assert_eq!(config.server.bind, "127.0.0.1");
        assert_eq!(config.execution_mode, HostExecutionMode::GuestTools);
    }

    #[test]
    fn relative_paths_resolve_against_the_config_directory() {
        let mut config: HostConfig =
            toml::from_str(include_str!("../../../configs/ironclawd.farm.toml"))
                .expect("farm config");
        config.resolve_relative_paths(Path::new("/opt/ironclaw"));
        assert_eq!(
            config.storage.users_root,
            PathBuf::from("/opt/ironclaw/../data/farm/users")
        );
        assert_eq!(
            config.farm.manifests_dir,
            PathBuf::from("/opt/ironclaw/../examples/engineering-team/agents")
        );
        assert_eq!(
            config.firecracker.kernel_path,
            PathBuf::from("/opt/ironclaw/../kernels/firecracker/vmlinux-6.1.155.bin")
        );
        assert_eq!(
            config.firecracker.api_socket_dir,
            PathBuf::from("/tmp/ironclaw-farm/fc")
        );
        assert_eq!(
            config.daemon.pid_file.as_deref(),
            Some(Path::new("/tmp/ironclaw-farm/ironclawd.pid"))
        );
    }

    #[test]
    fn assistant_example_config_is_valid() {
        let config: HostConfig =
            toml::from_str(include_str!("../../../configs/ironclawd.assistant.toml"))
                .expect("assistant example config");
        assert_eq!(config.assistant.agent.as_deref(), Some("owner"));
        assert_eq!(config.assistant.mcp.len(), 1);
        let grant = &config.assistant.mcp[0];
        grant.validate().expect("assistant grant validates");
        assert!(grant.requires_confirmation("send_gmail_message"));
        assert!(!grant.requires_confirmation("search_gmail_messages"));
        config
            .assistant
            .validate_personalization()
            .expect("assistant personalization validates");
        assert_eq!(config.assistant.persona, "chief_of_staff");
        assert_eq!(config.assistant.timezone, "Asia/Kolkata");
        assert_eq!(
            config.assistant.delivery_channel,
            Some(HostAssistantDeliveryChannel::Telegram)
        );
        assert!(config.assistant.routines.morning_brief.enabled);
        assert!(config.assistant.routines.evening_wrap.enabled);
        assert_eq!(
            config.credentials.store,
            PathBuf::from("../data/assistant/credentials/oauth.json")
        );
    }

    #[test]
    fn whatsapp_chat_settings_match_any_id_format() {
        let config: HostWhatsAppConfig = toml::from_str(
            r#"
owner_numbers = ["+1 555-000-0001", "+15550000002"]

[chats]
"120363000000000001@g.us" = { name = "Family", replies = "mention" }
"+15551234567" = { instructions = "Be formal." }
"#,
        )
        .expect("chats parse");
        assert_eq!(
            config.group_replies_for("120363000000000001"),
            WhatsAppGroupReplies::Mention
        );
        assert_eq!(
            config.group_replies_for("120363000000000002@g.us"),
            WhatsAppGroupReplies::Smart
        );
        let chat = config
            .chat_settings(&["99@lid", "15551234567:4@s.whatsapp.net"])
            .expect("contact settings");
        assert_eq!(chat.instructions.as_deref(), Some("Be formal."));
        assert_eq!(config.home_number(), Some("+1 555-000-0001"));
        assert!(!same_whatsapp_id("", ""));
    }

    #[test]
    fn assistant_delivery_channel_accepts_channel_names() {
        #[derive(Deserialize)]
        struct Wrapper {
            delivery_channel: HostAssistantDeliveryChannel,
        }
        let whatsapp: Wrapper =
            toml::from_str(r#"delivery_channel = "whatsapp""#).expect("whatsapp delivery channel");
        assert_eq!(
            whatsapp.delivery_channel,
            HostAssistantDeliveryChannel::WhatsApp
        );
        let telegram: Wrapper =
            toml::from_str(r#"delivery_channel = "telegram""#).expect("telegram delivery channel");
        assert_eq!(
            telegram.delivery_channel,
            HostAssistantDeliveryChannel::Telegram
        );
    }

    #[test]
    fn assistant_routine_presets_have_distinct_default_times() {
        let routines: HostAssistantRoutinesConfig = toml::from_str(
            r#"
[morning_brief]
enabled = true

[evening_wrap]
enabled = true
"#,
        )
        .expect("routine config");
        assert_eq!(routines.morning_brief.time, "08:00");
        assert_eq!(routines.evening_wrap.time, "18:00");
    }

    #[test]
    fn assistant_grants_reject_empty_protocol_version_and_credential() {
        let mut grant = HostMcpGrant {
            id: "gmail".to_string(),
            server: "https://mcp.example.com/gmail".to_string(),
            protocol_version: " ".to_string(),
            credential: Some("gmail".to_string()),
            tools: vec!["search".to_string()],
            resources: Vec::new(),
            scopes: Vec::new(),
            data_classes: Vec::new(),
            confirm: Vec::new(),
            read_only: vec!["search".to_string()],
        };
        assert!(grant
            .validate()
            .expect_err("empty protocol version")
            .contains("protocol_version"));
        grant.protocol_version = "2025-06-18".to_string();
        grant.credential = Some(" ".to_string());
        assert!(grant
            .validate()
            .expect_err("empty credential")
            .contains("credential"));
    }

    #[test]
    fn assistant_grants_reject_confirm_tools_outside_the_allowlist() {
        let mut grant = HostMcpGrant {
            id: "gmail".to_string(),
            server: "https://mcp.example.com/gmail".to_string(),
            protocol_version: default_host_mcp_protocol_version(),
            credential: Some("gmail".to_string()),
            tools: vec!["search_messages".to_string()],
            resources: Vec::new(),
            scopes: Vec::new(),
            data_classes: Vec::new(),
            confirm: vec!["send_message".to_string()],
            read_only: Vec::new(),
        };
        assert!(grant
            .validate()
            .expect_err("confirm outside allowlist")
            .contains("not in its tools allowlist"));
        grant.confirm.clear();
        grant.read_only.push("delete_message".to_string());
        assert!(grant
            .validate()
            .expect_err("read_only outside allowlist")
            .contains("not in its tools allowlist"));
        grant.read_only.clear();
        assert!(grant
            .validate()
            .expect_err("unclassified tool rejected")
            .contains("must be classified as confirm or read_only"));
    }

    #[test]
    fn assistant_grants_reject_overlap_duplicates_and_remote_http() {
        let mut grant = HostMcpGrant {
            id: "gmail".to_string(),
            server: "http://mcp.example.com/gmail".to_string(),
            protocol_version: default_host_mcp_protocol_version(),
            credential: None,
            tools: vec!["search_messages".to_string(), "send_message".to_string()],
            resources: Vec::new(),
            scopes: Vec::new(),
            data_classes: Vec::new(),
            confirm: vec!["send_message".to_string()],
            read_only: vec!["send_message".to_string()],
        };
        assert!(grant
            .validate()
            .expect_err("remote http rejected")
            .contains("must use HTTPS"));
        grant.server = "https://mcp.example.com/gmail".to_string();
        assert!(grant
            .validate()
            .expect_err("overlap rejected")
            .contains("cannot be both confirm and read_only"));
        grant.read_only.clear();
        grant.tools.push("send_message".to_string());
        assert!(grant
            .validate()
            .expect_err("duplicates rejected")
            .contains("duplicate tools entry"));
    }

    #[test]
    fn assistant_grant_loopback_http_detection_cannot_be_spoofed() {
        fn valid(server: &str) -> bool {
            HostMcpGrant {
                id: "gmail".to_string(),
                server: server.to_string(),
                protocol_version: default_host_mcp_protocol_version(),
                credential: None,
                tools: vec!["search_messages".to_string()],
                resources: Vec::new(),
                scopes: Vec::new(),
                data_classes: Vec::new(),
                confirm: Vec::new(),
                read_only: vec!["search_messages".to_string()],
            }
            .validate()
            .is_ok()
        }

        assert!(valid("http://127.0.0.1:8080/mcp"));
        assert!(valid("http://localhost:8080/mcp"));
        assert!(valid("http://[::1]:8080/mcp"));
        assert!(valid("https://mcp.example.com/mcp"));
        assert!(!valid("http://127.0.0.1.evil.example/mcp"));
        assert!(!valid("http://localhost.evil.example/mcp"));
        assert!(!valid("http://evil.example@127.0.0.1/mcp"));
    }

    #[test]
    fn absolute_paths_are_left_alone() {
        assert_eq!(
            resolve_against_root(Path::new("/tmp/kernel"), Path::new("/home/me/ironclaw")),
            PathBuf::from("/tmp/kernel")
        );
        assert_eq!(
            resolve_against_root(Path::new("users"), Path::new("/home/me/ironclaw")),
            PathBuf::from("/home/me/ironclaw/users")
        );
    }
}
