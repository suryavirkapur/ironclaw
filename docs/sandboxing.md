# Where agents run

An agent's own tools (shell, files, code, browser) run in the guest program `irowclaw`, away from
the host. There are two ways to isolate it:

| | Firecracker | bubblewrap |
|---|---|---|
| Boundary | a virtual machine with its own kernel | Linux namespaces, shared kernel |
| Needs | KVM, a kernel and a root filesystem image, TAP setup | the `bubblewrap` package (0.8 or newer) |
| CPU, memory and disk limits | yes | no |
| Network | optional | off unless `network = true` |

Prefer Firecracker for agents that handle untrusted input. Both use the same protocol and the same
host-side permission checks.

## bubblewrap

```bash
cargo install --path crates/ironclawd --locked
cargo install --path crates/irowclaw --locked
```

```toml
execution_mode = "guest_tools"

[firecracker]
enabled = false
# ...

[sandbox]
backend = "bubblewrap"
# guest_bin = "/path/to/irowclaw"  # default: next to ironclawd, then PATH
# network = false
```

`bash` is offered to agents only if the guest config named by `IROWCLAW_CONFIG` allows it, for
example `configs/irowclaw.allow-bash.toml`.

An agent sees the host's `/usr` read-only, an empty `/tmp`, and its own files at `/mnt/brain`, which
are kept in `<users_root>/<agent_id>/sandbox`. It does not see home directories, other agents, host
processes, or the daemon's environment. When its sandbox stops, everything it started stops too.
Its log is `<users_root>/<agent_id>/sandbox.log`.

With `network = true` an agent shares the host's network, including services listening only on
`127.0.0.1`.

The daemon refuses to start if the sandbox cannot be created. macOS and Windows have no backend yet.
