use std::path::PathBuf;

use common::config::{HostConfig, HostWhatsAppRole};

use crate::host_tools::HostToolPolicy;
use crate::state::whatsapp_default_agent;

/// Resolve the configured trust role for a WhatsApp conversation.
///
/// `conversation_id` is the direct-chat or group JID used as the channel
/// conversation identity. Role keys may be stored as raw JIDs or as normalized
/// phone/LID/group keys.
pub(crate) fn resolve_whatsapp_role(
    config: &HostConfig,
    conversation_id: &str,
    is_self_chat: bool,
) -> HostWhatsAppRole {
    if is_self_chat {
        return HostWhatsAppRole::Owner;
    }

    let raw = conversation_id.trim();
    for (key, role) in &config.whatsapp.roles {
        if key.trim() == raw {
            return *role;
        }
    }

    let normalized = normalize_whatsapp_key(conversation_id);
    for (key, role) in &config.whatsapp.roles {
        if normalize_whatsapp_key(key) == normalized {
            return *role;
        }
    }

    if is_group_conversation(conversation_id) {
        config.whatsapp.default_group_role
    } else {
        config.whatsapp.default_allowlist_role
    }
}

/// Resolve the isolated agent identity used for a WhatsApp conversation.
///
/// Non-owner contacts and groups are isolated even when the personal assistant
/// has no MCP grants; channel trust must never silently fall back to owner.
pub(crate) fn agent_id_for_whatsapp(
    config: &HostConfig,
    conversation_id: &str,
    is_self_chat: bool,
) -> String {
    if resolve_whatsapp_role(config, conversation_id, is_self_chat) == HostWhatsAppRole::Owner {
        return whatsapp_default_agent(config);
    }

    let key = normalize_whatsapp_key(conversation_id);
    let key = if key.is_empty() {
        "unknown".to_string()
    } else {
        key
    };
    if is_group_conversation(conversation_id) {
        format!("whatsapp-group-{key}")
    } else {
        format!("whatsapp-contact-{key}")
    }
}

/// Construct the host-only execution policy for an agent identity.
///
/// Only the configured owner assistant can receive owner-configured host
/// privileges. WhatsApp contact/group identities receive the stricter
/// non-owner policy; other pre-existing agent identities retain the historic
/// sandboxed host-tool behavior.
pub(crate) fn host_tool_policy_for_agent(config: &HostConfig, agent_id: &str) -> HostToolPolicy {
    if agent_id == whatsapp_default_agent(config) {
        let permissions = &config.permissions;
        return HostToolPolicy {
            unrestricted_fs: permissions.owner_unrestricted_host,
            allow_bash: true,
            unrestricted_commands: permissions.owner_unrestricted_host,
            allow_network_commands: permissions.owner_allow_network_commands,
            command_timeout_seconds: permissions.owner_command_timeout_seconds,
            extra_read_dirs: permissions
                .owner_extra_read_dirs
                .iter()
                .map(PathBuf::from)
                .collect(),
            extra_write_dirs: permissions
                .owner_extra_write_dirs
                .iter()
                .map(PathBuf::from)
                .collect(),
        };
    }

    if agent_id.starts_with("whatsapp-contact-") || agent_id.starts_with("whatsapp-group-") {
        return HostToolPolicy {
            unrestricted_fs: false,
            allow_bash: config.permissions.non_owner_allow_bash,
            unrestricted_commands: false,
            allow_network_commands: false,
            command_timeout_seconds: 10,
            extra_read_dirs: Vec::new(),
            extra_write_dirs: Vec::new(),
        };
    }

    HostToolPolicy::sandboxed_default()
}

pub(crate) fn normalize_whatsapp_key(value: &str) -> String {
    value
        .split('@')
        .next()
        .unwrap_or(value)
        .split(':')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
        .take(96)
        .collect::<String>()
        .to_ascii_lowercase()
}

fn is_group_conversation(conversation_id: &str) -> bool {
    conversation_id
        .trim()
        .to_ascii_lowercase()
        .ends_with("@g.us")
}

#[cfg(test)]
mod tests {
    use super::{
        agent_id_for_whatsapp, host_tool_policy_for_agent, normalize_whatsapp_key,
        resolve_whatsapp_role,
    };
    use common::config::HostWhatsAppRole;

    fn test_config() -> common::config::HostConfig {
        let directory = tempfile::tempdir().expect("tempdir");
        let mut config =
            common::config::HostConfig::default_for_local(directory.path().join("users"));
        config.assistant.agent = Some("owner".to_string());
        config
    }

    #[test]
    fn self_chat_is_owner() {
        let config = test_config();
        assert_eq!(
            resolve_whatsapp_role(&config, "15550000000@s.whatsapp.net", true),
            HostWhatsAppRole::Owner
        );
        assert_eq!(
            agent_id_for_whatsapp(&config, "15550000000@s.whatsapp.net", true),
            "owner"
        );
    }

