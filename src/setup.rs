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
    /// 是否实际保存了新的配置或凭据；保留现有配置时为 `false`。
    pub changed: bool,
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

/// 初始化末尾（或修改现有配置时）的设备访问记录。
///
/// - 原先未启用：默认否（直接回车、EOF 或非肯定回答都不记录）。明确回答是后必须填写非空单行提示词。
/// - 原先已启用：默认保留（直接回车、EOF 或非否定回答继续启用）；只有明确回答否才清除。
///   继续启用时，提示词留空或 EOF 都表示保留原提示词，输入新值才覆盖。
fn prompt_device_access(
    prompter: &mut dyn Prompter,
    existing_hint: Option<&str>,
) -> Result<Option<String>, String> {
    let already_enabled = existing_hint.is_some();
    let question = if already_enabled {
        "该 SakuBot 实例能不能访问到此设备？(Y/n)："
    } else {
        "该 SakuBot 实例能不能访问到此设备？(y/N)："
    };
    let answer = match prompter.line(question) {
        Ok(answer) => Some(answer),
        // 非交互输入在默认答案处结束：原先未启用按 N，原先已启用按 Y 保留。
        Err(err) if err == INPUT_ENDED_MESSAGE => None,
        Err(err) => return Err(err),
    };

    let wants_access = match answer.as_deref() {
        None => already_enabled,
        Some(answer) if already_enabled => !matches!(
            answer.trim().to_ascii_lowercase().as_str(),
            "n" | "no" | "否"
        ),
        Some(answer) => is_yes(answer),
    };
    if !wants_access {
        return Ok(None);
    }

    match existing_hint {
        Some(existing) => loop {
            let input = match prompter.line("Agent 如何访问到这台电脑（提示词，置空则不修改）：")
            {
                Ok(input) => input,
                // 修改时在提示词处结束输入，按置空处理，保留已有提示。
                Err(err) if err == INPUT_ENDED_MESSAGE => return Ok(Some(existing.to_string())),
                Err(err) => return Err(err),
            };
            match normalize_device_access_hint(&input) {
                Ok(None) => return Ok(Some(existing.to_string())),
                Ok(Some(hint)) => return Ok(Some(hint)),
                Err(err) => println!("{err}"),
            }
        },
        None => loop {
            let input = prompter.line("Agent 如何访问到这台电脑（提示词）：")?;
            match normalize_device_access_hint(&input) {
                Ok(Some(hint)) => return Ok(Some(hint)),
                Ok(None) => println!("访问提示不能为空，请描述 Agent 如何访问到这台电脑。"),
                Err(err) => println!("{err}"),
            }
        },
    }
}

/// 已验证可连接的现有配置，以及本次是否修改连接配置（地址、访问密钥）。
struct ConnectionEdit<'a> {
    existing: &'a AppConfig,
    existing_token: &'a str,
    existing_state: EndpointState,
    modify_connection: bool,
}

