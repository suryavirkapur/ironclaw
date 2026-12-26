use std::path::{Path, PathBuf};
use std::time::Duration;
use tools::{BrowserAutomationTool, Tool};

pub const MAX_TOOL_OUTPUT_CHARS: usize = 8_000;

/// Explicit host filesystem and command execution policy for one agent identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostToolPolicy {
    /// Permit absolute or workspace-relative filesystem paths outside the workspace.
    pub unrestricted_fs: bool,
    /// Permit shell command execution at all.
    pub allow_bash: bool,
    /// Permit arbitrary shell commands rather than applying the restricted-command blocklist.
    pub unrestricted_commands: bool,
    /// Exempt network-oriented commands from the restricted-command blocklist.
    pub allow_network_commands: bool,
    /// Maximum shell command runtime.
    pub command_timeout_seconds: u64,
    /// Additional canonicalizable directory prefixes available for reads.
    pub extra_read_dirs: Vec<PathBuf>,
    /// Additional canonicalizable directory prefixes available for writes.
    pub extra_write_dirs: Vec<PathBuf>,
}

impl HostToolPolicy {
    /// Compatibility policy matching IronClaw's historic host-only sandbox behavior.
    pub fn sandboxed_default() -> Self {
        Self {
            unrestricted_fs: false,
            allow_bash: true,
            unrestricted_commands: false,
            allow_network_commands: false,
            command_timeout_seconds: 10,
            extra_read_dirs: Vec::new(),
            extra_write_dirs: Vec::new(),
        }
    }
}

pub async fn run_host_tool_with_policy(
    allowed_tools: &[String],
    allowed_domains: &[String],
    user_id: &str,
    tool: &str,
    input: &str,
    policy: &HostToolPolicy,
) -> Result<String, String> {
    if !allowed_tools.iter().any(|t| t == tool) {
        return Err(format!("tool not allowed: {tool}"));
    }

    let ws_root = host_workspace_root(user_id)?;

    match tool {
        "bash" => run_bash(&ws_root, input, policy).await,
        "file_read" => file_read_with_policy(&ws_root, input, policy).await,
        "file_write" => file_write_with_policy(&ws_root, input, policy).await,
        "browser" => run_browser(&ws_root, allowed_domains, input).await,
        "weather" => run_weather(allowed_domains, input).await,
        _ => Err(format!("unknown tool: {tool}")),
    }
}

/// Largest image file `view_image` will read before downscaling.
const MAX_VIEW_IMAGE_SOURCE_BYTES: u64 = 40 * 1024 * 1024;
/// Largest image actually sent to the model.
const MAX_VIEW_IMAGE_SEND_BYTES: usize = 4 * 1024 * 1024;
/// Longest edge after downscaling; enough to read on-screen text.
const VIEW_IMAGE_MAX_EDGE: u32 = 2000;

/// Load an image for the model to look at. Large images (e.g. a 4K
/// screenshot) are downscaled to JPEG with ImageMagick when it is installed.
pub async fn view_image(
    user_id: &str,
    input: &str,
    policy: &HostToolPolicy,
) -> Result<(String, common::agent::ObservedImage), String> {
    let ws_root = host_workspace_root(user_id)?;
    view_image_in(&ws_root, input, policy).await
}

