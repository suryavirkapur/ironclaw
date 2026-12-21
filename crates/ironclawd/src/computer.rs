//! Desktop control for the owner assistant (the `computer` tool).
//!
//! The model works in screenshot pixels: every screenshot is scaled so its
//! longest edge is at most `computer.screenshot_max_edge`, and coordinates the
//! model sends back are mapped to real screen pixels before `xdotool` runs.
//! X11 only (xdotool, maim or ImageMagick `import`, wmctrl).

use std::time::Duration;

use base64::Engine as _;
use common::agent::ObservedImage;
use common::config::HostComputerConfig;
use serde::Deserialize;
use tokio::process::Command;

/// Pause after an action before the follow-up screenshot, so the UI settles.
const SETTLE_AFTER_ACTION: Duration = Duration::from_millis(700);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_TYPE_CHARS: usize = 4_000;
const MAX_WAIT_SECONDS: f64 = 15.0;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ComputerAction {
    action: String,
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
    #[serde(default)]
    to_x: Option<f64>,
    #[serde(default)]
    to_y: Option<f64>,
    #[serde(default)]
    width: Option<f64>,
    #[serde(default)]
    height: Option<f64>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    keys: Option<String>,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    amount: Option<u32>,
    #[serde(default)]
    seconds: Option<f64>,
    #[serde(default)]
    window: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    screenshot: Option<bool>,
}

/// Real screen size and the scale from screen pixels to screenshot pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Geometry {
    screen_width: u32,
    screen_height: u32,
    scale: f64,
}

impl Geometry {
    fn new(screen_width: u32, screen_height: u32, max_edge: u32) -> Self {
        let longest = screen_width.max(screen_height).max(1);
        let scale = (f64::from(max_edge.max(320)) / f64::from(longest)).min(1.0);
        Self {
            screen_width,
            screen_height,
            scale,
        }
    }

    fn shot_size(&self) -> (u32, u32) {
        (
            ((f64::from(self.screen_width) * self.scale).round() as u32).max(1),
            ((f64::from(self.screen_height) * self.scale).round() as u32).max(1),
        )
    }

    /// Map a screenshot coordinate to a clamped screen coordinate.
    fn to_screen(&self, x: f64, y: f64) -> (u32, u32) {
        let clamp = |value: f64, limit: u32| -> u32 {
            let value = (value / self.scale).round();
            value.clamp(0.0, f64::from(limit.saturating_sub(1))) as u32
        };
        (clamp(x, self.screen_width), clamp(y, self.screen_height))
    }
}

