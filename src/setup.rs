//! 首次启动与 `--init` 共用的连接配置向导。

use crate::api::{self, EndpointState, ValidationOutcome};
use crate::config::{
    AppConfig, normalize_base_url, normalize_device_access_hint, normalize_username, save_config_to,
};
use crate::credentials::CredentialStore;
use reqwest::Client;
use std::io::{self, IsTerminal, Write};
use std::path::Path;

const INPUT_ENDED_MESSAGE: &str = "输入已结束，初始化已取消，配置未保存。";

pub trait Prompter {
    /// 普通输入行（去掉行尾换行），终端输入结束返回错误。
    fn line(&mut self, prompt: &str) -> Result<String, String>;
    /// 秘密输入行：交互式终端中不回显。
    fn secret(&mut self, prompt: &str) -> Result<String, String>;
}

/// 使用标准输入/输出的终端向导。
///
/// 在真实终端里访问密钥不回显；当标准输入被重定向（管道或文件）时按普通行读取，
/// 便于自动化测试。
pub struct ConsolePrompter {
    interactive: bool,
}

impl ConsolePrompter {
    pub fn new() -> Self {
        Self {
            interactive: io::stdin().is_terminal(),
        }
    }

    fn read_line(&mut self, prompt: &str) -> Result<String, String> {
        print!("{prompt}");
        io::stdout()
            .flush()
            .map_err(|err| format!("无法写入标准输出：{err}"))?;
        let mut input = String::new();
        let read = io::stdin()
            .read_line(&mut input)
            .map_err(|err| format!("读取输入失败：{err}"))?;
        if read == 0 {
            return Err(INPUT_ENDED_MESSAGE.to_string());
        }
        Ok(input.trim_end_matches(['\r', '\n']).to_string())
    }
}

impl Default for ConsolePrompter {
    fn default() -> Self {
        Self::new()
    }
}

impl Prompter for ConsolePrompter {
    fn line(&mut self, prompt: &str) -> Result<String, String> {
        self.read_line(prompt)
    }

    fn secret(&mut self, prompt: &str) -> Result<String, String> {
        if !self.interactive {
            return self.read_line(prompt);
        }

        print!("{prompt}");
        io::stdout()
            .flush()
            .map_err(|err| format!("无法写入标准输出：{err}"))?;
        let value = rpassword::read_password()
            .map_err(|_| "无法读取访问密钥（输入不可用或被取消）。".to_string())?;
        println!();
        Ok(value)
    }
}

#[derive(Debug)]
pub struct SetupSuccess {
    pub config: AppConfig,
    pub endpoint: EndpointState,
}

pub fn describe_endpoint_state(state: &EndpointState) -> String {
    match state {
        EndpointState::Disconnected => {
            "验证成功：已连接实例，会话端点可用。单次询问和持续对话均可使用。".to_string()
        }
        EndpointState::Connected => {
            "验证成功：已连接实例，但已有另一台客户端在使用持续连接。单次询问可照常使用；启动持续对话可能接管另一台设备。"
                .to_string()
        }
        EndpointState::Other(value) => {
            format!("验证成功：已找到会话端点（当前连接状态：{value}）。")
        }
    }
}

pub fn describe_validation_failure(outcome: &ValidationOutcome) -> String {
    match outcome {
        ValidationOutcome::Ready(state) => describe_endpoint_state(state),
        ValidationOutcome::EndpointDisabled => {
            "实例已连接，但会话端点未开启。请前往「运行设置 → 唤醒与主对话 → 主对话 → 会话端点」开启并保存，再次验证。若没有该开关，请检查实例版本。"
                .to_string()
        }
        ValidationOutcome::InvalidToken => {
            "访问密钥无效，请重新输入管理令牌。".to_string()
        }
        ValidationOutcome::InvalidAddress => {
            "请检查 SakuBot 地址：请核对端口、路径前缀和反向代理配置。".to_string()
        }
        ValidationOutcome::Unreachable => {
            "暂时无法连接实例，请检查网络、地址和证书后重试。".to_string()
        }
        ValidationOutcome::UnexpectedStatus(status) => {
            format!("验证失败：实例返回 HTTP {status}，请稍后重试或检查实例状态。")
        }
    }
}

