//! Developer-only rendering. The trusted checkout is bound at server startup.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) const NAME: &str = "eclipse_preview_ui";
const SURFACES: &[&str] = &[
    "devices",
    "wallpaper",
    "empty",
    "device-menu",
    "device-details",
    "device-config",
    "connections",
    "service-management",
    "service-degraded",
    "assistance-menu",
    "assistance-request",
    "assistance-notice",
    "add-server",
    "edit-server",
    "account-login",
    "account-network",
    "add-device",
    "tailscale",
    "settings",
    "appearance",
    "shortcuts",
    "virtual-displays",
    "transfers",
    "host-sessions",
    "host-send",
    "menus",
];
const THEMES: &[&str] = &[
    "sky_blue",
    "light_blue",
    "light_blue_dark",
    "animal",
    "animal_dark",
];

pub(super) fn runner(checkout: &Path) -> Result<PathBuf> {
    ensure!(cfg!(target_os = "linux"), "界面预览需要 Linux 和 Xvfb");
    let path = checkout
        .join("tools/native/ui_preview.py")
        .canonicalize()
        .context("找不到 Eclipse 源码中的界面预览工具")?;
    ensure!(path.is_file(), "无效的界面预览工具");
    Ok(path)
}

pub(super) fn tool() -> Value {
    json!({
        "name": NAME,
        "description": "Render a generated Eclipse UI on an isolated display. Returns visible text, layout bounds and an optional PNG. No live desktop or session is captured.",
        "inputSchema": {
            "type": "object", "required": ["surface"], "additionalProperties": false,
            "properties": {
                "surface": {"type": "string", "enum": SURFACES},
                "theme": {"type": "string", "enum": THEMES, "default": "sky_blue"},
                "language": {"type": "string", "enum": ["zh", "en"], "default": "zh"},
                "width": {"type": "integer", "minimum": 360, "maximum": 1240,
                    "description": "Host panels 360–600, menu gallery 1100–1240, launcher 560–1240."},
                "long_names": {"type": "boolean", "default": false},
                "include_image": {"type": "boolean", "default": true}
            }
        }
    })
}

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Options {
    surface: String,
    theme: String,
    language: String,
    width: Option<u32>,
    long_names: bool,
    include_image: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            surface: String::new(),
            theme: "sky_blue".into(),
            language: "zh".into(),
            width: None,
            long_names: false,
            include_image: true,
        }
    }
}

impl Options {
    pub(super) fn parse(value: &Value) -> Result<Self> {
        ensure!(
            value.is_object() && value.get("width") != Some(&Value::Null),
            "无效的预览参数"
        );
        let mut options: Self = serde_json::from_value(value.clone())?;
        ensure!(
            SURFACES.contains(&options.surface.as_str()),
            "请选择受支持的预览页面"
        );
        ensure!(THEMES.contains(&options.theme.as_str()), "不支持的预览主题");
        ensure!(
            matches!(options.language.as_str(), "zh" | "en"),
            "不支持的预览语言"
        );
        let (min, default, max) = match options.surface.as_str() {
            "host-sessions" | "host-send" => (360, 480, 600),
            "menus" => (1100, 1100, 1240),
            _ => (560, 1100, 1240),
        };
        let width = options.width.get_or_insert(default);
        ensure!(
            (min..=max).contains(width),
            "此页面的宽度范围是 {min} 至 {max}"
        );
        Ok(options)
    }

    pub(super) fn render(&self, runner: &Path) -> Result<Vec<Value>> {
        let output = Command::new("python3")
            .arg("-B")
            .arg(runner)
            .arg(serde_json::to_string(self)?)
            .output()
            .context("无法启动本地界面预览")?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        serde_json::from_slice(&output.stdout).context("预览结果格式错误")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_only_accepts_generated_scenes_and_bounded_dimensions() {
        for surface in SURFACES {
            let options = Options::parse(&json!({"surface": surface})).unwrap();
            assert!(options.width.is_some());
        }
        for invalid in [
            json!({}),
            json!({"surface":"desktop"}),
            json!({"surface":"menus","width":560}),
            json!({"surface":"host-send","width":601}),
            json!({"surface":"devices","width":null}),
            json!({"surface":"devices","command":"run"}),
            json!({"surface":"devices","path":"out.png"}),
            json!({"surface":"devices","language":"other"}),
        ] {
            assert!(Options::parse(&invalid).is_err(), "{invalid}");
        }
    }
}