pub(crate) async fn run_computer_action(
    config: &HostComputerConfig,
    input: &str,
) -> Result<(String, Vec<ObservedImage>), String> {
    let action: ComputerAction = serde_json::from_str(input.trim())
        .map_err(|err| format!("computer input must be a JSON action: {err}"))?;
    let desktop = Desktop::from_config(config)?;
    let geometry = desktop.geometry(config.screenshot_max_edge).await?;
    let point = |x: Option<f64>, y: Option<f64>| -> Result<(u32, u32), String> {
        match (x, y) {
            (Some(x), Some(y)) => Ok(geometry.to_screen(x, y)),
            _ => Err(format!("{} needs x and y", action.action)),
        }
    };

    let mut want_screenshot = action.screenshot.unwrap_or(true);
    let summary = match action.action.as_str() {
        "screenshot" => {
            want_screenshot = true;
            "Screenshot taken.".to_string()
        }
        "click" | "left_click" | "double_click" | "right_click" | "middle_click" => {
            let (x, y) = point(action.x, action.y)?;
            let button = match action.action.as_str() {
                "right_click" => "3",
                "middle_click" => "2",
                _ => "1",
            };
            let mut args = vec![
                "mousemove".to_string(),
                "--sync".to_string(),
                x.to_string(),
                y.to_string(),
                "click".to_string(),
            ];
            if action.action == "double_click" {
                args.extend(["--repeat".to_string(), "2".to_string()]);
            }
            args.push(button.to_string());
            desktop.xdotool(&args).await?;
            format!("{} at ({}, {}).", action.action, fmt(action.x), fmt(action.y))
        }
        "move" => {
            let (x, y) = point(action.x, action.y)?;
            desktop
                .xdotool(&["mousemove", "--sync", &x.to_string(), &y.to_string()])
                .await?;
            format!("Pointer moved to ({}, {}).", fmt(action.x), fmt(action.y))
        }
        "drag" => {
            let (x, y) = point(action.x, action.y)?;
            let (to_x, to_y) = match (action.to_x, action.to_y) {
                (Some(to_x), Some(to_y)) => geometry.to_screen(to_x, to_y),
                _ => return Err("drag needs x, y, to_x and to_y".to_string()),
            };
            desktop
                .xdotool(&[
                    "mousemove",
                    "--sync",
                    &x.to_string(),
                    &y.to_string(),
                    "mousedown",
                    "1",
                    "mousemove",
                    "--sync",
                    &to_x.to_string(),
                    &to_y.to_string(),
                    "mouseup",
                    "1",
                ])
                .await?;
            "Dragged.".to_string()
        }
        "type" => {
            let text = action.text.as_deref().unwrap_or_default();
            if text.is_empty() {
                return Err("type needs text".to_string());
            }
            if text.chars().count() > MAX_TYPE_CHARS {
                return Err(format!("type text is limited to {MAX_TYPE_CHARS} characters"));
            }
            desktop
                .xdotool(&["type", "--clearmodifiers", "--delay", "8", "--", text])
                .await?;
            format!("Typed {} characters.", text.chars().count())
        }
        "key" => {
            let keys = action.keys.as_deref().or(action.text.as_deref()).unwrap_or_default();
            let keys = keys.split_whitespace().map(normalize_key).collect::<Vec<_>>();
            if keys.is_empty() {
                return Err("key needs keys, e.g. \"ctrl+l\" or \"Return\"".to_string());
            }
            let mut args = vec!["key".to_string(), "--clearmodifiers".to_string(), "--".to_string()];
            args.extend(keys.iter().cloned());
            desktop.xdotool(&args).await?;
            format!("Pressed {}.", keys.join(" "))
        }
        "scroll" => {
            let button = match action.direction.as_deref().unwrap_or("down") {
                "up" => "4",
                "down" => "5",
                "left" => "6",
                "right" => "7",
                other => return Err(format!("unknown scroll direction {other}")),
            };
            let amount = action.amount.unwrap_or(3).clamp(1, 30).to_string();
            let mut args = Vec::new();
            if let (Some(_), Some(_)) = (action.x, action.y) {
                let (x, y) = point(action.x, action.y)?;
                args.extend(["mousemove".to_string(), "--sync".to_string(), x.to_string(), y.to_string()]);
            }
            args.extend(["click".to_string(), "--repeat".to_string(), amount.clone(), button.to_string()]);
            desktop.xdotool(&args).await?;
            format!(
                "Scrolled {} by {amount}.",
                action.direction.as_deref().unwrap_or("down")
            )
        }
        "wait" => {
            let seconds = action.seconds.unwrap_or(1.0).clamp(0.0, MAX_WAIT_SECONDS);
            tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
            format!("Waited {seconds} s.")
        }
        "zoom" => {
            let (x, y) = point(action.x, action.y)?;
            let (width, height) = match (action.width, action.height) {
                (Some(w), Some(h)) if w > 0.0 && h > 0.0 => (
                    ((w / geometry.scale).round() as u32).max(1),
                    ((h / geometry.scale).round() as u32).max(1),
                ),
                _ => return Err("zoom needs x, y, width and height".to_string()),
            };
            let width = width.min(geometry.screen_width - x);
            let height = height.min(geometry.screen_height - y);
            let image = desktop
                .capture(Some((x, y, width, height)), config.screenshot_max_edge)
                .await?;
            return Ok((
                format!(
                    "Zoomed view of the region at ({}, {}) size {}x{} screenshot pixels, shown at higher \
                     resolution. Its pixels are NOT screenshot coordinates; take a screenshot before clicking.",
                    fmt(action.x),
                    fmt(action.y),
                    fmt(action.width),
                    fmt(action.height)
                ),
                vec![image],
            ));
        }
        "windows" => {
            want_screenshot = action.screenshot.unwrap_or(false);
            let list = desktop.run("wmctrl", &["-lx"]).await?;
            let active = desktop
                .run("xdotool", &["getactivewindow", "getwindowname"])
                .await
                .unwrap_or_default();
            format!(
                "Open windows (id, desktop, class, host, title):\n{}\nActive window: {}",
                String::from_utf8_lossy(&list).trim(),
                String::from_utf8_lossy(&active).trim()
            )
        }
        "focus_window" => {
            let window = action.window.as_deref().unwrap_or_default().trim();
            if window.is_empty() {
                return Err("focus_window needs window (an id like 0x03a00007 or part of the title)".to_string());
            }
            if window.starts_with("0x") {
                desktop.run("wmctrl", &["-i", "-a", window]).await?;
            } else {
                desktop.run("wmctrl", &["-a", window]).await?;
            }
            format!("Focused {window}.")
        }
        "open" => {
            let target = action.target.as_deref().unwrap_or_default().trim();
            if target.is_empty() {
                return Err("open needs target (a URL or file path)".to_string());
            }
            desktop.spawn_detached("xdg-open", &[target])?;
            tokio::time::sleep(Duration::from_millis(1500)).await;
            format!("Opened {target}.")
        }
        "cursor_position" => {
            let out = desktop.run("xdotool", &["getmouselocation", "--shell"]).await?;
            let text = String::from_utf8_lossy(&out);
            let read = |key: &str| {
                text.lines()
                    .find_map(|line| line.strip_prefix(key))
                    .and_then(|value| value.trim().parse::<f64>().ok())
                    .unwrap_or(0.0)
            };
            format!(
                "Pointer at ({:.0}, {:.0}) in screenshot pixels.",
                read("X=") * geometry.scale,
                read("Y=") * geometry.scale
            )
        }
        other => {
            return Err(format!(
                "unknown computer action {other}; use screenshot, click, double_click, right_click, \
                 middle_click, move, drag, type, key, scroll, wait, zoom, windows, focus_window, open \
                 or cursor_position"
            ))
        }
    };

    if !want_screenshot {
        return Ok((summary, Vec::new()));
    }
    if action.action != "screenshot" {
        tokio::time::sleep(SETTLE_AFTER_ACTION).await;
    }
    let image = desktop.capture(None, config.screenshot_max_edge).await?;
    let (shot_width, shot_height) = geometry.shot_size();
    Ok((
        format!(
            "{summary} Current screen attached ({shot_width}x{shot_height} screenshot pixels; use these \
             coordinates for the next action)."
        ),
        vec![image],
    ))
}

