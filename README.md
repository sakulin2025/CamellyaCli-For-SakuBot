# camellya

`camellya` 是一个用 Rust 编写的 SakuBot 对外会话端点终端客户端。持续对话使用内联输入框和动态进度行，保留终端滚动历史。

- **首次启动引导配置**：填写 SakuBot 地址、管理令牌和可选用户名，验证通过后询问是否允许实例访问此设备，再保存配置。
- **默认持续对话**：使用 WebSocket（`https` → `wss`，`http` → `ws`），收到 `connected` 后才允许输入。
- **无头模式**：`--headless` 对应一次性问答（HTTP POST + SSE），回答写入标准输出后退出。
- 编译产物名为 `camellya`（Windows 下为 `camellya.exe`）。

协议依据见 [doc.md](doc.md)。

## 开源协议

本项目基于 [MIT 协议](LICENSE) 开源。

## 构建

需要 Rust stable（本项目使用 Rust 2024 Edition 开发）。Windows 使用 MSVC 工具链；macOS 需要 Xcode Command Line Tools（如需编译 `aws-lc-sys`，可先执行 `xcode-select --install`，并确认 `cmake` 可用）。

```sh
cargo build --release
# macOS / Linux 产物：target/release/camellya
# Windows 产物：target\release\camellya.exe
```

调试构建产物为 `target/debug/camellya`（Windows 为 `target\debug\camellya.exe`）。也可以直接用 `cargo run -- <参数>`。macOS 下可直接运行 `./target/release/camellya`。

`camellya --version` 输出的版本号后附带 UTC 编译时间，例如 `camellya 0.1.0 (built 2026-12-27T03:48:15Z)`；该时间由 `build.rs` 在编译时生成。

## 首次启动与配置

```sh
camellya
```

首次启动会依次询问：

1. **SakuBot 地址**：例如 `https://bot.example.com` 或本机 `http://127.0.0.1:6190`。只接受 `http` / `https`，末尾斜杠会被去掉，反向代理的路径前缀会保留。
2. **访问密钥**：SakuBot 控制台的管理令牌。在真实终端中输入不回显，程序自动添加 `Bearer ` 前缀。
3. **用户名**：可选，在连接验证成功后询问。留空则不发送 `username` 字段；填写后每次提问都会携带。
4. **该 SakuBot 实例能不能访问到此设备？(y/N)**：默认否。直接回车、输入 `n` 或其他非肯定内容都按否处理，此时不记录任何设备访问信息，后续请求也不会带扩展字段。只有明确输入 `y`、`yes` 或 `是` 才进入下一步。
5. **Agent 如何访问到这台电脑（提示词）**：仅上一步明确回答是时询问，必须填写非空单行文本，例如 `通过 Tailscale SSH 访问 actre@100.64.0.10`。该提示词会记录到本地配置，用于之后每次提问的 `source_fields`。

提交后会只读调用 `GET /api/conversation-sources` 验证连接：先检查响应为 JSON 且 `items` 是数组，再按 `id == "messaging.endpoint"` 查找会话端点。

| 验证结果 | 程序行为 |
| --- | --- |
| 200，找到端点，状态 `disconnected` | 验证成功，保存配置并进入持续对话 |
| 200，找到端点，状态 `connected` | 提示可能接管另一台设备；首次启动会询问是否仍要启动持续对话，也可以只用无头模式 |
| 200，列表中没有端点 | 提示前往「运行设置 → 唤醒与主对话 → 主对话 → 会话端点」开启，不保存配置 |
| 401 | 提示访问密钥无效，只重新询问令牌并重试验证 |
| 404、返回网页或结构不符 | 提示检查地址、端口、路径前缀和反向代理，不保存配置 |
| 超时、连接失败或证书错误 | 提示检查网络、地址和证书，不保存配置；不会绕过证书校验 |

初始化成功且端点空闲时，配置保存后会直接进入持续对话。

### 初始化检查与修改配置

```sh
camellya --init
```

