//! Agent sandboxes without a VM: one bubblewrap container per agent (Linux).
//!
//! The guest is the same `irowclaw` program a microVM boots. It sees a
//! read-only `/usr`, its own `/mnt/brain`, and nothing else of the host: no
//! home directory, no other agents, no host processes, and no network unless
//! configured. It talks to the daemon over a Unix socket. Unlike a microVM it
//! shares the host kernel, and CPU and memory are not capped.

use crate::config::HostSandboxConfig;
use crate::firecracker::{VmConfig, VmError, VmInstance, VmManager};
use crate::stream_transport::StreamTransport;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

const GUEST_START_TIMEOUT: Duration = Duration::from_secs(15);
const GUEST_BIN: &str = "/opt/ironclaw/irowclaw";
const GUEST_CONFIG: &str = "/opt/ironclaw/irowclaw.toml";
const GUEST_SOCKET: &str = "/run/ironclaw.sock";

/// What programs under `/usr` need from `/etc`. Nothing here is personal.
const SYSTEM_FILES: [&str; 9] = [
    "/etc/alternatives",
    "/etc/ca-certificates",
    "/etc/crypto-policies",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/localtime",
    "/etc/pki/tls/certs",
    "/etc/ssl/certs",
];
const NETWORK_FILES: [&str; 3] = ["/etc/hosts", "/etc/nsswitch.conf", "/etc/resolv.conf"];

pub struct BubblewrapManager {
    bwrap: PathBuf,
    guest_bin: PathBuf,
    guest_config: PathBuf,
    network: bool,
    running: Mutex<HashMap<String, Child>>,
}

impl BubblewrapManager {
    /// Fails if this computer cannot run the sandbox, so a daemon never starts
    /// believing it has one.
    pub fn new(config: &HostSandboxConfig, guest_config: PathBuf) -> Result<Self, VmError> {
        let bwrap = find_program("bwrap").ok_or_else(|| {
            VmError::new("the bubblewrap sandbox needs `bwrap`; install the bubblewrap package")
        })?;
        let guest_bin = match &config.guest_bin {
            Some(path) => path.clone(),
            None => std::env::current_exe()
                .ok()
                .and_then(|daemon| Some(daemon.parent()?.join("irowclaw")))
                .filter(|path| path.is_file())
                .or_else(|| find_program("irowclaw"))
                .ok_or_else(|| {
                    VmError::new(
                        "the bubblewrap sandbox needs the guest program: install `irowclaw` next to ironclawd or set [sandbox] guest_bin",
                    )
                })?,
        };
        if !guest_bin.is_file() {
            return Err(VmError::new(format!(
                "sandbox guest program not found: {}",
                guest_bin.display()
            )));
        }
        let manager = Self {
            bwrap,
            guest_bin,
            guest_config,
            network: config.network,
            running: Mutex::new(HashMap::new()),
        };
        let probe = std::process::Command::new(&manager.bwrap)
            .args(manager.isolation())
            .args(["--", "/usr/bin/true"])
            .output()
            .map_err(|err| VmError::new(format!("bwrap could not be started: {err}")))?;
        if !probe.status.success() {
            return Err(VmError::new(format!(
                "bwrap cannot create a sandbox on this computer (version 0.8 or newer and unprivileged user namespaces are required): {}",
                String::from_utf8_lossy(&probe.stderr).trim()
            )));
        }
        Ok(manager)
    }