fn fmt(value: Option<f64>) -> String {
    value.map_or_else(|| "?".to_string(), |value| format!("{value:.0}"))
}

/// Accept common spellings (`enter`, `cmd`, `esc`) for xdotool keysyms.
fn normalize_key(chord: &str) -> String {
    chord
        .split('+')
        .map(|part| match part.to_ascii_lowercase().as_str() {
            "enter" | "return" => "Return".to_string(),
            "esc" | "escape" => "Escape".to_string(),
            "tab" => "Tab".to_string(),
            "space" => "space".to_string(),
            "backspace" => "BackSpace".to_string(),
            "delete" | "del" => "Delete".to_string(),
            "cmd" | "win" | "meta" | "super" => "super".to_string(),
            "control" | "ctrl" => "ctrl".to_string(),
            "option" | "alt" => "alt".to_string(),
            "shift" => "shift".to_string(),
            "up" => "Up".to_string(),
            "down" => "Down".to_string(),
            "left" => "Left".to_string(),
            "right" => "Right".to_string(),
            "pageup" | "page_up" => "Page_Up".to_string(),
            "pagedown" | "page_down" => "Page_Down".to_string(),
            "home" => "Home".to_string(),
            "end" => "End".to_string(),
            _ => part.to_string(),
        })
        .collect::<Vec<_>>()
        .join("+")
}

