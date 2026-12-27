//! 本地非敏感配置：只保存实例地址、可选用户名，以及可选的设备访问提示。
//! 访问密钥永远不写入这个文件，而是按实例地址保存到同目录的本地凭据文件。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use url::Url;

pub const APP_DIR_NAME: &str = "camellya";
pub const CONFIG_FILE_NAME: &str = "config.json";
pub const CONFIG_DIR_ENV: &str = "CAMELLYA_CONFIG_DIR";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// 用户确认 SakuBot 实例可以访问此设备后，记录的「Agent 如何访问到这台电脑」提示。
    /// `None` 表示未启用设备访问扩展字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_access_hint: Option<String>,
}

impl AppConfig {
    pub fn new(base_url: impl Into<String>, username: Option<String>) -> Self {
        Self {
            base_url: base_url.into(),
            username,
            device_access_hint: None,
        }
    }
}

/// 返回 `camellya` 的配置目录。
///
/// 默认使用操作系统的用户配置目录；设置 `CAMELLYA_CONFIG_DIR` 可以覆盖它
/// （方便测试或多实例隔离）。
pub fn config_dir() -> Result<PathBuf, String> {
    if let Some(custom) = std::env::var_os(CONFIG_DIR_ENV).filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(custom));
    }

    dirs::config_dir()
        .map(|dir| dir.join(APP_DIR_NAME))
        .ok_or_else(|| "无法确定当前用户的配置目录。".to_string())
}

pub fn config_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join(CONFIG_FILE_NAME))
}

/// 从磁盘读取配置。文件不存在时返回 `Ok(None)`。
pub fn load_config_from(path: &Path) -> Result<Option<AppConfig>, String> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "无法读取配置文件 {}：{err}。可运行 `camellya --init` 重新初始化。",
                path.display()
            ));
        }
    };

    let config: AppConfig = serde_json::from_str(&content).map_err(|_| {
        format!(
            "配置文件 {} 格式无效。请运行 `camellya --init` 重新初始化。",
            path.display()
        )
    })?;

    // 读取时重新校验一遍，避免被手工改坏的地址被用于拼接请求。
    let normalized = normalize_base_url(&config.base_url).map_err(|_| {
        format!(
            "配置文件 {} 中的 SakuBot 地址无效。请运行 `camellya --init` 重新初始化。",
            path.display()
        )
    })?;
    let username = normalize_username(config.username.as_deref().unwrap_or("")).map_err(|_| {
        format!(
            "配置文件 {} 中的用户名格式无效。请运行 `camellya --init` 重新初始化。",
            path.display()
        )
    })?;
    let device_access_hint = normalize_device_access_hint(
        config.device_access_hint.as_deref().unwrap_or(""),
    )
    .map_err(|_| {
        format!(
            "配置文件 {} 中的设备访问提示格式无效。请运行 `camellya --init` 重新初始化。",
            path.display()
        )
    })?;

    let mut config = AppConfig::new(normalized, username);
    config.device_access_hint = device_access_hint;
    Ok(Some(config))
}

/// 原子地写入不含密钥的配置。
pub fn save_config_to(path: &Path, config: &AppConfig) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "配置路径无效：缺少父目录。".to_string())?;
    fs::create_dir_all(parent)
        .map_err(|err| format!("无法创建配置目录 {}：{err}", parent.display()))?;

    let mut json =
        serde_json::to_string_pretty(config).map_err(|_| "无法序列化配置。".to_string())?;
    json.push('\n');

    let temp_path = parent.join(format!(".{CONFIG_FILE_NAME}.tmp-{}", std::process::id()));
    fs::write(&temp_path, json)
        .map_err(|err| format!("无法写入配置文件 {}：{err}", temp_path.display()))?;

    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("无法保存配置文件 {}：{err}", path.display()));
    }

    // 配置文件本身不含密钥；在类 Unix 系统上仍然只允许当前用户读写。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }

    Ok(())
}

/// 校验并规范化用户填写的 SakuBot 基础地址。
///
/// - 仅接受 `http` / `https`；
/// - 去掉末尾斜杠，保留反向代理的路径前缀；
/// - 拒绝 URL 内嵌凭据、查询参数和片段，避免把秘密放进 URL。
pub fn normalize_base_url(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("SakuBot 地址不能为空。".to_string());
    }

    let mut url = Url::parse(trimmed)
        .map_err(|_| "地址格式无效，请输入以 http:// 或 https:// 开头的完整地址。".to_string())?;

    match url.scheme() {
        "http" | "https" => {}
        _ => return Err("仅支持 http:// 或 https:// 开头的 SakuBot 地址。".to_string()),
    }

    if url.host_str().is_none() {
        return Err("地址中缺少主机名。".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("SakuBot 地址中不能包含用户名或密码。".to_string());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("SakuBot 地址不能包含查询参数或片段（? 或 #）。".to_string());
    }

    let path = url.path().trim_end_matches('/').to_string();
    url.set_path(&path);
    let normalized = url.as_str().trim_end_matches('/').to_string();
    if normalized.is_empty() {
        return Err("SakuBot 地址无效。".to_string());
    }
    Ok(normalized)
}