    #[test]
    fn contact_is_isolated_even_without_mcp_grants() {
        let mut config = test_config();
        config.assistant.mcp.clear();
        let contact = "15551234567:8@s.whatsapp.net";
        assert_eq!(
            resolve_whatsapp_role(&config, contact, false),
            HostWhatsAppRole::Friend
        );
        assert_eq!(
            agent_id_for_whatsapp(&config, contact, false),
            "whatsapp-contact-15551234567"
        );
    }

    #[test]
    fn group_without_explicit_role_uses_friend_default_not_owner() {
        let config = test_config();
        let group = "120363000000000000@g.us";
        assert_eq!(
            resolve_whatsapp_role(&config, group, false),
            HostWhatsAppRole::Friend
        );
        assert_eq!(
            agent_id_for_whatsapp(&config, group, false),
            "whatsapp-group-120363000000000000"
        );
    }

    #[test]
    fn explicit_roles_match_raw_normalized_and_group_keys() {
        let mut config = test_config();
        config
            .whatsapp
            .roles
            .insert("15551234567".to_string(), HostWhatsAppRole::Family);
        config.whatsapp.roles.insert(
            "120363000000000000@g.us".to_string(),
            HostWhatsAppRole::Guest,
        );
        config.whatsapp.roles.insert(
            "owner-contact@s.whatsapp.net".to_string(),
            HostWhatsAppRole::Owner,
        );

        assert_eq!(
            resolve_whatsapp_role(&config, "15551234567:8@s.whatsapp.net", false),
            HostWhatsAppRole::Family
        );
        assert_eq!(
            resolve_whatsapp_role(&config, "120363000000000000@g.us", false),
            HostWhatsAppRole::Guest
        );
        assert_eq!(
            agent_id_for_whatsapp(&config, "owner-contact@s.whatsapp.net", false),
            "owner"
        );

        config
            .whatsapp
            .roles
            .insert("15550000001".to_string(), HostWhatsAppRole::Friend);
        config.whatsapp.roles.insert(
            "15550000001@s.whatsapp.net".to_string(),
            HostWhatsAppRole::Family,
        );
        assert_eq!(
            resolve_whatsapp_role(&config, "15550000001@s.whatsapp.net", false),
            HostWhatsAppRole::Family
        );
    }

    #[test]
    fn owner_policy_uses_configured_permissions() {
        let mut config = test_config();
        config.permissions.owner_unrestricted_host = true;
        config.permissions.owner_command_timeout_seconds = 120;
        config.permissions.owner_allow_network_commands = true;
        config.permissions.owner_extra_read_dirs = vec!["/tmp/read-templates".to_string()];
        config.permissions.owner_extra_write_dirs = vec!["/tmp/write-output".to_string()];

        let policy = host_tool_policy_for_agent(&config, "owner");
        assert!(policy.unrestricted_fs);
        assert!(policy.unrestricted_commands);
        assert!(policy.allow_bash);
        assert!(policy.allow_network_commands);
        assert_eq!(policy.command_timeout_seconds, 120);
        assert_eq!(
            policy.extra_read_dirs,
            vec![std::path::PathBuf::from("/tmp/read-templates")]
        );
        assert_eq!(
            policy.extra_write_dirs,
            vec![std::path::PathBuf::from("/tmp/write-output")]
        );
    }

    #[test]
    fn non_owner_policy_is_sandboxed_and_bash_is_configurable() {
        let mut config = test_config();
        let denied = host_tool_policy_for_agent(&config, "whatsapp-contact-15551234567");
        assert!(!denied.allow_bash);
        assert!(!denied.unrestricted_fs);
        assert!(!denied.unrestricted_commands);
        assert_eq!(denied.command_timeout_seconds, 10);
        assert!(denied.extra_read_dirs.is_empty());
        assert!(denied.extra_write_dirs.is_empty());

        config.permissions.non_owner_allow_bash = true;
        let allowed = host_tool_policy_for_agent(&config, "whatsapp-group-120363000000000000");
        assert!(allowed.allow_bash);
        assert!(!allowed.unrestricted_commands);
    }

    #[test]
    fn unrelated_agent_identities_keep_historic_sandboxed_policy() {
        let config = test_config();
        let policy = host_tool_policy_for_agent(&config, "worker");
        assert_eq!(
            policy,
            crate::host_tools::HostToolPolicy::sandboxed_default()
        );
    }

    #[test]
    fn whatsapp_key_normalization_handles_devices_lids_and_punctuation() {
        assert_eq!(
            normalize_whatsapp_key("+15551234567:8@s.whatsapp.net"),
            "15551234567"
        );
        assert_eq!(
            normalize_whatsapp_key("1234567890abcdef@lid"),
            "1234567890abcdef"
        );
        assert_eq!(
            normalize_whatsapp_key("120363000000000000@g.us"),
            "120363000000000000"
        );
    }
}
