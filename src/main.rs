mod api;
mod chat;
mod config;
mod credentials;
mod progress;
mod protocol;
mod setup;
mod sse;
mod terminal;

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
    /// 连接后发送的首条消息；多个参数用空格拼接，回复后继续聊天
    #[arg(value_name = "消息", conflicts_with_all = ["init", "headless"])]
    message: Vec<String>,

    /// 无头模式：多个参数用空格拼成一个问题，输出回复后退出（需先初始化）
    #[arg(long, value_name = "问题", num_args = 1.., action = clap::ArgAction::Set, conflicts_with = "init")]
    headless: Option<Vec<String>>,

    /// 仅首轮附带目标对象原文，不读取或上传文件
    #[arg(short, long, value_name = "目标", conflicts_with = "init", value_parser = parse_target)]
    target: Option<String>,

    /// 初始化或修改连接配置：先验证现有配置是否可连接，再按需修改
    #[arg(long)]
    init: bool,
}

fn parse_target(value: &str) -> Result<String, String> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err("目标对象必须是非空单行文本".into());
    }
    Ok(value.to_owned())
}

impl Cli {
    fn initial_message(&self) -> Result<Option<String>, String> {
        let parts = self.headless.as_ref().unwrap_or(&self.message);
        if parts.is_empty() {
            return Ok(None);
        }
        let text = parts.join(" ");
        protocol::validate_outgoing_text(&text)?;
        Ok(Some(text))
    }
}

async fn run(cli: Cli) -> Result<ExitCode, String> {
    let initial_message = cli.initial_message()?;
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

    if let (Some(_), Some(question)) = (&cli.headless, &initial_message) {
        let stdout = io::stdout();
        let stderr = io::stderr();
        let mut out = stdout.lock();
        let mut status_out = stderr.lock();
        let status = api::ask_once(
            &client,
            &config,
            &token,
            question,
            cli.target.as_deref(),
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

    chat::run_chat(&config, &token, initial_message, cli.target).await?;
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
    use super::{Cli, VERSION};
    use clap::Parser;

    #[test]
    fn joins_message_arguments_and_preserves_quoted_spaces() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).unwrap().initial_message();
        assert_eq!(parse(&["camellya"]).unwrap(), None);
        assert_eq!(
            parse(&["camellya", "字段1", "字段2  字段3"])
                .unwrap()
                .as_deref(),
            Some("字段1 字段2  字段3")
        );
        assert_eq!(
            parse(&["camellya", "--", "-示例"]).unwrap().as_deref(),
            Some("-示例")
        );
        assert!(parse(&["camellya", "  "]).is_err());
    }

    #[test]
    fn target_is_separate_from_the_question() {
        for (args, expected) in [
            (vec!["--target", "a b.txt"], None),
            (vec!["-t", "a b.txt", "首轮"], Some("首轮")),
            (
                vec!["--target", "a b.txt", "--headless", "单轮"],
                Some("单轮"),
            ),
        ] {
            let cli = Cli::try_parse_from(std::iter::once("camellya").chain(args)).unwrap();
            assert_eq!(cli.target.as_deref(), Some("a b.txt"));
            assert_eq!(cli.initial_message().unwrap().as_deref(), expected);
        }
        assert!(Cli::try_parse_from(["camellya", "-t", "a", "--init"]).is_err());
        assert!(Cli::try_parse_from(["camellya", "-t", "a\nb"]).is_err());
    }

    #[test]
    fn headless_joins_arguments_into_one_question() {
        let cli = Cli::try_parse_from(["camellya", "--headless", "字段1", "字段2"]).unwrap();
        assert_eq!(
            cli.initial_message().unwrap().as_deref(),
            Some("字段1 字段2")
        );
        assert!(Cli::try_parse_from(["camellya", "--headless"]).is_err());
        assert!(
            Cli::try_parse_from(["camellya", "--headless", "   "])
                .unwrap()
                .initial_message()
                .is_err()
        );
    }

    #[test]
    fn message_conflicts_with_other_modes() {
        assert!(Cli::try_parse_from(["camellya", "--init", "你好"]).is_err());
        assert!(Cli::try_parse_from(["camellya", "你好", "--headless", "问题"]).is_err());
        assert!(Cli::try_parse_from(["camellya", "--headless", "问题", "--init"]).is_err());
        assert!(Cli::try_parse_from(["camellya", "--init"]).is_ok());
        assert!(Cli::try_parse_from(["camellya", "--headless", "问题"]).is_ok());
    }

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
