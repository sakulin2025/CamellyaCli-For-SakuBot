mod api;
mod chat;
mod config;
mod credentials;
mod protocol;
mod setup;
mod sse;

use clap::Parser;
use credentials::{CredentialStore, FileCredentialStore};
use setup::{Prompter, is_yes};
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

pub const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (built ",
    env!("CAMELLYA_BUILD_TIME"),
    ")"
);

#[derive(Debug, Parser)]
#[command(
    name = "camellya",
    version = VERSION,
    about = "camellya —— SakuBot 会话端点终端客户端（持续对话 / 无头单次问答）"
)]
struct Cli {
    /// 无头模式：只问一次，把回复写到标准输出后退出（首次使用前需先完成初始化）
    #[arg(long, value_name = "问题", conflicts_with = "init")]
    headless: Option<String>,

    /// 初始化或修改连接配置：先验证现有配置是否可连接，再按需修改
    #[arg(long)]
    init: bool,
}

async fn run(cli: Cli) -> Result<ExitCode, String> {
    let config_path: PathBuf = config::config_path()?;
    let store = FileCredentialStore::from_config_path(&config_path);
    let client = api::build_http_client()?;

    if cli.init {
        // 已有配置损坏时，--init 仍应能覆盖修复它。
        let existing = match config::load_config_from(&config_path) {
            Ok(existing) => existing,
            Err(err) => {
                eprintln!("[提示] {err}");
                None
            }
        };
        let mut prompter = setup::ConsolePrompter::new();
        let result = setup::run_setup(
            &client,
            &store,
            &config_path,
            existing.as_ref(),
            &mut prompter,
        )
        .await?;
        if result.changed {
            println!(
                "配置已保存。运行 `camellya` 开始持续对话，或运行 `camellya --headless \"问题\"` 进行单次询问。"
            );
        } else {
            println!("当前配置未修改。");
        }
        return Ok(ExitCode::SUCCESS);
    }

    let config = match config::load_config_from(&config_path)? {
        Some(config) => config,
        None => {
            if cli.headless.is_some() {
                return Err(
                    "尚未完成初始化。请先运行 `camellya --init` 配置 SakuBot 地址、访问密钥和用户名，再使用无头模式。"
                        .to_string(),
                );
            }

            println!("欢迎使用 camellya！首次使用需要先配置 SakuBot 连接。");
            let mut prompter = setup::ConsolePrompter::new();
            let setup =
                setup::run_setup(&client, &store, &config_path, None, &mut prompter).await?;

            if matches!(setup.endpoint, api::EndpointState::Connected) {
                let proceed = prompter
                    .line(
                        "检测到另一台设备正在使用持续会话，现在连接可能接管它。是否仍要启动持续对话？[y/N]：",
                    )
                    .map(|answer| is_yes(&answer))
                    .unwrap_or(false);
                if !proceed {
                    println!("配置已保存，本次未启动持续对话。");
                    println!(
                        "之后可运行 `camellya` 开始持续对话，或运行 `camellya --headless \"问题\"` 进行单次询问。"
                    );
                    return Ok(ExitCode::SUCCESS);
                }
            }

            setup.config
        }
    };

    // 令牌从本地凭据文件读取，以配置中的规范化实例地址为账户；绝不从 URL 或配置文件读取。
    let token = store.get_token(&config.base_url)?;

    if let Some(question) = cli.headless {
        protocol::validate_outgoing_text(&question)?;
        let stdout = io::stdout();
        let stderr = io::stderr();
        let mut out = stdout.lock();
        let mut status_out = stderr.lock();
        let status = api::ask_once(
            &client,
            &config,
            &token,
            &question,
            &mut out,
            &mut status_out,
        )
        .await?;
        let _ = out.flush();
        return Ok(if status.is_done() {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        });
    }

    chat::run_chat(&config, &token).await?;
    Ok(ExitCode::SUCCESS)
}

#[tokio::main]
async fn main() -> ExitCode {
    // reqwest 与 tokio-tungstenite 共用 rustls。使用 aws-lc-rs provider，
    // 其默认密钥交换包含混合后量子组 X25519MLKEM768；只支持经典组的 ring 无法连接要求该组的实例。
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let cli = Cli::parse();
    match run(cli).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("错误：{err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::VERSION;

    /// 回归：实例的 TLS 端点可能只接受混合后量子组 X25519MLKEM768。
    /// ring provider 只提供经典组，会在握手阶段被重置；aws-lc-rs 默认优先提供该混合组。
    #[test]
    fn version_includes_compile_time() {
        assert!(VERSION.starts_with(env!("CARGO_PKG_VERSION")));
        assert!(VERSION.contains(" (built "));
        assert!(VERSION.ends_with("Z)"));
    }

    #[test]
    fn tls_provider_prefers_hybrid_post_quantum_key_exchange() {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        assert_eq!(
            provider.kx_groups.first().map(|group| group.name()),
            Some(rustls::NamedGroup::X25519MLKEM768)
        );
    }
}
