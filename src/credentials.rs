//! 访问密钥存储抽象。默认实现把令牌交给操作系统的凭据库，绝不写入项目配置。

use keyring::Entry;

/// 凭据库中的服务名。账户名是规范化后的实例基础地址，因此不同实例互不覆盖。
pub const KEYRING_SERVICE: &str = "camellya-cli";

pub trait CredentialStore {
    fn set_token(&self, base_url: &str, token: &str) -> Result<(), String>;
    fn get_token(&self, base_url: &str) -> Result<String, String>;
    fn delete_token(&self, base_url: &str) -> Result<(), String>;
}

/// 使用系统凭据库：Windows Credential Manager、macOS Keychain、
/// Linux Secret Service（需要可用的桌面密钥环服务）。
#[derive(Debug, Default, Clone, Copy)]
pub struct KeyringStore;

impl KeyringStore {
    fn entry(base_url: &str) -> Result<Entry, String> {
        Entry::new(KEYRING_SERVICE, base_url)
            .map_err(|_| "无法打开系统凭据库。请确认系统凭据服务可用后重试。".to_string())
    }
}

impl CredentialStore for KeyringStore {
    fn set_token(&self, base_url: &str, token: &str) -> Result<(), String> {
        Self::entry(base_url)?.set_password(token).map_err(|_| {
            "无法把访问密钥保存到系统凭据库。请确认系统凭据服务可用后重试。".to_string()
        })
    }

    fn get_token(&self, base_url: &str) -> Result<String, String> {
        match Self::entry(base_url)?.get_password() {
            Ok(token) => Ok(token),
            Err(keyring::Error::NoEntry) => Err(
                "系统凭据库中没有该实例的访问密钥，请运行 `camellya --init` 重新配置。".to_string(),
            ),
            Err(_) => Err(
                "无法从系统凭据库读取访问密钥，请确认系统凭据服务可用，或运行 `camellya --init` 重新配置。"
                    .to_string(),
            ),
        }
    }

    fn delete_token(&self, base_url: &str) -> Result<(), String> {
        match Self::entry(base_url)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err("无法清理旧实例在系统凭据库中的访问密钥。".to_string()),
        }
    }
}