async fn view_image_in(
    ws_root: &Path,
    input: &str,
    policy: &HostToolPolicy,
) -> Result<(String, common::agent::ObservedImage), String> {
    use base64::Engine as _;

    let path = image_path_from_input(input)?;
    let full = resolve_file_path(ws_root, &path, policy, false)?;
    let metadata = tokio::fs::metadata(&full)
        .await
        .map_err(|e| format!("cannot open image {path}: {e}"))?;
    if !metadata.is_file() {
        return Err(format!("{path} is not a file"));
    }
    if metadata.len() > MAX_VIEW_IMAGE_SOURCE_BYTES {
        return Err(format!(
            "{path} is {} bytes; images over {} bytes are not viewed",
            metadata.len(),
            MAX_VIEW_IMAGE_SOURCE_BYTES
        ));
    }
    let original = tokio::fs::read(&full)
        .await
        .map_err(|e| format!("read failed: {e}"))?;
    let Some(original_mime) = sniff_image_mime(&original) else {
        return Err(format!("{path} is not a PNG, JPEG, WebP or GIF image"));
    };

    let (bytes, mime, note) = match downscale_image(&full).await {
        Some(scaled)
            if scaled.len() < original.len() || original.len() > MAX_VIEW_IMAGE_SEND_BYTES =>
        {
            (
                scaled,
                "image/jpeg",
                format!(", downscaled to at most {VIEW_IMAGE_MAX_EDGE}px"),
            )
        }
        _ => (original, original_mime, String::new()),
    };
    if bytes.len() > MAX_VIEW_IMAGE_SEND_BYTES {
        return Err(format!(
            "{path} is too large to view ({} bytes); resize it first",
            bytes.len()
        ));
    }
    let summary = format!(
        "Image {path} ({mime}, {} bytes{note}) is attached below for you to look at.",
        bytes.len()
    );
    Ok((
        summary,
        common::agent::ObservedImage {
            mime_type: mime.to_string(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        },
    ))
}

fn image_path_from_input(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    let path = serde_json::from_str::<serde_json::Value>(trimmed)
        .ok()
        .and_then(|value| {
            value
                .get("path")
                .and_then(|p| p.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| trimmed.to_string());
    if path.trim().is_empty() {
        return Err("view_image needs a path".to_string());
    }
    Ok(path.trim().to_string())
}

pub(crate) fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

/// Downscale with ImageMagick (`magick`, else `convert`) to a JPEG whose
/// longest edge is at most `VIEW_IMAGE_MAX_EDGE`. `None` if unavailable.
async fn downscale_image(path: &Path) -> Option<Vec<u8>> {
    use tokio::process::Command;
    let source = format!("{}[0]", path.display());
    let geometry = format!("{VIEW_IMAGE_MAX_EDGE}x{VIEW_IMAGE_MAX_EDGE}>");
    for program in ["magick", "convert"] {
        let output = tokio::time::timeout(
            Duration::from_secs(20),
            Command::new(program)
                .arg(&source)
                .args([
                    "-auto-orient",
                    "-resize",
                    &geometry,
                    "-quality",
                    "82",
                    "jpeg:-",
                ])
                .kill_on_drop(true)
                .output(),
        )
        .await;
        if let Ok(Ok(output)) = output {
            if output.status.success() && sniff_image_mime(&output.stdout) == Some("image/jpeg") {
                return Some(output.stdout);
            }
        }
    }
    None
}

pub fn truncate_tool_output(output: &str) -> String {
    if output.chars().count() <= MAX_TOOL_OUTPUT_CHARS {
        return output.to_string();
    }

    let mut truncated = String::new();
    for ch in output.chars().take(MAX_TOOL_OUTPUT_CHARS) {
        truncated.push(ch);
    }
    truncated.push_str("\n[output truncated]");
    truncated
}

pub(crate) fn host_workspace_root(user_id: &str) -> Result<PathBuf, String> {
    // Keep host tool I/O away from secrets. This is a per-user sandbox directory on the host.
    let root = PathBuf::from("data")
        .join("users")
        .join(user_id)
        .join("host-workspace");
    std::fs::create_dir_all(&root).map_err(|e| format!("create host workspace failed: {e}"))?;
    Ok(root)
}

async fn run_bash(cwd: &Path, cmd: &str, policy: &HostToolPolicy) -> Result<String, String> {
    if !policy.allow_bash {
        return Err("bash not allowed for this role".to_string());
    }
    if !policy.unrestricted_commands {
        if let Some(pattern) = blocked_bash_pattern_for_policy(cmd, policy.allow_network_commands) {
            return Err(format!("bash blocked by policy: contains '{pattern}'"));
        }
    }

    run_shell(
        cwd,
        cmd,
        Duration::from_secs(policy.command_timeout_seconds.max(1)),
    )
    .await
}

/// Most output kept from one command stream; the rest is read and dropped so
/// a chatty command neither blocks on a full pipe nor fills memory.
const MAX_CAPTURED_STREAM_BYTES: usize = 1024 * 1024;
/// How long to keep reading after the shell exits. A job it left running in
/// the background can hold the pipes open for as long as it lives.
const OUTPUT_DRAIN_GRACE: Duration = Duration::from_millis(500);

/// Kills a command's whole process group unless it was disarmed, so a timed
/// out or cancelled turn leaves no stray children behind.
struct ProcessGroupGuard(Option<i32>);

impl ProcessGroupGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.0 {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

type CapturedStream = std::sync::Arc<std::sync::Mutex<Vec<u8>>>;

fn capture_stream<R>(stream: Option<R>) -> (CapturedStream, tokio::task::JoinHandle<()>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    use tokio::io::AsyncReadExt as _;

    let captured = CapturedStream::default();
    let sink = captured.clone();
    let reader = tokio::spawn(async move {
        let Some(mut stream) = stream else { return };
        let mut chunk = [0u8; 8192];
        while let Ok(read) = stream.read(&mut chunk).await {
            if read == 0 {
                break;
            }
            if let Ok(mut kept) = sink.lock() {
                let room = MAX_CAPTURED_STREAM_BYTES.saturating_sub(kept.len());
                kept.extend_from_slice(&chunk[..read.min(room)]);
            }
        }
    });
    (captured, reader)
}

async fn run_shell(cwd: &Path, cmd: &str, timeout: Duration) -> Result<String, String> {
    use std::process::Stdio;

    let mut child = tokio::process::Command::new("bash")
        .arg("-lc")
        .arg(cmd)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("bash failed: {e}"))?;
    let mut group = ProcessGroupGuard(child.id().and_then(|pid| i32::try_from(pid).ok()));
    let (stdout, mut stdout_reader) = capture_stream(child.stdout.take());
    let (stderr, mut stderr_reader) = capture_stream(child.stderr.take());

    let status = tokio::time::timeout(timeout, child.wait()).await;
    match &status {
        // The shell finished on its own: anything it backgrounded may live on.
        Ok(_) => group.disarm(),
        Err(_) => drop(group),
    }
    let _ = tokio::time::timeout(OUTPUT_DRAIN_GRACE, async {
        let _ = (&mut stdout_reader).await;
        let _ = (&mut stderr_reader).await;
    })
    .await;
    stdout_reader.abort();
    stderr_reader.abort();

    let mut out = String::new();
    for stream in [stdout, stderr] {
        if let Ok(bytes) = stream.lock() {
            out.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    match status {
        Ok(Ok(status)) if status.success() => Ok(out),
        // Lead with the status: long output is truncated at the end.
        Ok(Ok(status)) => Err(format!("{status}\n{out}")),
        Ok(Err(e)) => Err(format!("bash failed: {e}")),
        Err(_) => Err(format!(
            "bash timed out after {}s and was stopped. Output so far:\n{out}",
            timeout.as_secs()
        )),
    }
}

/// Load a file the assistant wants to send to the chat. Returns the
/// attachment; reading follows the same path policy as `file_read`.
pub async fn load_artifact(
    user_id: &str,
    input: &str,
    policy: &HostToolPolicy,
    max_bytes: u64,
) -> Result<common::proto::ironclaw::Artifact, String> {
    let ws_root = host_workspace_root(user_id)?;
    load_artifact_in(&ws_root, input, policy, max_bytes).await
}

async fn load_artifact_in(
    ws_root: &Path,
    input: &str,
    policy: &HostToolPolicy,
    max_bytes: u64,
) -> Result<common::proto::ironclaw::Artifact, String> {
    #[derive(serde::Deserialize)]
    struct PublishInput {
        path: String,
        #[serde(default)]
        caption: String,
    }

    let request: PublishInput = serde_json::from_str(input)
        .map_err(|e| format!("publish_artifact input is invalid: {e}"))?;
    let path = request.path.trim();
    if path.is_empty() {
        return Err("publish_artifact needs a path".to_string());
    }
    let full = resolve_file_path(ws_root, path, policy, false)?;
    let metadata = tokio::fs::metadata(&full)
        .await
        .map_err(|e| format!("cannot open {path}: {e}"))?;
    if !metadata.is_file() {
        return Err(format!("{path} is not a file"));
    }
    if metadata.len() > max_bytes {
        return Err(format!(
            "{path} is {} bytes; attachments can be at most {max_bytes} bytes",
            metadata.len()
        ));
    }
    let data = tokio::fs::read(&full)
        .await
        .map_err(|e| format!("read failed: {e}"))?;
    let filename = full
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("{path} has no usable file name"))?
        .to_string();
    let mime_type = sniff_image_mime(&data)
        .or_else(|| irowclaw::runtime::artifact_mime_type(&filename))
        .unwrap_or("application/octet-stream")
        .to_string();
    Ok(common::proto::ironclaw::Artifact {
        filename,
        mime_type,
        data,
        caption: request.caption,
    })
}

const NETWORK_COMMAND_PATTERNS: &[&str] = &["curl ", "wget ", "ssh ", "scp ", "nc ", "netcat"];
const RESTRICTED_COMMAND_PATTERNS: &[&str] = &["rm ", "sudo"];

fn blocked_bash_pattern_for_policy(
    cmd: &str,
    allow_network_commands: bool,
) -> Option<&'static str> {
    let lower = cmd.to_lowercase();
    RESTRICTED_COMMAND_PATTERNS
        .iter()
        .chain(
            (!allow_network_commands)
                .then_some(NETWORK_COMMAND_PATTERNS)
                .into_iter()
                .flatten(),
        )
        .copied()
        .find(|pattern| lower.contains(pattern))
}

async fn file_read_with_policy(
    root: &Path,
    path: &str,
    policy: &HostToolPolicy,
) -> Result<String, String> {
    let full = resolve_file_path(root, path, policy, false)?;
    tokio::fs::read_to_string(&full)
        .await
        .map_err(|e| format!("read failed: {e}"))
}

async fn file_write_with_policy(
    root: &Path,
    input: &str,
    policy: &HostToolPolicy,
) -> Result<String, String> {
    let mut parts = input.splitn(2, '\n');
    let path = parts.next().unwrap_or("").trim();
    let contents = parts.next().unwrap_or("");
    if path.is_empty() {
        return Err("missing path".to_string());
    }
    let full = resolve_file_path(root, path, policy, true)?;
    if let Some(parent) = full.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("mkdir failed: {e}"))?;
    }
    tokio::fs::write(&full, contents)
        .await
        .map_err(|e| format!("write failed: {e}"))?;
    Ok("ok".to_string())
}

fn resolve_file_path(
    root: &Path,
    path: &str,
    policy: &HostToolPolicy,
    write: bool,
) -> Result<PathBuf, String> {
    if policy.unrestricted_fs {
        let raw = PathBuf::from(path);
        return Ok(if raw.is_absolute() {
            raw
        } else {
            root.join(raw)
        });
    }

    if path_within_prefix(root, path).is_ok() {
        return resolve_workspace_path(root, path);
    }

    let raw = PathBuf::from(path);
    if raw.is_absolute() {
        let extra_dirs = if write {
            &policy.extra_write_dirs
        } else {
            &policy.extra_read_dirs
        };
        for dir in extra_dirs {
            if path_within_prefix(dir, path).is_ok() {
                return Ok(raw);
            }
        }
    }
    Err(if write {
        "path escapes workspace or allowed write directories".to_string()
    } else {
        "path escapes workspace or allowed read directories".to_string()
    })
}

fn resolve_workspace_path(root: &Path, path: &str) -> Result<PathBuf, String> {
    let raw = PathBuf::from(path);
    let candidate = if raw.is_absolute() {
        raw
    } else {
        root.join(raw)
    };
    if path_within_prefix(root, &candidate.to_string_lossy()).is_err() {
        return Err("path escapes workspace".to_string());
    }
    Ok(candidate)
}

fn path_within_prefix(prefix: &Path, path: &str) -> Result<PathBuf, String> {
    let raw = PathBuf::from(path);
    let candidate = if raw.is_absolute() {
        raw
    } else {
        prefix.join(raw)
    };
    let canonical_prefix = canonicalize_existing_prefix(prefix)?;
    let canonical_candidate = canonicalize_existing_prefix(&candidate)?;
    if !canonical_candidate.starts_with(&canonical_prefix) {
        return Err("path escapes allowed directory".to_string());
    }
    Ok(candidate)
}

/// Canonicalize the deepest existing ancestor and then interpret the missing
/// suffix component-by-component. This preserves operating-system symlink and
/// `..` semantics instead of lexically collapsing a symlink away before the
/// canonical prefix check.
fn canonicalize_existing_prefix(path: &Path) -> Result<PathBuf, String> {
    use std::path::Component;

    if let Ok(canonical) = path.canonicalize() {
        return Ok(canonical);
    }

    let mut missing = Vec::new();
    let mut cursor = path.to_path_buf();
    loop {
        match cursor.components().next_back() {
            Some(Component::Normal(part)) => missing.push(part.to_os_string()),
            Some(Component::ParentDir) => missing.push(std::ffi::OsString::from("..")),
            Some(Component::CurDir) => missing.push(std::ffi::OsString::from(".")),
            Some(Component::RootDir) | Some(Component::Prefix(_)) | None => {}
        }
        if !cursor.pop() {
            break;
        }
        if let Ok(canonical) = cursor.canonicalize() {
            let mut resolved = canonical;
            for part in missing.iter().rev() {
                if part == ".." {
                    resolved.pop();
                } else if part != "." {
                    resolved.push(part);
                }
            }
            return Ok(resolved);
        }
    }
    Err("canonicalize path failed: no existing ancestor".to_string())
}

async fn run_browser(
    root: &Path,
    allowed_domains: &[String],
    input: &str,
) -> Result<String, String> {
    let tool = BrowserAutomationTool::new(root.to_path_buf(), allowed_domains.to_vec());
    let input = input.to_string();
    tokio::task::spawn_blocking(move || tool.run(&input))
        .await
        .map_err(|e| format!("browser task failed: {e}"))?
        .map(|result| result.output)
        .map_err(|e| e.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct WeatherCity {
    name: &'static str,
    latitude: f64,
    longitude: f64,
}

const DUBAI: WeatherCity = WeatherCity {
    name: "Dubai",
    latitude: 25.2048,
    longitude: 55.2708,
};
const DELHI: WeatherCity = WeatherCity {
    name: "Delhi",
    latitude: 28.6139,
    longitude: 77.2090,
};

async fn run_weather(allowed_domains: &[String], input: &str) -> Result<String, String> {
    const WEATHER_DOMAIN: &str = "api.open-meteo.com";
    if !domain_is_allowed(WEATHER_DOMAIN, allowed_domains) {
        return Err(format!(
            "weather network policy does not allow {WEATHER_DOMAIN}"
        ));
    }

    let cities = requested_weather_cities(input)?;
    let latitudes = cities
        .iter()
        .map(|city| city.latitude.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let longitudes = cities
        .iter()
        .map(|city| city.longitude.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let mut url = reqwest::Url::parse("https://api.open-meteo.com/v1/forecast")
        .map_err(|err| format!("weather URL failed: {err}"))?;
    url.query_pairs_mut()
        .append_pair("latitude", &latitudes)
        .append_pair("longitude", &longitudes)
        .append_pair(
            "current",
            "temperature_2m,apparent_temperature,relative_humidity_2m,weather_code,wind_speed_10m",
        )
        .append_pair("timezone", "auto");

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|err| format!("weather client failed: {err}"))?;
    let response = client
        .get(url.clone())
        .send()
        .await
        .map_err(|err| format!("live weather request failed: {err}"))?
        .error_for_status()
        .map_err(|err| format!("live weather response failed: {err}"))?;
    let payload: serde_json::Value = response
        .json()
        .await
        .map_err(|err| format!("live weather JSON failed: {err}"))?;
    format_weather_response(&cities, &payload, &url)
}

fn requested_weather_cities(input: &str) -> Result<Vec<WeatherCity>, String> {
    let lower = input.to_ascii_lowercase();
    let mut cities = Vec::new();
    if lower.contains("dubai") {
        cities.push(DUBAI);
    }
    if lower.contains("delhi") {
        cities.push(DELHI);
    }
    if cities.is_empty() {
        return Err("weather supports Dubai and Delhi; name at least one city".to_string());
    }
    Ok(cities)
}

pub(crate) fn domain_is_allowed(domain: &str, allowed_domains: &[String]) -> bool {
    if allowed_domains.is_empty() {
        return true;
    }
    let domain = domain.to_ascii_lowercase();
    allowed_domains.iter().any(|allowed| {
        let allowed = allowed.trim().trim_start_matches("*.").to_ascii_lowercase();
        domain == allowed || domain.ends_with(&format!(".{allowed}"))
    })
}

fn format_weather_response(
    cities: &[WeatherCity],
    payload: &serde_json::Value,
    source_url: &reqwest::Url,
) -> Result<String, String> {
    let reports = payload
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(payload));
    if reports.len() != cities.len() {
        return Err(format!(
            "weather response count mismatch: requested {}, received {}",
            cities.len(),
            reports.len()
        ));
    }

    let mut lines = Vec::with_capacity(cities.len().saturating_add(2));
    for (city, report) in cities.iter().zip(reports) {
        let current = report
            .get("current")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| format!("weather response missing current data for {}", city.name))?;
        let time = current
            .get("time")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("weather response missing time for {}", city.name))?;
        let timezone = report
            .get("timezone")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("weather response missing timezone for {}", city.name))?;
        let temperature = weather_number(current, "temperature_2m", city.name)?;
        let apparent = weather_number(current, "apparent_temperature", city.name)?;
        let humidity = weather_number(current, "relative_humidity_2m", city.name)?;
        let weather_code = weather_number(current, "weather_code", city.name)? as u8;
        let wind = weather_number(current, "wind_speed_10m", city.name)?;
        lines.push(format!(
            "{}: observed {} {} — {:.1}°C, feels {:.1}°C, humidity {:.0}%, {}, wind {:.1} km/h",
            city.name,
            time,
            timezone,
            temperature,
            apparent,
            humidity,
            weather_code_description(weather_code),
            wind
        ));
    }
    lines.push(format!(
        "Fetched live at {} UTC",
        chrono::Utc::now().format("%Y-%m-%d %H:%M:%S")
    ));
    lines.push(format!("Source: {source_url}"));
    Ok(lines.join("\n"))
}

