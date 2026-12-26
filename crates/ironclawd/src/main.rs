mod api;
mod assistant;
mod auth_transport;
mod channel;
mod computer;
mod confirmations;
mod daemon;
mod followups;
mod gateway;
mod harness_mcp;
mod heartbeat;
mod host_home;
mod host_planner;
mod host_runtime;
mod host_tools;
mod host_tools_impl;
mod llm_client;
mod mcp;
mod mcp_admin;
mod mcp_confirm;
mod memory_upkeep;
mod oauth;
mod owner_notifications;
mod permissions;
mod private_store;
mod routines;
mod settings;
mod settings_tools;
mod skills;
mod soul_guard;
mod startup;
mod state;
mod storage;
#[cfg(test)]
mod test_support;
mod traces;
mod vm;
mod web_tool;
mod websocket;
mod whatsapp;
mod whatsapp_cloud;
mod whatsapp_contacts;

use crate::gateway::run_gateway_cli;
use crate::startup::{resolve_pid_file, run_server, test_no_bind_enabled};
use crate::state::IronclawError;
use common::logging::{init_logging, LoggingConfig};

#[tokio::main]
async fn main() -> Result<(), IronclawError> {
    let cli = daemon::CliArgs::parse()?;
    if cli.help {
        daemon::print_usage();
        return Ok(());
    }

    let config_path = host_home::resolve_config_path(cli.config.as_deref())?;
    if cli.stop {
        let config = if config_path.exists() {
            Some(host_home::load_host_config_from_path(&config_path)?)
        } else {
            None
        };
        let pid_file = if let Some(path) = &cli.pid_file {
            path.clone()
        } else if let Some(config) = config.as_ref() {
            resolve_pid_file(&cli, config)?
        } else {
            daemon::default_runtime_dir()?.join("ironclawd.pid")
        };
        daemon::stop_daemon(&pid_file)?;
        return Ok(());
    }

    let prep = host_home::prepare_host_home(&config_path)?;
    if !test_no_bind_enabled() {
        host_home::print_prep(&prep);
    }
    let config = host_home::load_host_config_from_path(&prep.config_path)?;

    if cli.init {
        return Ok(());
    }

    if let Some(command) = cli.gateway_command.clone() {
        return run_gateway_cli(&config, command);
    }

    if let Some(command) = cli.auth_command.clone() {
        return oauth::run_auth_connect(&config, command)
            .await
            .map_err(IronclawError::new);
    }

    let pid_file = resolve_pid_file(&cli, &config)?;

    if cli.should_spawn_daemon() {
        daemon::spawn_daemon_child(&cli, &prep.config_path)?;
        return Ok(());
    }

    let _pid_file_guard =
        if cli.daemon_child || cli.pid_file.is_some() || config.daemon.pid_file.is_some() {
            Some(daemon::PidFileGuard::create(pid_file)?)
        } else {
            None
        };

    let logging = init_logging(LoggingConfig {
        level: config.log_level,
        log_file: config.daemon.log_file.clone(),
        rotate_keep: config.daemon.log_rotate_keep,
        rotate_max_bytes: config.daemon.log_rotate_max_bytes,
    })
    .map_err(|err| IronclawError::new(format!("logging init failed: {err}")))?;

    run_server(config, prep.config_path, logging).await
}