- 配置分为两类：**连接配置**（SakuBot 实例地址、访问密钥）和**提示配置**（用户名、设备访问提示词）。日常直接运行 `camellya` 不会进入以下流程。
- 先只读验证当前是否已有**可连接的实例配置**（本地配置加该实例的访问密钥）。配置不存在、损坏、凭据缺失或验证失败时，直接进入上面的完整初始化流程。
- 当前配置可连接时会显示 `当前配置可连接：<地址>`，并询问 `是否修改连接配置？(y/N)：`：
  - `y`、`yes` 或 `是`：进入连接配置修改，随后继续询问提示配置。
  - 直接回车、`n`、其他非肯定内容或 EOF：**不修改连接配置**，完全跳过地址和访问密钥提示，沿用已验证的地址、密钥与连接状态；但仍会继续询问下面的提示配置，而不是直接退出。
- **连接配置**（仅在回答 `y` 时询问，置空不修改、不回显密钥）：
  - `SakuBot 实例地址（当前：…，置空则不修改）：` 留空保持原地址；输入新地址会规范化并校验格式。
  - `访问密钥（置空则不修改）：` 仅在地址未变时可用，留空沿用原密钥。**地址一旦变更，不能沿用旧地址的密钥**：必须输入新地址的密钥并重新验证，旧密钥绝不会发送到新地址；此时留空或 EOF 会中止修改，原配置和原凭据保持不变。
  - 只修改了密钥时仅更新凭据文件；新地址或新密钥必须验证通过才会保存。验证失败时原配置和原凭据保持不变；保存新地址成功后才会清理旧地址的令牌。
- **提示配置**（无论是否修改连接配置都会询问，置空则不修改）：
  - `用户名（当前：…，置空则不修改）：` 留空或 EOF 保持原用户名，输入新值则替换。
  - 设备访问提示词：原先已启用时询问 `该 SakuBot 实例能不能访问到此设备？(Y/n)：`，直接回车、EOF 或非明确否定都继续启用；继续启用时提示词 `Agent 如何访问到这台电脑（提示词，置空则不修改）：` 留空或 EOF 都保留原提示，输入新值则覆盖。只有明确输入 `n`、`no` 或 `否` 才关闭设备访问并清除提示。原先未启用时仍为 `(y/N)`，默认关闭；只有明确回答是才要求填写新的非空提示词。**更换实例地址时不继承旧实例的设备访问提示**，新地址默认关闭，需要重新明确启用。
  - 如果只修改了连接配置，提示配置保持原值；如果两者都保持原值（全部置空或保持旧值），不重写配置或凭据，并提示 `当前配置未修改。`。

### 配置与密钥存放在哪里

- **配置文件**：`<系统用户配置目录>/camellya/config.json`（Windows 通常为 `%APPDATA%\camellya\config.json`，macOS 为 `~/Library/Application Support/camellya/config.json`，Linux 通常为 `~/.config/camellya/config.json`），只包含 `base_url`、可选的 `username` 和可选的 `device_access_hint`（设备访问提示），**不包含令牌**。设置环境变量 `CAMELLYA_CONFIG_DIR` 可覆盖配置目录。
- **访问密钥**：保存在同一配置目录下的 `credentials.json`（macOS 为 `~/Library/Application Support/camellya/credentials.json`），按规范化后的实例地址分别保存，不同实例互不覆盖。文件采用原子写入；Unix 下权限为 `0600`，仅当前用户可读写。不依赖系统钥匙串或 Credential Manager；凭据文件不可用或损坏时会直接报错，不会退回到 `config.json`。
- 令牌以明文保存在仅当前用户可读写的凭据文件中，不会出现在 URL、命令行参数、标准输出、状态日志或 `config.json` 中。请妥善保护当前用户账户、备份和同步目录。

## 持续对话（默认，WebSocket）

```sh
camellya
camellya 今天有什么安排？
camellya 帮我分析 main.rs
```

直接运行 `camellya` 会等待输入。带上消息时，连接就绪后会自动发送一次，收到回复后可以继续追问。多个参数用一个空格拼成一条消息，例如第三条命令发送 `帮我分析 main.rs`。要保留连续空格，可用引号包住消息。正文以短横线开头时可用 `camellya -- -示例`。首条消息不能与 `--init` 或 `--headless` 混用。

启动后程序把基础地址的协议替换为 WebSocket 协议并追加 `/api/conversation/ws`，在握手请求头中携带 `Authorization: Bearer <令牌>`。

### 终端交互

当标准输入、输出和错误流都连接到支持光标定位的终端时，持续对话使用内联界面。输入框跟随输出向下移动，消息和操作结果留在同一个终端里。管道、重定向、`TERM=dumb` 或内联初始化失败时沿用普通行式输入输出。