/// 规范化可选用户名：去掉首尾空白，空字符串视为未设置。
pub fn normalize_username(input: &str) -> Result<Option<String>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains(['\r', '\n']) {
        return Err("用户名必须是单行文本。".to_string());
    }
    Ok(Some(trimmed.to_string()))
}

/// 规范化设备访问提示：去掉首尾空白，空字符串视为未启用；只接受单行文本。
pub fn normalize_device_access_hint(input: &str) -> Result<Option<String>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains(['\r', '\n']) {
        return Err("访问提示必须是单行文本。".to_string());
    }
    Ok(Some(trimmed.to_string()))
}

/// 当前终端进程的工作目录，用作请求里的「目录」来源字段。
pub fn current_directory() -> Result<String, String> {
    let directory =
        std::env::current_dir().map_err(|err| format!("无法确定当前终端所在目录：{err}"))?;
    let directory = directory.to_string_lossy().into_owned();
    if directory.is_empty() || directory.contains(['\r', '\n']) {
        return Err("当前终端目录为空或包含换行符，无法作为来源字段发送。".to_string());
    }
    Ok(directory)
}

/// 根据基础地址生成会话端点 WebSocket 地址：https -> wss，http -> ws。
pub fn websocket_url(base_url: &str) -> Result<String, String> {
    let ws_base = if let Some(rest) = base_url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base_url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        return Err("SakuBot 地址必须使用 http:// 或 https://。".to_string());
    };
    Ok(format!("{ws_base}/api/conversation/ws"))
}

pub fn sources_url(base_url: &str) -> String {
    format!("{base_url}/api/conversation-sources")
}

pub fn ask_url(base_url: &str) -> String {
    format!("{base_url}/api/conversation/ask")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_base_urls_and_keeps_path_prefix() {
        assert_eq!(
            normalize_base_url("  https://bot.example.com/  ").unwrap(),
            "https://bot.example.com"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:6190/prefix///").unwrap(),
            "http://127.0.0.1:6190/prefix"
        );
        assert_eq!(
            normalize_base_url("HTTPS://Bot.Example.COM:443/proxy/").unwrap(),
            "https://bot.example.com/proxy"
        );
    }

    #[test]
    fn rejects_unsafe_or_unsupported_urls() {
        for input in [
            "",
            "   ",
            "bot.example.com",
            "ftp://bot.example.com",
            "https://bot.example.com/?token=secret",
            "https://bot.example.com/#fragment",
            "https://user:pass@bot.example.com",
            "http://",
        ] {
            assert!(
                normalize_base_url(input).is_err(),
                "should reject {input:?}"
            );
        }
    }

    #[test]
    fn builds_ws_and_wss_urls_with_prefix() {
        assert_eq!(
            websocket_url("https://bot.example.com").unwrap(),
            "wss://bot.example.com/api/conversation/ws"
        );
        assert_eq!(
            websocket_url("http://127.0.0.1:6190/team").unwrap(),
            "ws://127.0.0.1:6190/team/api/conversation/ws"
        );
        assert!(websocket_url("ftp://bot.example.com").is_err());
    }

    #[test]
    fn normalizes_optional_username() {
        assert_eq!(
            normalize_username("  小林  ").unwrap(),
            Some("小林".to_string())
        );
        assert_eq!(normalize_username("   ").unwrap(), None);
        assert!(normalize_username("小\n林").is_err());
    }

    #[test]
    fn saved_config_contains_no_token_field() {
        let config = AppConfig::new("https://bot.example.com", Some("小林".into()));
        let json = serde_json::to_string(&config).unwrap();
        assert!(!json.contains("token"));
        assert!(!json.contains("Bearer"));
        let restored: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, config);
    }

    #[test]
    fn normalizes_device_access_hint_and_rejects_multiline() {
        assert_eq!(
            normalize_device_access_hint("  通过 Tailscale SSH 访问  ").unwrap(),
            Some("通过 Tailscale SSH 访问".to_string())
        );
        assert_eq!(normalize_device_access_hint("   ").unwrap(), None);
        assert!(normalize_device_access_hint("第一行\n第二行").is_err());
    }

    #[test]
    fn device_access_hint_is_optional_and_omitted_when_disabled() {
        let legacy: AppConfig =
            serde_json::from_str(r#"{"base_url":"https://bot.example.com"}"#).unwrap();
        assert_eq!(legacy.device_access_hint, None);
        let json = serde_json::to_string(&legacy).unwrap();
        assert!(!json.contains("device_access_hint"));

        let mut enabled = AppConfig::new("https://bot.example.com", Some("小林".into()));
        enabled.device_access_hint = Some("请通过 SSH 登录用户 actre@192.168.1.20".to_string());
        let json = serde_json::to_string(&enabled).unwrap();
        assert!(json.contains("device_access_hint"));
        let restored: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, enabled);
    }
}