    /// Everything about the sandbox that does not depend on the agent.
    fn isolation(&self) -> Vec<OsString> {
        let mut args = Args::default();
        args.add(["--unshare-all", "--unshare-user", "--disable-userns"]);
        args.add(["--die-with-parent", "--new-session", "--clearenv"]);
        args.add(["--hostname", "ironclaw"]);
        if self.network {
            args.add(["--share-net"]);
        }
        args.add(["--ro-bind", "/usr", "/usr"]);
        for dir in ["/bin", "/sbin", "/lib", "/lib64"] {
            // Links into /usr on merged systems, real directories elsewhere.
            if let Ok(target) = std::fs::read_link(dir) {
                args.add(["--symlink"]).path(&target).add([dir]);
            } else {
                args.add(["--ro-bind-try", dir, dir]);
            }
        }
        let network_files = if self.network {
            &NETWORK_FILES[..]
        } else {
            &[]
        };
        for file in SYSTEM_FILES.iter().chain(network_files) {
            args.add(["--ro-bind-try", file, file]);
        }
        args.add(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]);
        args.add(["--setenv", "PATH", "/usr/local/bin:/usr/bin:/bin"]);
        args.add(["--setenv", "LANG", "C.UTF-8"]);
        args.0
    }

    fn agent_args(&self, brain: &Path, socket: &Path) -> Vec<OsString> {
        let mut args = Args(self.isolation());
        args.add(["--ro-bind"])
            .path(&self.guest_bin)
            .add([GUEST_BIN]);
        args.add(["--ro-bind-try"])
            .path(&self.guest_config)
            .add([GUEST_CONFIG]);
        args.add(["--bind"]).path(socket).add([GUEST_SOCKET]);
        args.add(["--bind"]).path(brain).add(["/mnt/brain"]);
        args.add(["--remount-ro", "/"]);
        args.add(["--setenv", "HOME", "/mnt/brain"]);
        args.add(["--setenv", "IROWCLAW_CONFIG", GUEST_CONFIG]);
        args.add(["--setenv", "IRONCLAW_SOCKET", GUEST_SOCKET]);
        args.add(["--chdir", "/mnt/brain", "--", GUEST_BIN]);
        args.0
    }

    async fn launch(
        &self,
        brain: &Path,
        log: &Path,
    ) -> Result<(Child, tokio::net::UnixStream), VmError> {
        let rendezvous = SocketDir::create()?;
        let socket = rendezvous.0.join("guest.sock");
        let listener = UnixListener::bind(&socket)
            .map_err(|err| VmError::new(format!("sandbox socket failed: {err}")))?;
        let output = std::fs::File::create(log)
            .map_err(|err| VmError::new(format!("sandbox log failed: {err}")))?;
        let errors = output
            .try_clone()
            .map_err(|err| VmError::new(format!("sandbox log failed: {err}")))?;
        let mut child = Command::new(&self.bwrap)
            .args(self.agent_args(brain, &socket))
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(errors)
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| VmError::new(format!("bwrap could not be started: {err}")))?;
        let problem = tokio::select! {
            connected = listener.accept() => match connected {
                // Only the first connection is the guest runtime; dropping the
                // listener keeps commands it runs later from posing as it.
                Ok((stream, _)) => return Ok((child, stream)),
                Err(err) => err.to_string(),
            },
            status = child.wait() => match status {
                Ok(status) => format!("it stopped with {status}"),
                Err(err) => err.to_string(),
            },
            () = tokio::time::sleep(GUEST_START_TIMEOUT) => "it did not connect in time".to_string(),
        };
        let _ = child.kill().await;
        let log = std::fs::read(log).unwrap_or_default();
        let tail = String::from_utf8_lossy(&log[log.len().saturating_sub(500)..]).into_owned();
        Err(VmError::new(format!(
            "sandbox guest failed to start: {problem}. {}",
            tail.trim()
        )))
    }
}

#[async_trait::async_trait]
impl VmManager for BubblewrapManager {
    async fn start_vm(&self, config: VmConfig) -> Result<VmInstance, VmError> {
        let mut running = self.running.lock().await;
        if let Some(mut previous) = running.remove(&config.user_id) {
            let _ = previous.kill().await;
        }
        // Not the `guest` directory: the daemon reads that one, and must never
        // follow links an agent planted.
        let brain = config.brain_path.with_file_name("sandbox");
        create_private_dir(&brain)?;
        let log = config.brain_path.with_file_name("sandbox.log");
        let (child, stream) = self.launch(&brain, &log).await?;
        running.insert(config.user_id.clone(), child);
        Ok(VmInstance {
            user_id: config.user_id,
            brain_path: brain,
            transport: Box::new(StreamTransport::new(stream)),
            allowed_tools: vec![],
        })
    }

    async fn stop_vm(&self, user_id: &str) -> Result<(), VmError> {
        let child = self.running.lock().await.remove(user_id);
        match child {
            // The whole sandbox is one PID namespace, so background commands
            // die with it.
            Some(mut child) => child
                .kill()
                .await
                .map_err(|err| VmError::new(format!("sandbox stop failed: {err}"))),
            None => Ok(()),
        }
    }

    async fn stop_all(&self) -> Result<(), VmError> {
        let children = std::mem::take(&mut *self.running.lock().await);
        for mut child in children.into_values() {
            let _ = child.kill().await;
        }
        Ok(())
    }

    async fn is_vm_running(&self, user_id: &str) -> Result<bool, VmError> {
        let mut running = self.running.lock().await;
        let Some(child) = running.get_mut(user_id) else {
            return Ok(false);
        };
        match child.try_wait() {
            Ok(None) => Ok(true),
            Ok(Some(_)) => {
                running.remove(user_id);
                Ok(false)
            }
            Err(err) => Err(VmError::new(err.to_string())),
        }
    }
}

#[derive(Default)]
struct Args(Vec<OsString>);

impl Args {
    fn add<const N: usize>(&mut self, args: [&str; N]) -> &mut Self {
        self.0.extend(args.map(OsString::from));
        self
    }

    fn path(&mut self, path: &Path) -> &mut Self {
        self.0.push(path.into());
        self
    }
}

/// Short-lived private directory for the socket a guest connects to. Socket
/// paths are limited to about 100 bytes, so it cannot live with the agent.
struct SocketDir(PathBuf);

impl SocketDir {
    fn create() -> Result<Self, VmError> {
        use std::os::unix::fs::DirBuilderExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "ironclaw-sandbox-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(VmError::new(format!("sandbox socket directory: {err}")));
                }
            }
        }
    }
}

impl Drop for SocketDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn create_private_dir(path: &Path) -> Result<(), VmError> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|err| VmError::new(format!("create {} failed: {err}", path.display())))
}

fn find_program(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}