/// 是否明确回答「是」。只有 `y`、`yes`、`是`（忽略大小写和首尾空白）算同意；
/// 直接回车、`n`、其他内容一律按默认的否处理。
pub fn is_yes(answer: &str) -> bool {
    matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes" | "是"
    )
}

/// 初始化末尾的设备访问记录。
///
/// 先询问实例能否访问此设备，默认否（直接回车、EOF 或非肯定回答都不记录任何内容）。
/// 只有明确回答是，才继续询问并记录 Agent 访问这台电脑的提示词；提示词必须非空且为单行。
fn prompt_device_access(prompter: &mut dyn Prompter) -> Result<Option<String>, String> {
    let answer = match prompter.line("该 SakuBot 实例能不能访问到此设备？(y/N)：") {
        Ok(answer) => answer,
        // 非交互输入在默认答案处结束，等价于直接回车选择 N；其他 IO 错误仍向上传递。
        Err(err) if err == INPUT_ENDED_MESSAGE => return Ok(None),
        Err(err) => return Err(err),
    };
    if !is_yes(&answer) {
        return Ok(None);
    }

    loop {
        let input = prompter.line("Agent 如何访问到这台电脑（提示词）：")?;
        match normalize_device_access_hint(&input) {
            Ok(Some(hint)) => return Ok(Some(hint)),
            Ok(None) => println!("访问提示不能为空，请描述 Agent 如何访问到这台电脑。"),
            Err(err) => println!("{err}"),
        }
    }
}