struct Desktop {
    display: String,
    xauthority: Option<String>,
}

impl Desktop {
    fn from_config(config: &HostComputerConfig) -> Result<Self, String> {
        if std::env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind.eq_ignore_ascii_case("wayland"))
            && config.display.is_none()
        {
            return Err("computer use needs an X11 session; this desktop is Wayland".to_string());
        }
        let display = config
            .display
            .clone()
            .or_else(|| std::env::var("DISPLAY").ok())
            .filter(|display| !display.trim().is_empty())
            .ok_or("no X display: set computer.display (e.g. \":0\") in the ironclawd config")?;
        let xauthority = config
            .xauthority
            .clone()
            .or_else(|| std::env::var("XAUTHORITY").ok());
        Ok(Self {
            display,
            xauthority,
        })
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command.env("DISPLAY", &self.display).kill_on_drop(true);
        if let Some(xauthority) = &self.xauthority {
            command.env("XAUTHORITY", xauthority);
        }
        command
    }

    async fn run<S: AsRef<std::ffi::OsStr>>(
        &self,
        program: &str,
        args: &[S],
    ) -> Result<Vec<u8>, String> {
        let output =
            tokio::time::timeout(COMMAND_TIMEOUT, self.command(program).args(args).output())
                .await
                .map_err(|_| format!("{program} timed out"))?
                .map_err(|err| format!("{program} failed to start: {err} (is it installed?)"))?;
        if !output.status.success() {
            return Err(format!(
                "{program} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(output.stdout)
    }

    async fn xdotool<S: AsRef<std::ffi::OsStr>>(&self, args: &[S]) -> Result<(), String> {
        self.run("xdotool", args).await.map(|_| ())
    }

    fn spawn_detached(&self, program: &str, args: &[&str]) -> Result<(), String> {
        let mut command = std::process::Command::new(program);
        command
            .args(args)
            .env("DISPLAY", &self.display)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Some(xauthority) = &self.xauthority {
            command.env("XAUTHORITY", xauthority);
        }
        command
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("{program} failed to start: {err}"))
    }

    async fn geometry(&self, max_edge: u32) -> Result<Geometry, String> {
        let out = self.run("xdotool", &["getdisplaygeometry"]).await?;
        let text = String::from_utf8_lossy(&out);
        let mut parts = text
            .split_whitespace()
            .filter_map(|part| part.parse::<u32>().ok());
        match (parts.next(), parts.next()) {
            (Some(width), Some(height)) if width > 0 && height > 0 => {
                Ok(Geometry::new(width, height, max_edge))
            }
            _ => Err(format!(
                "could not read the screen size from xdotool: {text}"
            )),
        }
    }

    /// Capture the screen (or a screen-pixel region) as a JPEG no larger than
    /// `max_edge` on its longest side.
    async fn capture(
        &self,
        region: Option<(u32, u32, u32, u32)>,
        max_edge: u32,
    ) -> Result<ObservedImage, String> {
        // ImageMagick `import` first: `maim` returns an all-black frame under
        // some compositors.
        let png = match region {
            Some((x, y, width, height)) => {
                let crop = format!("{width}x{height}+{x}+{y}");
                match self
                    .run(
                        "import",
                        &["-window", "root", "-crop", crop.as_str(), "png:-"],
                    )
                    .await
                {
                    Ok(png) => png,
                    Err(_) => {
                        self.run("maim", &["-g", crop.as_str(), "-f", "png"])
                            .await?
                    }
                }
            }
            None => match self.run("import", &["-window", "root", "png:-"]).await {
                Ok(png) => png,
                Err(_) => self.run("maim", &["-f", "png"]).await?,
            },
        };
        let resize = format!("{max_edge}x{max_edge}>");
        let mut child = self
            .command("magick")
            .args([
                "png:-",
                "-resize",
                resize.as_str(),
                "-quality",
                "80",
                "jpeg:-",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|err| format!("magick failed to start: {err} (install ImageMagick)"))?;
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt as _;
            stdin
                .write_all(&png)
                .await
                .map_err(|err| format!("screenshot pipe failed: {err}"))?;
        }
        let output = tokio::time::timeout(COMMAND_TIMEOUT, child.wait_with_output())
            .await
            .map_err(|_| "screenshot resize timed out".to_string())?
            .map_err(|err| format!("screenshot resize failed: {err}"))?;
        if !output.status.success() || output.stdout.is_empty() {
            return Err(format!(
                "screenshot resize failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(ObservedImage {
            mime_type: "image/jpeg".to_string(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(output.stdout),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_key, Geometry};

    #[test]
    fn screenshot_coordinates_map_back_to_a_4k_screen() {
        let geometry = Geometry::new(3840, 2160, 1920);
        assert_eq!(geometry.shot_size(), (1920, 1080));
        assert_eq!(geometry.to_screen(960.0, 540.0), (1920, 1080));
        assert_eq!(geometry.to_screen(1919.0, 1079.0), (3838, 2158));
        // Out-of-range coordinates are clamped onto the screen.
        assert_eq!(geometry.to_screen(5000.0, -10.0), (3839, 0));
    }

    #[test]
    fn small_screens_are_not_upscaled() {
        let geometry = Geometry::new(1280, 800, 1920);
        assert_eq!(geometry.shot_size(), (1280, 800));
        assert_eq!(geometry.to_screen(100.0, 50.0), (100, 50));
    }

    #[test]
    fn key_names_are_normalized_for_xdotool() {
        assert_eq!(normalize_key("ctrl+L"), "ctrl+L");
        assert_eq!(normalize_key("Enter"), "Return");
        assert_eq!(normalize_key("cmd+shift+t"), "super+shift+t");
        assert_eq!(normalize_key("esc"), "Escape");
    }
}

#[cfg(test)]
mod live_tests {
    /// Needs an X11 session: `cargo test -p ironclawd computer_live -- --ignored`.
    /// Only looks; never clicks or types.
    #[tokio::test]
    #[ignore]
    async fn computer_live_screenshot_windows_and_zoom() {
        let config = common::config::HostComputerConfig::default();
        let (summary, images) = super::run_computer_action(&config, r#"{"action":"screenshot"}"#)
            .await
            .expect("screenshot");
        assert!(summary.contains("screenshot pixels"), "{summary}");
        assert_eq!(images.len(), 1);
        let jpeg = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            &images[0].data_base64,
        )
        .unwrap();
        assert!(jpeg.starts_with(&[0xFF, 0xD8, 0xFF]));
        eprintln!("{summary} jpeg_bytes={}", jpeg.len());

        let (windows, images) = super::run_computer_action(&config, r#"{"action":"windows"}"#)
            .await
            .expect("windows");
        assert!(images.is_empty());
        assert!(windows.contains("Active window"));

        let (zoom, images) = super::run_computer_action(
            &config,
            r#"{"action":"zoom","x":0,"y":0,"width":400,"height":200}"#,
        )
        .await
        .expect("zoom");
        assert_eq!(images.len(), 1, "{zoom}");
        let (cursor, _) = super::run_computer_action(
            &config,
            r#"{"action":"cursor_position","screenshot":false}"#,
        )
        .await
        .expect("cursor");
        eprintln!("{cursor}");
    }
}