/// 修改已验证可连接的现有配置。
///
/// `modify_connection` 为否时跳过连接配置（地址、访问密钥），但仍允许修改提示配置
/// （用户名、设备访问提示词）；提示配置全部置空时保留原值，不写入任何文件。
///
/// 安全约束：如果地址发生变化，不能把旧地址的访问密钥发给新地址；此时必须输入新令牌并重新验证。
async fn modify_existing(
    client: &Client,
    store: &dyn CredentialStore,
    config_path: &Path,
    edit: ConnectionEdit<'_>,
    prompter: &mut dyn Prompter,
) -> Result<SetupSuccess, String> {
    let ConnectionEdit {
        existing,
        existing_token,
        existing_state,
        modify_connection,
    } = edit;
    let (address, token, state) = if modify_connection {
        let address = loop {
            let prompt = format!(
                "SakuBot 实例地址（当前：{}，置空则不修改）：",
                existing.base_url
            );
            let input = prompter.line(&prompt)?;
            if input.trim().is_empty() {
                break existing.base_url.clone();
            }
            match normalize_base_url(&input) {
                Ok(address) => break address,
                Err(err) => println!("{err}"),
            }
        };

        let (token, state) = loop {
            let token_prompt = if address == existing.base_url {
                "访问密钥（置空则不修改）："
            } else {
                "访问密钥（地址已变更，请输入新地址的访问密钥）："
            };
            let input = prompter.secret(token_prompt)?;
            let token = input.trim().to_string();
            if token.is_empty() {
                if address == existing.base_url {
                    break (existing_token.to_string(), existing_state.clone());
                }
                println!("地址已变更，不能沿用旧地址的访问密钥，请输入新地址的访问密钥。");
                continue;
            }
            if let Err(err) = api::authorization_header(&token) {
                println!("{err} 请重新输入。");
                continue;
            }
            if address == existing.base_url && token == existing_token {
                break (token, existing_state.clone());
            }

            print!("正在验证连接…");
            let _ = io::stdout().flush();
            let outcome = api::validate_connection(client, &address, &token).await;
            println!();
            match outcome {
                ValidationOutcome::Ready(state) => {
                    println!("{}", describe_endpoint_state(&state));
                    break (token, state);
                }
                ValidationOutcome::InvalidToken => {
                    println!("验证失败：{}", describe_validation_failure(&outcome));
                    // 地址不变，只重新输入并验证令牌；此时置空会保留原令牌。
                }
                other => {
                    println!("验证失败：{}", describe_validation_failure(&other));
                    return Err("连接验证未通过，原配置未修改。".to_string());
                }
            }
        };
        (address, token, state)
    } else {
        // 不修改连接配置：完全跳过地址和访问密钥提示，沿用已验证的地址、密钥和连接状态。
        (
            existing.base_url.clone(),
            existing_token.to_string(),
            existing_state.clone(),
        )
    };

    let current_username = existing.username.as_deref().unwrap_or("未设置");
    let username = loop {
        let prompt = format!("用户名（当前：{current_username}，置空则不修改）：");
        let input = match prompter.line(&prompt) {
            Ok(input) => input,
            Err(err) if err == INPUT_ENDED_MESSAGE => break existing.username.clone(),
            Err(err) => return Err(err),
        };
        if input.trim().is_empty() {
            break existing.username.clone();
        }
        match normalize_username(&input) {
            Ok(username) => break username,
            Err(err) => println!("{err}"),
        }
    };

    let address_changed = address != existing.base_url;
    let mut config = AppConfig::new(address, username);
    // 更换实例地址时不沿用旧实例的设备访问提示，避免把本机访问方式带给另一个实例；
    // 新地址默认不启用，只有用户明确回答是才重新填写。
    let reusable_hint = if address_changed {
        None
    } else {
        existing.device_access_hint.as_deref()
    };
    config.device_access_hint = prompt_device_access(prompter, reusable_hint)?;

    let token_changed = token != existing_token;
    if address_changed || token_changed {
        store.set_token(&config.base_url, &token)?;
    }
    let config_changed = &config != existing;
    if config_changed && let Err(err) = save_config_to(config_path, &config) {
        if address_changed {
            let _ = store.delete_token(&config.base_url);
        }
        return Err(err);
    }
    if address_changed && let Err(err) = store.delete_token(&existing.base_url) {
        println!("提示：{err} 可稍后手动清理旧凭据。");
    }

    let changed = address_changed || token_changed || config_changed;
    Ok(SetupSuccess {
        config,
        endpoint: state,
        changed,
    })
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

    // 先只读验证现有配置；只有确实可连接时才询问是否修改，避免用失效配置误导用户。
    if let Some(old) = existing
        && let Ok(old_token) = store.get_token(&old.base_url)
    {
        print!("正在验证当前配置…");
        let _ = io::stdout().flush();
        let outcome = api::validate_connection(client, &old.base_url, &old_token).await;
        println!();
        match outcome {
            ValidationOutcome::Ready(state) => {
                println!("当前配置可连接：{}", old.base_url);
                let modify = match prompter.line("是否修改连接配置？(y/N)：") {
                    Ok(answer) => is_yes(&answer),
                    Err(err) if err == INPUT_ENDED_MESSAGE => false,
                    Err(err) => return Err(err),
                };
                // 不修改连接配置时仍继续询问提示配置（用户名、设备访问提示词），不是直接退出。
                return modify_existing(
                    client,
                    store,
                    config_path,
                    ConnectionEdit {
                        existing: old,
                        existing_token: &old_token,
                        existing_state: state,
                        modify_connection: modify,
                    },
                    prompter,
                )
                .await;
            }
            _ => println!("当前配置不可用，继续完整初始化。"),
        }
    }

    let address = loop {
        let input = prompter.line("SakuBot 实例地址：")?;
        match normalize_base_url(&input) {
            Ok(address) => break address,
            Err(err) => println!("{err}"),
        }
    };
    loop {
        let token = loop {
            let input = prompter.secret("访问密钥：")?;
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
                config.device_access_hint = prompt_device_access(prompter, None)?;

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
                    changed: true,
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
            let hint = prompt_device_access(&mut prompter, None).unwrap();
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
        let hint = prompt_device_access(&mut prompter, None).unwrap();
        assert_eq!(
            hint.as_deref(),
            Some("通过 Tailscale SSH 访问 actre@100.64.0.10")
        );
        assert_eq!(prompter.prompts.len(), 4);
        assert_eq!(prompter.prompts[1], "Agent 如何访问到这台电脑（提示词）：");

        let mut eof_after_yes = ScriptedPrompter::new(&["y"]);
        assert!(prompt_device_access(&mut eof_after_yes, None).is_err());
    }

    #[test]
    fn existing_device_access_is_kept_by_default_and_cleared_only_explicitly() {
        let existing = "通过 SSH 访问 actre@192.168.1.10";
        // 直接回车、EOF、继续启用但提示词留空或 EOF：都保留原提示。
        for answers in [&[][..], &[""], &["Y"], &["y", ""], &["y", "   "]] {
            let mut prompter = ScriptedPrompter::new(answers);
            let hint = prompt_device_access(&mut prompter, Some(existing)).unwrap();
            assert_eq!(hint.as_deref(), Some(existing), "answers: {answers:?}");
        }
        let mut prompter = ScriptedPrompter::new(&[]);
        prompt_device_access(&mut prompter, Some(existing)).unwrap();
        assert_eq!(prompter.prompts.len(), 2);
        assert!(prompter.prompts[0].contains("(Y/n)"));
        assert_eq!(
            prompter.prompts[1],
            "Agent 如何访问到这台电脑（提示词，置空则不修改）："
        );

        // 输入新值则覆盖旧提示。
        let mut changed = ScriptedPrompter::new(&["y", "  改用 Tailscale SSH 访问  "]);
        assert_eq!(
            prompt_device_access(&mut changed, Some(existing))
                .unwrap()
                .as_deref(),
            Some("改用 Tailscale SSH 访问")
        );

        // 只有明确否定才清除；清除时不再询问新提示词。
        for answers in [&["n"][..], &["N"], &["no"], &["否"]] {
            let mut prompter = ScriptedPrompter::new(answers);
            assert_eq!(
                prompt_device_access(&mut prompter, Some(existing)).unwrap(),
                None
            );
            assert_eq!(prompter.prompts.len(), 1);
        }
    }
}