fn weather_number(
    current: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    city: &str,
) -> Result<f64, String> {
    current
        .get(field)
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| format!("weather response missing {field} for {city}"))
}

fn weather_code_description(code: u8) -> &'static str {
    match code {
        0 => "clear sky",
        1 => "mainly clear",
        2 => "partly cloudy",
        3 => "overcast",
        45 | 48 => "fog",
        51 | 53 | 55 => "drizzle",
        56 | 57 => "freezing drizzle",
        61 | 63 | 65 => "rain",
        66 | 67 => "freezing rain",
        71 | 73 | 75 | 77 => "snow",
        80..=82 => "rain showers",
        85 | 86 => "snow showers",
        95 => "thunderstorm",
        96 | 99 => "thunderstorm with hail",
        _ => "unknown conditions",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        blocked_bash_pattern_for_policy, domain_is_allowed, file_read_with_policy,
        file_write_with_policy, format_weather_response, load_artifact_in,
        requested_weather_cities, run_bash, run_shell, HostToolPolicy,
    };
    use std::time::Duration;

    fn blocked_bash_pattern(cmd: &str) -> Option<&'static str> {
        blocked_bash_pattern_for_policy(cmd, false)
    }

    async fn file_read(root: &std::path::Path, path: &str) -> Result<String, String> {
        file_read_with_policy(root, path, &HostToolPolicy::sandboxed_default()).await
    }

    async fn file_write(root: &std::path::Path, input: &str) -> Result<String, String> {
        file_write_with_policy(root, input, &HostToolPolicy::sandboxed_default()).await
    }

    fn temp_root(name: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("ironclaw-host-tools-{name}-{stamp}"));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(&root);
        root
    }

    #[test]
    fn bash_policy_blocks_sudo_and_rm() {
        assert_eq!(blocked_bash_pattern("sudo ls"), Some("sudo"));
        assert_eq!(blocked_bash_pattern("rm -rf /tmp/demo"), Some("rm "));
        assert_eq!(blocked_bash_pattern("echo safe"), None);
    }

    #[tokio::test]
    async fn file_tools_reject_path_escape() {
        let root = temp_root("escape");
        let read_result = file_read(&root, "../etc/passwd").await;
        assert!(read_result.is_err());

        let write_result = file_write(&root, "../outside.txt\nblocked").await;
        assert!(write_result.is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn file_tools_write_and_read_inside_root() {
        let root = temp_root("roundtrip");
        let write = file_write(&root, "notes/a.txt\nhello").await;
        assert!(write.is_ok());

        let read = file_read(&root, "notes/a.txt").await;
        assert_eq!(read.ok().as_deref(), Some("hello"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn network_command_blocks_are_configurable() {
        assert_eq!(
            blocked_bash_pattern_for_policy("curl https://example.com", false),
            Some("curl ")
        );
        assert_eq!(
            blocked_bash_pattern_for_policy("curl https://example.com", true),
            None
        );
        assert_eq!(
            blocked_bash_pattern_for_policy("sudo curl https://example.com", true),
            Some("sudo")
        );
    }

    #[tokio::test]
    async fn bash_policy_denies_non_owner_and_restricted_patterns() {
        let root = temp_root("bash-policy");
        let mut policy = HostToolPolicy::sandboxed_default();
        policy.allow_bash = false;
        let denied = run_bash(&root, "echo hello", &policy).await;
        assert_eq!(
            denied.err().as_deref(),
            Some("bash not allowed for this role")
        );

        policy.allow_bash = true;
        let blocked = run_bash(&root, "echo 'rm '", &policy).await;
        assert!(blocked
            .err()
            .is_some_and(|err| err.contains("bash blocked by policy")));

        policy.unrestricted_commands = true;
        let allowed = run_bash(&root, "echo 'rm '", &policy).await;
        assert_eq!(allowed.ok().as_deref(), Some("rm \n"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn unrestricted_owner_policy_can_read_and_write_outside_workspace() {
        let root = temp_root("owner-workspace");
        let outside = temp_root("owner-outside");
        let outside_file = outside.join("notes.txt");
        let mut policy = HostToolPolicy::sandboxed_default();
        policy.unrestricted_fs = true;

        let input = format!("{}\nowner controlled", outside_file.display());
        assert!(file_write_with_policy(&root, &input, &policy).await.is_ok());
        let read = file_read_with_policy(&root, &outside_file.to_string_lossy(), &policy).await;
        assert_eq!(read.ok().as_deref(), Some("owner controlled"));

        let mut sandboxed = HostToolPolicy::sandboxed_default();
        sandboxed.unrestricted_fs = false;
        assert!(
            file_read_with_policy(&root, &outside_file.to_string_lossy(), &sandboxed)
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_symlink_cannot_escape_through_parent_traversal() {
        let root = temp_root("symlink-workspace");
        let outside = temp_root("symlink-outside");
        std::os::unix::fs::symlink(&outside, root.join("link")).expect("create symlink");

        assert!(file_write(&root, "link/escape.txt\nblocked").await.is_err());
        assert!(file_write(&root, "link/../escape.txt\nblocked")
            .await
            .is_err());
        assert!(!outside.join("escape.txt").exists());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[tokio::test]
    async fn bash_reports_exit_status_and_output() {
        let root = temp_root("bash-status");
        let err = run_shell(
            &root,
            "echo out; echo bad >&2; exit 3",
            Duration::from_secs(10),
        )
        .await
        .expect_err("non-zero exit");
        assert_eq!(err, "exit status: 3\nout\nbad\n");
    }

    #[tokio::test]
    async fn bash_does_not_wait_for_background_jobs() {
        let root = temp_root("bash-background");
        let started = std::time::Instant::now();
        let out = run_shell(
            &root,
            "(sleep 3; touch survived) & echo started",
            Duration::from_secs(20),
        )
        .await
        .expect("shell exits at once");
        assert_eq!(out, "started\n");
        assert!(started.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(root.join("survived").exists(), "background job was killed");
    }

    #[tokio::test]
    async fn bash_timeout_kills_children_and_keeps_partial_output() {
        let root = temp_root("bash-kill");
        let err = run_shell(
            &root,
            "echo before; (sleep 3; touch leaked) | cat",
            Duration::from_secs(1),
        )
        .await
        .expect_err("timeout");
        assert!(err.contains("before"), "{err}");
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!root.join("leaked").exists(), "child outlived the timeout");
    }

    #[tokio::test]
    async fn cancelled_bash_turn_kills_the_command() {
        let root = temp_root("bash-cancel");
        let run = run_shell(&root, "sleep 2; touch leaked", Duration::from_secs(20));
        assert!(tokio::time::timeout(Duration::from_millis(500), run)
            .await
            .is_err());
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!root.join("leaked").exists());
    }

    #[tokio::test]
    async fn artifacts_are_loaded_within_policy_and_size() {
        let root = temp_root("artifact");
        std::fs::write(root.join("report.pdf"), b"%PDF-1.7").expect("write");
        let policy = HostToolPolicy::sandboxed_default();
        let input = r#"{"path":"report.pdf","caption":"Here"}"#;
        let artifact = load_artifact_in(&root, input, &policy, 100)
            .await
            .expect("artifact");
        assert_eq!(artifact.filename, "report.pdf");
        assert_eq!(artifact.mime_type, "application/pdf");
        assert_eq!(artifact.caption, "Here");
        assert!(load_artifact_in(&root, input, &policy, 3)
            .await
            .expect_err("too large")
            .contains("at most 3 bytes"));
        assert!(
            load_artifact_in(&root, r#"{"path":"/etc/passwd"}"#, &policy, 100_000)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn bash_command_timeout_is_configurable() {
        let root = temp_root("bash-timeout");
        let mut policy = HostToolPolicy::sandboxed_default();
        policy.command_timeout_seconds = 1;
        let timed_out = run_bash(&root, "sleep 1.2; echo done", &policy).await;
        assert!(timed_out
            .err()
            .is_some_and(|err| err.starts_with("bash timed out after 1s")));

        policy.command_timeout_seconds = 2;
        let completed = run_bash(&root, "sleep 1.2; echo done", &policy).await;
        assert_eq!(completed.ok().as_deref(), Some("done\n"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn extra_read_and_write_dirs_use_canonical_prefixes() {
        let root = temp_root("extra-workspace");
        let base = temp_root("extra-base");
        let extra = base.join("allowed");
        let outside = base.join("outside");
        std::fs::create_dir_all(&extra).expect("extra dir");
        std::fs::create_dir_all(&outside).expect("outside dir");
        let mut policy = HostToolPolicy::sandboxed_default();
        policy.extra_read_dirs = vec![extra.clone()];
        policy.extra_write_dirs = vec![extra.clone()];

        let allowed_file = extra.join("templates").join("report.txt");
        let write_input = format!("{}\ntemplate", allowed_file.display());
        assert!(file_write_with_policy(&root, &write_input, &policy)
            .await
            .is_ok());
        let read = file_read_with_policy(&root, &allowed_file.to_string_lossy(), &policy).await;
        assert_eq!(read.ok().as_deref(), Some("template"));

        let traversal = extra.join("..").join("outside").join("escape.txt");
        let traversal_input = format!("{}\nblocked", traversal.display());
        assert!(file_write_with_policy(&root, &traversal_input, &policy)
            .await
            .is_err());
        assert!(!outside.join("escape.txt").exists());

        policy.extra_read_dirs.clear();
        assert!(
            file_read_with_policy(&root, &allowed_file.to_string_lossy(), &policy)
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn weather_city_selection_and_domain_policy_are_explicit() {
        let cities = requested_weather_cities("latest weather in Delhi and Dubai")
            .expect("supported cities");
        assert_eq!(
            cities.iter().map(|city| city.name).collect::<Vec<_>>(),
            vec!["Dubai", "Delhi"]
        );
        assert!(requested_weather_cities("London").is_err());
        assert!(domain_is_allowed(
            "api.open-meteo.com",
            &["open-meteo.com".to_string()]
        ));
        assert!(!domain_is_allowed(
            "api.open-meteo.com.evil.test",
            &["open-meteo.com".to_string()]
        ));
    }

    #[test]
    fn weather_response_requires_and_formats_live_fields() {
        let cities = requested_weather_cities("Dubai and Delhi").expect("supported weather cities");
        let payload = serde_json::json!([
            {
                "timezone": "Asia/Dubai",
                "current": {
                    "time": "2026-07-26T12:00",
                    "temperature_2m": 39.5,
                    "apparent_temperature": 45.2,
                    "relative_humidity_2m": 43,
                    "weather_code": 1,
                    "wind_speed_10m": 14.0
                }
            },
            {
                "timezone": "Asia/Kolkata",
                "current": {
                    "time": "2026-07-26T13:30",
                    "temperature_2m": 34.0,
                    "apparent_temperature": 42.1,
                    "relative_humidity_2m": 69,
                    "weather_code": 61,
                    "wind_speed_10m": 9.1
                }
            }
        ]);
        let url =
            reqwest::Url::parse("https://api.open-meteo.com/v1/forecast").expect("weather URL");
        let output = format_weather_response(&cities, &payload, &url).expect("format weather");
        assert!(output.contains("Dubai: observed 2026-07-26T12:00 Asia/Dubai"));
        assert!(output.contains("Delhi: observed 2026-07-26T13:30 Asia/Kolkata"));
        assert!(output.contains("mainly clear"));
        assert!(output.contains("rain"));
        assert!(output.contains("Source: https://api.open-meteo.com/v1/forecast"));
    }

    #[tokio::test]
    async fn view_image_attaches_workspace_images_and_rejects_others() {
        let root = std::env::temp_dir().join(format!("ironclaw-view-image-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // 1x1 PNG.
        let png = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
        )
        .unwrap();
        std::fs::write(root.join("shot.png"), &png).unwrap();
        std::fs::write(root.join("notes.txt"), b"hello").unwrap();
        let policy = HostToolPolicy::sandboxed_default();

        let (summary, image) = super::view_image_in(&root, r#"{"path":"shot.png"}"#, &policy)
            .await
            .expect("view png");
        assert!(summary.contains("shot.png"));
        assert!(image.mime_type == "image/png" || image.mime_type == "image/jpeg");
        assert!(!image.data_base64.is_empty());

        let err = super::view_image_in(&root, "notes.txt", &policy)
            .await
            .unwrap_err();
        assert!(err.contains("not a PNG"));
        let err = super::view_image_in(&root, "/etc/hostname", &policy)
            .await
            .unwrap_err();
        assert!(err.contains("escapes"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sniffs_common_image_formats() {
        assert_eq!(
            super::sniff_image_mime(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(
            super::sniff_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(
            super::sniff_image_mime(b"RIFF\0\0\0\0WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(super::sniff_image_mime(b"GIF89a.."), Some("image/gif"));
        assert_eq!(super::sniff_image_mime(b"%PDF-1.7"), None);
    }
}