- 按 ← / → 移动光标，Home / End 跳到行首或行尾，长输入水平滚动。按 ↑ / ↓ 浏览本次运行发送过的消息，回到最新位置时恢复草稿和光标。退出后清空输入历史。
- 连接正常时按 Enter 立即发送，思考和工具运行期间也可以继续追问。收到回复或主动推送时，输入内容和光标位置保持不变。
- 助手回复逐行解析 Markdown。**粗体**（`**文字**` 或 `__文字__`）用黄色，*斜体*（`*文字*` 或 `_文字_`）用品红色，反引号包裹的行内代码用青色，`~~删除线~~` 用红色，`<u>下划线</u>` 用浅蓝色。多行围栏代码保留原文。输入、无头模式和重定向输出不解析标记。
- 黄色动画显示思考或工具调用，完成后保留绿色 `✓` 或红色 `✗`，有耗时则显示毫秒数。并行操作较多时用 `+N` 提示未展开的数量，完成记录仍逐条保留。缺少结束事件的操作标记为结果未确认。
- “思考中”表示服务端已开始处理，首次调用工具、发来回复或结束运行时更新。协议没有逐段思考文本和独立思考耗时。

### 连接与消息

- 握手成功后要等到收到 `connected` 才可发送提问；配置了非空用户名时提示为 `{用户名}> `（例如 `小林> `），未配置时仍为 `你> `。连接成功不输出日志。
- 输入问题回车发送；回答输出到标准输出，前缀使用该条 `message` 顶层的 `persona_name`（例如 `默认人格> `）。`persona_name` 缺失、为空字符串或只有空白时回退为 `助手> `，兼容不返回人格字段的旧实例。每条回复按自身事件里的名称显示，无头模式仍只输出正文、不加前缀。
- 每次提问生成新的 `request_id`，并携带 `"source": "camellya-terminal-cli"`；配置了用户名时每条 `ask` 还携带 `username`；启用了设备访问时还携带 `source_fields`。
- 输入 `/quit` 或 `/exit` 退出；如果还有已提交但未结束的问题，会等它们收尾后再退出。也可以按 `Ctrl+C` 立即断开。
- 处于等待另一台设备（`waiting`）时暂停发送，`Ctrl+C` 会发送 `cancel_wait` 并退出。
- 进行中收到 `draining` 时继续展示已有结果，但暂停发送新问题；`resumed` 后恢复。
- 普通行式模式收到 `run.started` 时在标准错误显示 `[思考中]`。工具开始时显示 `[调用工具] 读取日程`，成功后不再提示。失败时显示 `[工具失败] 读取日程`，并在服务端提供 `duration_ms` 时附上耗时。名称优先取 `display.label`，缺失时使用 `name`。单个工具失败后继续接收回复。
- 收到 `error` 时按 `code` 提示 `busy`、`duplicate_request` 或 `invalid_request`，并恢复输入。
- 同一内容的重复 `(response_id, part_index)` 只展示一次；没有 `request_id` 的 Agent 主动推送也会显示；未知事件类型直接跳过。
- 管道输入结束时，会等待已提交的问题收到最终事件后退出，便于简单脚本测试。

## 无头模式（一次性问答）

先完成过一次初始化，然后：

```sh
camellya --headless "今天有什么安排？"
camellya --headless 字段1 字段2
```

第二条命令只发送一次，问题正文为 `字段1 字段2`。多个参数之间用一个空格连接，引号内的连续空格会保留。

- 使用 `POST /api/conversation/ask`，`Content-Type: application/json`、`Accept: text/event-stream`，保持响应流直到收到 `run.finished` 或 `disconnected`。
- **标准输出只包含回复正文**；标准错误连接到终端时会显示普通文本形式的思考和工具进度。重定向标准错误时省略进度，正常完成时标准错误为空。失败、中断或未知结束状态仍会向标准错误写一行简短提示，例如 `[失败] 已保留已收到的内容。` 或 `[已中断] 已保留已收到的内容。`；传输与协议错误仍输出 `错误：…`。
- 按到达顺序输出每条 `message`；支持 SSE 分块跨事件、跨行和跨 UTF-8 字符，忽略 `: keepalive` 注释。
- 请求体固定携带 `"source": "camellya-terminal-cli(headless)"`，用于让 Agent 区分无头模式；用户名留空时不带 `username`；每次请求生成新的 `request_id`；超长（超过 200000 字符）或空白问题在本地直接拒绝。
- `run.finished` 的 `status` 为 `done` 时退出码为 0；`failed`、`interrupted` 或其他状态退出码非 0，但已收到的内容仍会保留在标准输出。
- HTTP 401 提示更新令牌；HTTP 404 提示重新检查地址或验证连接。
- 响应流中断、服务端提前结束或返回 `disconnected` 而没有 `run.finished` 时，提示「结果未确认」并以非 0 退出。**不会自动重发问题**，请先查看网页历史。
- 未初始化时无头模式不会弹出向导，而是提示先运行 `camellya --init`。