/// 运行向导：填写地址、令牌、只读验证、可选用户名 → 可选设备访问记录 → 保存。
///
/// 令牌先写入本地凭据文件（以规范化后的实例地址为账户），再把不含密钥的配置写入磁盘。
/// 重配置到新地址时，仅在新配置保存成功后才清理旧地址的令牌。
pub async fn run_setup(
    client: &Client,
    store: &dyn CredentialStore,
    config_path: &Path,
    existing: Option<&AppConfig>,
    prompter: &mut dyn Prompter,
) -> Result<SetupSuccess, String> {
    println!("—— SakuBot 连接初始化 ——");
    println!("访问密钥仅保存在本地凭据文件，不会写入配置文件。");

    let address = loop {
        let input = prompter.line("SakuBot 地址（例如 https://bot.example.com）：")?;
        match normalize_base_url(&input) {
            Ok(address) => break address,
            Err(err) => println!("{err}"),
        }
    };
    loop {
        let token = loop {
            let input = prompter.secret("访问密钥（管理令牌，输入时不回显）：")?;
            let token = input.trim().to_string();
            match api::authorization_header(&token) {
                Ok(_) => break token,
                Err(err) => println!("{err} 请重新输入。"),
            }
        };

        print!("正在验证连接…");
        let _ = io::stdout().flush();
        let outcome = api::validate_connection(client, &address, &token).await;
        println!();

        match outcome {
            ValidationOutcome::Ready(state) => {
                println!("{}", describe_endpoint_state(&state));
                let username = loop {
                    let input = prompter.line("用户名（可选，直接回车留空）：")?;
                    match normalize_username(&input) {
                        Ok(username) => break username,
                        Err(err) => {
                            println!("{err}");
                        }
                    }
                };
                let mut config = AppConfig::new(address.clone(), username.clone());
                config.device_access_hint = prompt_device_access(prompter)?;

                store.set_token(&config.base_url, &token)?;
                if let Err(err) = save_config_to(config_path, &config) {
                    // 没有旧配置或换到了新地址时，不留下孤立的凭据。
                    if existing.is_none_or(|old| old.base_url != config.base_url) {
                        let _ = store.delete_token(&config.base_url);
                    }
                    return Err(err);
                }

                if let Some(old) = existing
                    && old.base_url != config.base_url
                    && let Err(err) = store.delete_token(&old.base_url)
                {
                    println!("提示：{err} 可稍后手动清理旧凭据。");
                }

                return Ok(SetupSuccess {
                    config,
                    endpoint: state,
                });
            }
            ValidationOutcome::InvalidToken => {
                println!("验证失败：{}", describe_validation_failure(&outcome));
                // 地址不变，只重新输入并验证令牌。
            }
            other => {
                println!("验证失败：{}", describe_validation_failure(&other));
                return Err(
                    "连接验证未通过，配置未保存。请根据上面的提示修正后重新运行 `camellya --init`。"
                        .to_string(),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct ScriptedPrompter {
        answers: VecDeque<Result<String, String>>,
        prompts: Vec<String>,
    }

    impl ScriptedPrompter {
        fn new(answers: &[&str]) -> Self {
            Self {
                answers: answers
                    .iter()
                    .map(|answer| Ok((*answer).to_string()))
                    .collect(),
                prompts: Vec::new(),
            }
        }
    }

    impl Prompter for ScriptedPrompter {
        fn line(&mut self, prompt: &str) -> Result<String, String> {
            self.prompts.push(prompt.to_string());
            self.answers
                .pop_front()
                .unwrap_or_else(|| Err(INPUT_ENDED_MESSAGE.to_string()))
        }

        fn secret(&mut self, prompt: &str) -> Result<String, String> {
            self.line(prompt)
        }
    }

    #[test]
    fn validation_messages_distinguish_connected_and_disconnected() {
        let disconnected =
            describe_validation_failure(&ValidationOutcome::Ready(EndpointState::Disconnected));
        assert!(disconnected.contains("验证成功"));
        assert!(disconnected.contains("均可使用"));

        let connected =
            describe_validation_failure(&ValidationOutcome::Ready(EndpointState::Connected));
        assert!(connected.contains("已有另一台客户端"));
        assert!(connected.contains("接管"));
        assert!(connected.contains("单次询问可照常使用"));
    }

    #[test]
    fn validation_messages_cover_required_failure_modes() {
        let disabled = describe_validation_failure(&ValidationOutcome::EndpointDisabled);
        assert!(disabled.contains("会话端点"));
        assert!(disabled.contains("运行设置"));
        assert!(disabled.contains("实例版本"));

        assert!(describe_validation_failure(&ValidationOutcome::InvalidToken).contains("密钥无效"));
        assert!(describe_validation_failure(&ValidationOutcome::InvalidAddress).contains("地址"));
        assert!(describe_validation_failure(&ValidationOutcome::Unreachable).contains("证书"));
        assert!(
            describe_validation_failure(&ValidationOutcome::UnexpectedStatus(503)).contains("503")
        );
    }

    #[test]
    fn yes_parser_requires_explicit_affirmative_answer() {
        for answer in ["y", "Y", "yes", " YES ", "是"] {
            assert!(is_yes(answer), "{answer:?} should be accepted");
        }
        for answer in ["", " ", "n", "N", "no", "不确定", "yep"] {
            assert!(!is_yes(answer), "{answer:?} should be treated as no");
        }
    }

    #[test]
    fn device_access_is_not_recorded_when_answer_is_no_or_missing() {
        for answers in [&[][..], &[""], &["n"], &["N"], &["不确定"]] {
            let mut prompter = ScriptedPrompter::new(answers);
            let hint = prompt_device_access(&mut prompter).unwrap();
            assert_eq!(hint, None);
            // 只问了第一个问题；默认否时绝不进入提示词步骤。
            assert_eq!(prompter.prompts.len(), 1);
            assert!(prompter.prompts[0].contains("该 SakuBot 实例能不能访问到此设备？(y/N)"));
        }
    }

    #[test]
    fn device_access_yes_records_non_empty_single_line_hint() {
        let mut prompter = ScriptedPrompter::new(&[
            "Y",
            "",
            "   ",
            "  通过 Tailscale SSH 访问 actre@100.64.0.10  ",
        ]);
        let hint = prompt_device_access(&mut prompter).unwrap();
        assert_eq!(
            hint.as_deref(),
            Some("通过 Tailscale SSH 访问 actre@100.64.0.10")
        );
        assert_eq!(prompter.prompts.len(), 4);
        assert_eq!(prompter.prompts[1], "Agent 如何访问到这台电脑（提示词）：");

        let mut eof_after_yes = ScriptedPrompter::new(&["y"]);
        assert!(prompt_device_access(&mut eof_after_yes).is_err());
    }
}
