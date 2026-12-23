#!/usr/bin/env bash
# Install the personal assistant as a systemd user service, so it survives
# logouts, reboots, crashes and WhatsApp disconnects.
#
#   scripts/install-assistant-service.sh [path/to/ironclawd.toml]
#
# Rerun after changing the code: it rebuilds, reinstalls and restarts.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
config="$(realpath "${1:-$repo/data/assistant/ironclawd.local.toml}")"
bin="$HOME/.local/bin/ironclawd"
unit="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/ironclaw-assistant.service"

[[ -f "$config" ]] || { echo "config not found: $config" >&2; exit 1; }
[[ -f "$repo/.env" ]] || { echo "missing $repo/.env (needs OPENAI_API_KEY)" >&2; exit 1; }

cd "$repo"
cargo build --release --locked -p ironclawd -j "${JOBS:-6}"
# install(1) replaces the file, so a running daemon keeps its old binary.
install -Dm755 target/release/ironclawd "$bin"

mkdir -p "$(dirname "$unit")"
cat > "$unit" <<UNIT
[Unit]
Description=IronClaw personal assistant (WhatsApp)
StartLimitIntervalSec=0

[Service]
Type=simple
WorkingDirectory=$repo
EnvironmentFile=$repo/.env
Environment="PATH=$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
ExecStart="$bin" --config "$config"
Restart=always
RestartSec=10
TimeoutStopSec=30
# Jobs the assistant started in the background outlive a daemon restart.
KillMode=process

[Install]
WantedBy=default.target
UNIT

systemctl --user daemon-reload
systemctl --user enable ironclaw-assistant.service
systemctl --user restart ironclaw-assistant.service
systemctl --user --no-pager --lines=0 status ironclaw-assistant.service
echo "Logs: [daemon] log_file in $config, or: journalctl --user -u ironclaw-assistant"
