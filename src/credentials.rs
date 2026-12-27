//! 访问密钥存储。令牌按实例地址保存在配置目录下的 `credentials.json`，不写入 `config.json`。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub const CREDENTIALS_FILE_NAME: &str = "credentials.json";
const CREDENTIALS_VERSION: u32 = 1;

pub trait CredentialStore {
    fn set_token(&self, base_url: &str, token: &str) -> Result<(), String>;
    fn get_token(&self, base_url: &str) -> Result<String, String>;
    fn delete_token(&self, base_url: &str) -> Result<(), String>;
}

#[derive(Debug, Serialize, Deserialize)]
struct CredentialsFile {
    #[serde(default = "credentials_version")]
    version: u32,
    #[serde(default)]
    tokens: BTreeMap<String, String>,
}

fn credentials_version() -> u32 {
    CREDENTIALS_VERSION
}

impl Default for CredentialsFile {
    fn default() -> Self {
        Self {
            version: CREDENTIALS_VERSION,
            tokens: BTreeMap::new(),
        }
    }
}

/// 将令牌保存在配置目录下的本地凭据文件。
#[derive(Debug, Clone)]
pub struct FileCredentialStore {
    path: PathBuf,
}

impl FileCredentialStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// 使用与配置文件相同的目录：`<配置目录>/credentials.json`。
    pub fn from_config_path(config_path: &Path) -> Self {
        Self::new(config_path.with_file_name(CREDENTIALS_FILE_NAME))
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> Result<CredentialsFile, String> {
        let content = match fs::read_to_string(&self.path) {
            Ok(content) => content,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(CredentialsFile::default());
            }
            Err(err) => {
                return Err(format!("无法读取凭据文件 {}：{err}", self.path.display()));
            }
        };

        let credentials: CredentialsFile = serde_json::from_str(&content).map_err(|_| {
            format!(
                "凭据文件 {} 格式无效。请删除该文件后运行 `camellya --init` 重新配置。",
                self.path.display()
            )
        })?;
        if credentials.version != CREDENTIALS_VERSION {
            return Err(format!(
                "凭据文件 {} 的版本不受支持。请删除该文件后运行 `camellya --init` 重新配置。",
                self.path.display()
            ));
        }
        Ok(credentials)
    }

    fn save(&self, credentials: &CredentialsFile) -> Result<(), String> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .map_err(|err| format!("无法创建凭据目录 {}：{err}", parent.display()))?;

        let mut json = serde_json::to_string_pretty(credentials)
            .map_err(|_| "无法序列化凭据文件。".to_string())?;
        json.push('\n');

        let temp_path = parent.join(format!(
            ".{CREDENTIALS_FILE_NAME}.tmp-{}",
            std::process::id()
        ));
        let _ = fs::remove_file(&temp_path);
        if let Err(err) = write_private_file(&temp_path, json.as_bytes()) {
            let _ = fs::remove_file(&temp_path);
            return Err(format!("无法写入凭据文件 {}：{err}", temp_path.display()));
        }
        if let Err(err) = fs::rename(&temp_path, &self.path) {
            let _ = fs::remove_file(&temp_path);
            return Err(format!("无法保存凭据文件 {}：{err}", self.path.display()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

fn write_private_file(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(content)?;
    file.sync_all()?;
    Ok(())
}

impl CredentialStore for FileCredentialStore {
    fn set_token(&self, base_url: &str, token: &str) -> Result<(), String> {
        if token.is_empty() {
            return Err("访问密钥不能为空。".to_string());
        }
        let mut credentials = self.load()?;
        credentials
            .tokens
            .insert(base_url.to_string(), token.to_string());
        self.save(&credentials)
    }

    fn get_token(&self, base_url: &str) -> Result<String, String> {
        self.load()?.tokens.get(base_url).cloned().ok_or_else(|| {
            format!(
                "凭据文件 {} 中没有该实例的访问密钥，请运行 `camellya --init` 重新配置。",
                self.path.display()
            )
        })
    }

    fn delete_token(&self, base_url: &str) -> Result<(), String> {
        let mut credentials = self.load()?;
        if credentials.tokens.remove(base_url).is_some() {
            self.save(&credentials)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "camellya-credentials-test-{}",
                Uuid::new_v4().simple()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn store(&self) -> FileCredentialStore {
            FileCredentialStore::new(self.0.join(CREDENTIALS_FILE_NAME))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn stores_tokens_by_instance_and_deletes() {
        let dir = TempDir::new();
        let store = dir.store();

        store.set_token("https://a.example.com", "token-a").unwrap();
        store
            .set_token("https://b.example.com/prefix", "token-b")
            .unwrap();
        assert_eq!(store.get_token("https://a.example.com").unwrap(), "token-a");
        assert_eq!(
            store.get_token("https://b.example.com/prefix").unwrap(),
            "token-b"
        );

        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(store.path()).unwrap()).unwrap();
        assert_eq!(json["version"], 1);
        assert_eq!(json["tokens"]["https://a.example.com"], "token-a");

        store.delete_token("https://a.example.com").unwrap();
        assert!(store.get_token("https://a.example.com").is_err());
        assert_eq!(
            store.get_token("https://b.example.com/prefix").unwrap(),
            "token-b"
        );
        store.delete_token("https://missing.example.com").unwrap();
    }

    #[test]
    fn missing_file_reports_missing_token_without_creating_file() {
        let dir = TempDir::new();
        let store = dir.store();
        let err = store.get_token("https://missing.example.com").unwrap_err();
        assert!(err.contains("没有该实例的访问密钥"));
        assert!(!store.path().exists());
        store.delete_token("https://missing.example.com").unwrap();
        assert!(!store.path().exists());
    }

    #[test]
    fn rejected_non_object_or_corrupt_credential_file() {
        let dir = TempDir::new();
        let store = dir.store();
        fs::write(store.path(), "{not json").unwrap();
        let err = store.get_token("https://a.example.com").unwrap_err();
        assert!(err.contains("格式无效"));

        fs::write(store.path(), r#"{"version":99,"tokens":{}}"#).unwrap();
        let err = store.get_token("https://a.example.com").unwrap_err();
        assert!(err.contains("版本不受支持"));
    }

    #[cfg(unix)]
    #[test]
    fn creates_credential_file_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new();
        let store = dir.store();
        store.set_token("https://a.example.com", "token-a").unwrap();
        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