## 设备访问扩展字段

初始化时明确回答实例可以访问此设备并填写提示词后，**持续对话和无头模式的每次提问**都会在请求体中额外携带：

```json
"source_fields": {
  "访问此设备的提示": "通过 Tailscale SSH 访问 actre@100.64.0.10",
  "目录": "D:\\Projects\\camellya-cli"
}
```

macOS / Linux 下该字段是类似 `/Users/you/projects/camellya-cli` 的实际工作目录。

- `访问此设备的提示`：初始化时记录的单行提示词。
- `目录`：发送该次提问时终端进程的实际工作目录（启动 `camellya` 或 `camellya --headless` 时所在的目录），在每次提问时读取；不是初始化时所在的目录，也不会预先写入配置文件。
- 未启用设备访问（回答否、默认回车或旧配置没有该字段）时，请求中完全省略 `source_fields`。

## 第一版的边界

- 持续对话不使用全屏界面，也不做逐 token 草稿流式显示；每条 `message` 本身就是完整内容块。
- 意外断线或业务关闭后不自动重连，也不会自动重发在途问题；需要重新运行 `camellya`。
- 文本消息直接显示；图片、音频、视频和文件消息目前只显示类型、名称、MIME 和链接占位，不下载附件。
- 终端中只展示人格显示名称 `persona_name`，不下载或渲染 `persona_avatar` 头像，也不读取人格提示词。
- `source_fields` 仅在启用设备访问时发送固定的「访问此设备的提示」和「目录」；不支持自定义其他来源字段或 `source`，两种运行模式分别使用固定的来源标识，用户名使用已配置的值。
- 无头模式的问题通过命令行参数传入，不读取标准输入里的交互输入。

## TLS 与连接排查

- HTTPS / WSS 使用 `rustls` + `aws-lc-rs` 与系统原生根证书，不绕过证书校验。`aws-lc-rs` 默认优先提供混合后量子密钥交换组 `X25519MLKEM768`；部分实例的 TLS 端点只接受带该组的握手，旧版仅使用 `ring`（只提供经典组）会在握手阶段被重置，表现为「暂时无法连接实例」。
- 设置环境变量 `CAMELLYA_DEBUG=1` 后，验证连接失败时会在标准错误额外输出底层请求错误（不包含访问密钥），便于区分 DNS、TCP、TLS 和代理问题。macOS / Linux 示例：`CAMELLYA_DEBUG=1 ./camellya --init`；PowerShell 示例：`$env:CAMELLYA_DEBUG = '1'; .\camellya.exe --init`。
- Windows 自带的 `curl.exe`（Schannel）可能尚未提供该混合后量子组，因此即使 `curl` 连接失败，也不代表实例不可达；可用 Git 自带的 OpenSSL `s_client -tls1_3` 对比验证。

## 开发与验证

```sh
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

源代码结构：

| 文件 | 职责 |
| --- | --- |
| [src/main.rs](src/main.rs) | 命令行入口、首次启动流程与退出码 |
| [src/config.rs](src/config.rs) | 地址/用户名/设备访问提示规范化、当前目录读取、ws(s) 地址推导、配置文件读写 |
| [src/credentials.rs](src/credentials.rs) | 本地凭据文件中的令牌存取 |
| [src/setup.rs](src/setup.rs) | 首次启动/`--init` 配置向导 |
| [src/api.rs](src/api.rs) | 只读验证、单次询问（POST + SSE） |
| [src/sse.rs](src/sse.rs) | 增量 SSE 解析器 |
| [src/protocol.rs](src/protocol.rs) | 共用 JSON 事件约定与内容格式化 |
| [src/chat.rs](src/chat.rs) | WebSocket 持续对话与事件循环 |
| [src/terminal/](src/terminal/) | 内联终端、编辑与历史、操作状态和渲染 |
