<p align="center">
  <img src="static/icons/tofu-welcome.svg" width="140" height="160" alt="Tofu logo" /><br/>
  <img src="static/icons/tofu-brand-title.svg" width="280" height="78" alt="Tofu" /><br/>
  <sub>你的 24 小时本地 AI 办公室与零幻觉科研交付工坊 — 同时提供可嵌入任意产品的生产级 Agent 内核。</sub>
</p>

<p align="center">
  <a href="README.md">English</a> ·
  <a href="site/index.html">产品官网页</a> ·
  <a href="docs/COMMERCIALIZATION.md">版本与授权</a> ·
  <a href="docs/DEVELOPER_RUNTIME.md">开发者运行时</a> ·
  <a href="docs/README.md">文档导航</a> ·
  <a href="CONTRIBUTING.md">开发指南</a>
</p>

# Tofu Studio（豆腐工作室）

**把你的电脑和已经付过钱的所有 AI 订阅，合体成一家 24 小时替你打工的 2D 虚拟公司，以及一套硬门禁、零幻觉的科研与专业交付工坊——100% 本地优先。**

普通 AI 聊天框只会生成“看起来像真的”文字：动辄编造引用、算错实验数据、破坏双栏排版，也无法在你离开电脑时持续推进项目。**Tofu** 将 **2D 动画虚拟办公室 + 微信/飞书/QQ 远程指挥** 与 **代码级硬校验交付流水线** 合二为一，未通过核验绝不放行。

## 核心王牌能力

| 核心引擎 | 解决什么问题 | 为什么不可替代 |
|---|---|---|
| **2D 动画虚拟办公室（`#/world`）** | 总负责人（Global Router）→ 项目负责人 → Git Worktree 隔离工位员工 + 自动故障巡检 | 出门直接在微信 / 飞书 / QQ / GitHub 派活，一眼掌握进度、待拍板事项与已完成交付物 |
| **零幻觉顶会论文与科研工坊** | 面向 ACL / EMNLP / ICLR / NeurIPS / ICML 的 11 阶段断点续跑流水线（[DOCUMENT_PIPELINE.md](docs/DOCUMENT_PIPELINE.md)） | 代码级门禁强制要求 **0 编造数字**（逐项溯源至实验文件）、**OpenAlex/Crossref 真引文核查**、官方年度 LaTeX 模板强校验与 **双盲 A/B** 采纳 |
| **一站式专业交付工坊** | 双栏保版式 PDF 精译、可编辑 Morph 动效 PPTX、论文双人播客、配音字幕动画讲解视频 | 拖入一篇论文或资料，一站式产出可直接答辩、分享与发表的全套专业成品 |
| **多订阅聚合 +「API 增金」自动溢出** | 统一纳管 ChatGPT Codex、Claude、Gemini/Antigravity、Kimi 与 Coding Plan 额度 | 确定性分层路由（`主订阅 → 附赠 API 增金 → 自备 Key`），把你花钱买的会员额度榨干 |
| **真实登录态浏览器扩展 + 多机织网** | Chrome/Edge 扩展直连你已登录的真实标签页；Resource Fabric 将多台电脑与实验室 GPU 织成私有集群 | 畅通登录墙/付费墙/内网系统，零信任 `tofu://` 分布式工作空间跨机调度 |
| **TofuDB 与独立 `tofu-harness-db`（纯 Rust Agent Harness 数据库）** | 个人默认原生 Rust 存储引擎（`packages/tofu-db`，392/392 原生操作）+ 可独立嵌入的三层纯 Rust 栈（`tofu-engine` + `tofu-harness-index` + `tofu-harness-db` 及 Python/TS SDK） | O(1) 可写 COW 分支、BLAKE3 认证 O(delta) 上下文续读、零返工崩溃前沿恢复与分支隔离 BM25+HNSW 混合记忆，零 C-SQLite 依赖 |

## 版本矩阵（Open Core + 商业版）

| 版本 | 适用人群 | 核心权益 |
|---|---|---|
| **社区版（MIT Open Core）** | 个人体验与开发者 | 完整本地工作空间、`tofu-agent` 运行时与 SDK、`tofu-search`、标准 2D 办公室、全部交付工坊的完整体检摘要与预览导出 |
| **个人工作室 Pro** | 硕博科研人、独立开发者、一人公司 | 顶会论文 / 双栏 PDF / Morph PPT / 高清视频无水印导出、多订阅自动溢出、免公网配置微信/飞书/Telegram 云中继、最多 5 台设备织网（自带订阅/Key，无算力加价；离线 Ed25519 授权） |
| **高校课题组 / 团队私有版** | 实验室与研发团队（10–50 席位） | 内网/断网 GPU 服务器一键部署、多用户 PostgreSQL 权限隔离、不限计算节点、课题组共享模板与私有 Overlay 扩展 |

完整商业定位与授权协议见 [商业化与产品化架构](docs/COMMERCIALIZATION.md)，中英双语产品落地页见 [`site/index.html`](site/index.html)，离线 Ed25519 授权引擎与签发 CLI 位于 Rust crate [`packages/tofu-licensing/`](packages/tofu-licensing/)。

---

## 选择接入边界（完整工作室或开发者运行时）

Tofu 同时是一套完整的生产级 Agent 运行时，包含模型路由、流式输出、网页搜索与抓取、MCP、
代码/项目工具、文档与媒体工具、重试、上下文压缩、取消和结构化事件。其他项目
不需要 clone 整个仓库也能嵌入这些能力。

先选择适合你的接入边界：

| 把 Tofu 用作 | 安装方式 | 业务应用需要提供 | 状态 |
|---|---|---|---|
| Python 嵌入式运行时 | `pip install tofu-agent` | 一次配置 Provider，之后只传消息 | 进程内存 |
| 任意语言 Sidecar | `tofu-agent serve` 或 OCI 镜像 | Tofu URL / Token | 任务进程内存；Provider 加密文件 |
| 远程 Python/TypeScript 服务 | `tofu-sdk` / `@rangehow/tofu-sdk` | Tofu URL / Token | 由服务端决定 |
| 完整 AI 工作空间 | 安装器或源码部署 | 在设置或环境变量中配置 Provider | TofuDB（默认）/ SQLite / PostgreSQL + 前端 |

前三种方式都不启动完整 Tofu 应用前端、不要求数据库，但执行的仍是完整应用使用的
同一套 `lib.tasks_pkg` Agent 内核，并不是另写的精简 Agent。Sidecar 只额外携带一个
很小的 `/setup` 静态控制面板，用来无代码配置默认模型。

**连接其他电脑：** 在每台电脑上从 [Releases](https://github.com/rangehow/ToFu/releases/latest) 安装 Tofu 桌面应用，再用服务器给出的配对链接加入该服务器；下方的 `tofu-agent` 是 AI 运行时 SDK。手机、平板等设备也可以通过浏览器访问自己的 Tofu 服务。

## 用编程 Agent 一键安装

把下面这一行粘贴给 Codex、Claude Code、OpenCode 或任何能执行 shell 命令的编程 Agent：

```text
在本机安装 Tofu：用 curl 获取 https://raw.githubusercontent.com/rangehow/ToFu/main/docs/AGENT_INSTALL.md 并按其中的步骤执行。
```

Agent 会使用与[运行完整工作空间](#运行完整工作空间)相同的 `install.sh`，在 Linux 或
macOS 上安装并启动完整工作空间，等待安装器验证通过后告诉你访问地址。整个过程
不涉及 API Key：装好后在**设置 → 服务商**中添加模型即可。以后再粘贴一次同一行
即可更新。Agent 遵循的步骤见 [docs/AGENT_INSTALL.md](docs/AGENT_INSTALL.md)。

## 60 秒启动 Tofu Agent

安装发布包并启动即可；首次启动不要求先准备任何 Provider 环境变量：

```bash
pip install tofu-agent
tofu-agent serve
```

打开 <http://127.0.0.1:15001/setup>，然后按界面完成四步：选择 OpenAI、
OpenRouter、DeepSeek、本地模型或自定义模板；填写 endpoint 和 key；发现并选择模型；
发送一次最小真实请求，测试通过后保存。配置会立即用于新任务，并在重启后自动恢复。

保存后，业务调用只需要消息：

```bash
curl http://127.0.0.1:15001/api/v1/agent/run \
  -H 'Content-Type: application/json' \
  -d '{"messages":[{"role":"user","content":"你好"}]}'
```

全新安装时 `tofu-agent doctor` 返回 `ready: false` 是正常的可配置状态，不是安装
失败；保存 Provider 后 readiness 会变为 200。

## 进程内嵌入

嵌入调用使用完整的 `tofu.model-routing/v2` 配置，包括模型选择和独立提供的凭据。
结构见[模型路由契约](docs/DEVELOPER_RUNTIME.md#model-routing-ownership)。
把完整 JSON 配置放入 `TOFU_AGENT_MODEL_ROUTING`，然后运行：

```python
from tofu_agent import AgentRuntime, ModelRoutingConfig

access = ModelRoutingConfig.from_env(required=True)
with AgentRuntime.local(model_routing=access) as agent:
    result = agent.run(
        [{"role": "user", "content": "调研这个问题并给出修复方案"}],
        config={"tools": ["search", "fetch"], "thinking": "high"},
    )

print(result.content)
print(result.usage)
```

配置一次后，后续请求可以省略模型配置。运行时还提供 `run_async`、`stream`、
`stream_async`、`start`、任务事件回放、取消、自定义工具和单次请求的
`model_routing` 覆盖。本地兼容引擎也通过同一 v2 连接和模型契约配置。
由运维统一管理模型时，使用 sidecar 和远程 SDK。

## 生产部署 Sidecar

CLI 会读取 `.env`、输出脱敏诊断，并启动无数据库 HTTP/SSE 服务：

```bash
tofu-agent doctor
tofu-agent serve                         # 默认只监听本机
```

远程监听默认拒绝匿名启动，必须先设置 Bearer Token：

```bash
TOFU_AGENT_HOST=0.0.0.0 \
TOFU_AGENT_TOKEN='replace-with-a-secret' \
tofu-agent serve
```

新服务器也可以不 clone 仓库，直接运行发布镜像：

```bash
docker run --rm --name tofu-agent \
  -p 127.0.0.1:15001:15001 \
  -e TOFU_AGENT_TOKEN='replace-with-a-secret' \
  -v tofu-agent-config:/home/tofu/.config/tofu-agent \
  ghcr.io/rangehow/tofu-agent:0.17.0
```

打开 `/setup` 并输入 Sidecar Token 即可完成模型配置。命名卷保存加密配置和它的
密钥，因此容器替换后仍能恢复。Agent 镜像只含 wheel、Agent 依赖和小型设置页，
不含源码 checkout、完整 Tofu 应用前端、应用数据、SQLAlchemy 或数据库驱动。

## 让 Tofu 完全托管模型

这是推荐的产品接入方式。默认由运维方在 `/setup` 里配置一次 endpoint、API key
和 model；所有下游业务之后只需要：

```text
TOFU_BASE_URL=https://tofu-agent.internal
TOFU_API_KEY=<sidecar bearer token>
```

无人值守部署仍可使用环境变量：

```text
TOFU_AGENT_MODEL_ROUTING       # 完整 v2 配置的 JSON 值
TOFU_AGENT_MODEL_ROUTING_FILE  # CLI 读取的完整 v2 配置文件路径
```

命令行参数优先于环境变量，环境变量优先于 `/setup` 保存的配置。环境变量或命令行
接管 Provider 时，设置页会明确显示只读，避免界面看似保存成功却被启动配置覆盖。
业务代码不必传模型名；运维方可以升级或替换默认模型，无需重新部署所有调用方。

默认配置保存在 `~/.config/tofu-agent/provider.json`（可用
`TOFU_AGENT_CONFIG_PATH` 修改）。API key 与自定义 header 值通过 Fernet 加密，
页面和 API 永不回传明文；默认加密密钥是相邻的 `.provider.json.key`，也可通过
`TOFU_AGENT_CONFIG_KEY` 注入。迁移服务器时应同时迁移配置文件与密钥，或在新机器
重新保存一次。

如果某个调用方必须自带模型，也只需在单次请求中传三个字段；`endpoint` 是
`base_url` 的友好别名：

```json
{
  "messages": [{"role": "user", "content": "你好"}],
  "provider": {
    "endpoint": "https://models.example/v1",
    "api_key": "sk-...",
    "model": "model-name"
  }
}
```

Provider 密钥使用默认脱敏的数据类型，不会出现在结果或 capabilities 中；请求级
一次性 Provider 会在任务终态时释放。

## 使用远程 SDK

Python 同步/异步客户端：

```bash
pip install tofu-sdk
```

```python
from tofu_sdk import AsyncTofu

async with AsyncTofu(
    base_url="https://tofu-agent.internal",
    api_key="sidecar-token",
) as tofu:
    result = await tofu.agents.run(
        messages=[{"role": "user", "content": "总结这个仓库"}],
        config={"tools": ["search", "fetch"]},
    )
    print(result["content"])
```

TypeScript/JavaScript（Node 18+、浏览器、Worker、Deno、Bun）：

```bash
npm install @rangehow/tofu-sdk
```

```ts
import { Tofu } from '@rangehow/tofu-sdk';

const tofu = new Tofu({
  baseUrl: 'https://tofu-agent.internal',
  apiKey: 'sidecar-token',
});

const result = await tofu.agents.run({
  messages: [{ role: 'user', content: '总结这个仓库' }],
  config: { tools: ['search', 'fetch'] },
});
console.log(result.content);
```

两套 SDK 都会为自动重试生成稳定的幂等键。`agents.start` 立即返回 HTTP 202 task
handle；`agents.stream` 只提交一次，网络断开后从最后一个绝对事件序号继续，不会
重复执行工具副作用。

## Headless 状态保证

轻量运行时的状态契约刻意保持清楚：

- Run、幂等记录和回放事件保存在有界进程内存中。
- 进程存活期间，网络断线后可以继续回放。
- 进程重启后不保留，而且绝不会暗中创建数据库。
- `/setup` 保存的默认 Provider 是唯一刻意持久化的 Sidecar 配置；它使用独立的加密
  文件，不会把任务、消息或对话带入数据库。
- 因此持久记忆、知识库、跨会话状态和长期调度归完整应用所有；联网、项目文件、
  MCP、自定义工具、媒体工具和进程内编排仍可直接使用。
- 需要持久对话、跨进程 worker、计费、账号或长期调度时，使用完整应用。

`GET /api/v1/capabilities` 会返回当前安装的精确能力与状态语义。请求、事件和迁移
说明见[开发者运行时](docs/DEVELOPER_RUNTIME.md)及
[Headless API](docs/contracts/HEADLESS_API.md)。

## 独立 Agent Harness 数据库（`tofu-harness-db`）

如果你想在完整 Tofu 工作空间之外为 LangGraph、Claude Agent SDK、Vercel AI SDK 或自研 Agent 框架提供持久化、可分叉、崩溃安全的执行状态库，Tofu 提供一套双许可（`MIT OR Apache-2.0`）、**100% 纯 Rust**、零 C-SQLite 且无需外挂向量库的三层独立栈：

| 层级 / SDK | 目录 | 核心职责 |
|---|---|---|
| 存储内核 | [`packages/tofu-engine`](packages/tofu-engine/README.md) | `#![forbid(unsafe_code)]` COW B+Tree、`TWB1` 单次 `fdatasync` WAL、Leader-Follower Group Commit、每块/每帧随机 Nonce AES-256-GCM、`ReadOnlyShadowVfs` 离线校验与 12 种子 72 次断电崩溃 DST |
| 混合记忆索引 | [`packages/tofu-harness-index`](packages/tofu-harness-index/README.md) | 构建在 COW-KV 之上的 Unicode/CJK Okapi BM25 + 纯 Rust HNSW 稠密向量 ANN + RRF，随分支 O(1) 隔离与事务合并 |
| Agent Harness DB | [`packages/tofu-harness-db`](packages/tofu-harness-db/README.md) | BLAKE3 执行 DAG、O(1) 可写分支、结构 Diff 与三路语义 Merge、认证 O(delta) 上下文续读、幂等工具副作用账本、`recover_frontier()`、Checkpoint 时间旅行分叉、HTTP/JSON/SSE 服务、CLI 与 C-ABI |
| Python SDK | [`packages/tofu-harness-py`](packages/tofu-harness-py/README.md) | 释放 GIL 的 PyO3（`abi3-py310`）原生扩展、`AsyncHarnessDB`、LangGraph `TofuHarnessSaver` 与 Agent SDK `TofuAgentSession` |
| TypeScript / Node SDK | [`packages/tofu-harness-ts`](packages/tofu-harness-ts/README.md) | 零运行时依赖 `@tofu/harness-db`（Node 20+/22+），含托管 Rust 服务拉起与作用域隔离 SSE 订阅 |

同耐久档位（`Durability::Strict`）`--release` 实测结果与全部诚实负例（含单写线程 HDD `0.81×`、冷开 P99、2k 小库混合查询 P50、50k 无哈希初始批量写入）均公开于 [`benchmarks/harness_db_bench/RESULTS.md`](benchmarks/harness_db_bench/RESULTS.md)（50k 步认证续读 `0.020 ms` / 相对 SQLite **3,559×**、JSONL **7,440×**；256 分支 `1.17 MB` / 节省 **470×–617×** 空间与 `0.121 ms` 结构 Diff；8 线程并发写入吞吐 **5.02×** / P99 低 **56.3×**；真实 `SIGKILL` 零丢帧 `2.92 ms` 前沿恢复与 100% 工具收据复用）。完整架构演进与对照边界见 [`docs/TOFUDB_HARNESS_DATABASE.md`](docs/TOFUDB_HARNESS_DATABASE.md)。

## 运行完整工作空间

完整产品在 Agent 内核之上增加对话、浏览器 UI、持久存储、账号、论文/媒体库、
定时任务与运维控制。

| 平台 | 启动方式 |
|---|---|
| Windows | 从[最新 Release](https://github.com/rangehow/ToFu/releases/latest)下载 `Tofu-Setup-*-win64.exe`。 |
| macOS | 从[最新 Release](https://github.com/rangehow/ToFu/releases/latest)下载 `Tofu-<ver>-macos-arm64.dmg` 或 `Tofu-<ver>-macos-x86_64.dmg`，或使用 `install.sh`。 |
| Linux | `curl -fsSL https://raw.githubusercontent.com/rangehow/ToFu/main/install.sh \| bash` |
| 编程 Agent | 把[一行安装提示](#用编程-agent-一键安装)粘贴给 Codex、Claude Code、OpenCode 等编程 Agent（Linux/macOS）。 |
| Android | 从 [Android Releases](https://github.com/rangehow/tofu-android/releases/latest/download/tofu-android.apk) 安装 `tofu-android.apk`。 |
| 源码 / 完整 Docker | `git clone https://github.com/rangehow/ToFu.git && cd ToFu && docker compose up -d` |

**历史重置（v0.19.2）。** `main` 以全新的根提交重新发布，旧的 `master` 分支和旧版本标签
已删除。v0.19.2 之前的 checkout 无法快进（`git pull --ff-only` 和应用内更新会报告历史分叉）。
请重新 clone 一次，并保留 `data/` 目录（以及使用中的 `.env`）：

```bash
mv ToFu ToFu.old && git clone https://github.com/rangehow/ToFu.git && cd ToFu
mv ../ToFu.old/data ./data   # 保留对话和设置
```

此后照常用 `git pull --ff-only`（或应用内更新）即可；用 `git fetch --tags` 获取发布标签。

打开 <http://localhost:15000>，在**设置 → 服务商**中添加模型；无人值守部署也可用
原有的 `LLM_BASE_URL`、`LLM_API_KEYS` 和 `LLM_MODEL`。TofuDB 是全新与存量个人部署的
默认存储引擎（既有 SQLite authority 在通过认证迁移前继续提供服务，并保留
`TOFU_PERSONAL_STORAGE_BACKEND=sqlite` 显式覆盖开关），PostgreSQL 是同一存储契约后的
显式分布式选项。首次登录后请安装下方的
浏览器插件——所有依赖浏览器的能力都由它提供。

## 浏览器插件

首次登录后安装一次配套浏览器插件。它是让 Agent 进入你真实浏览器的桥梁，
而不是一个空白、未登录的抓取器；以下能力只有装了插件才能用：

- **浏览器控制**：Agent 租用你浏览器里的真实标签页，完成导航、阅读、滚动、
  点击和填表。
- **需要登录和验证的页面**：任务在你已登录的会话里执行，拦截服务端抓取的
  页面——登录墙、验证码或反爬检查、付费墙、仅内网可达的页面——仍然可用。
- **Web 调试证据**：DevTools Bridge、console 读取、网络抓包和截图，让 Agent
  直接拿到被测页面的证据，提高调试能力的边界。
- **依赖 Cookie 的文件传输**：需要浏览器 Cookie 才能访问的 URL，由插件流式
  写入服务器的有界暂存区。

同一份未打包插件同时支持 Chrome 和 Edge。首次登录后欢迎页会显示
**安装浏览器扩展**卡片，点击直达统一的安装或升级流程；当浏览器扩展
连接后卡片自动消失。也可以从**设置 → 搜索 → 安装或升级扩展**进入。
当 Tofu 与浏览器在同一台机器上时，界面会识别可用浏览器并打开它自己的
扩展管理页。

本机手动安装时，在 Chrome 中打开 `chrome://extensions`，或在 Edge 中打开
`edge://extensions`，开启「开发者模式」，再把仓库的 `browser_extension/`
目录作为已解压扩展加载。如果浏览器与 Tofu 不在同一台机器上，请改用安装
对话框里的**下载扩展 ZIP**；远程浏览器无法读取服务器文件系统。

## 开发与发布

开发环境需要 Python 3.12；仓库构建使用 [`.node-version`](.node-version)
指定的 Node.js 版本系列，可用范围见 [`package.json`](package.json)。
`npm ci` 会拒绝不符合项目或依赖运行时要求的环境。

```bash
uv sync --frozen --extra dev
npm ci
npm run check:frontend
uv run make test-unit
```

`vX.Y.Z` tag 会统一构建并校验 `tofu-agent`、`tofu-sdk`、
`@rangehow/tofu-sdk` 和多架构 `tofu-agent` OCI 镜像，然后再发布。四者版本与
[`VERSION`](VERSION) 保持一致。

[文档导航](docs/README.md)给出了每个子系统的当前契约和 owner；仓库开发规则见
[AGENTS.md](AGENTS.md)。

## 项目结构

以下是可分发 Agent 运行时及其接入边界的首跳导航；完整子系统目录见
`docs/README.md`。

```text
├── tofu_agent/
│   ├── __init__.py
│   ├── cli.py
│   ├── models.py
│   ├── runtime.py
│   ├── server.py
│   ├── provider_setup.py
│   ├── provider_store.py
│   └── setup_ui/
│       ├── index.html
│       ├── setup.css
│       └── setup.js
├── clients/
│   ├── python/
│   │   └── tofu_sdk/
│   └── typescript/
│       └── src/
├── lib/
│   ├── llm/
│   ├── llm_dispatch/
│   ├── tasks_pkg/
│   │   ├── compaction/
│   │   ├── handlers/
│   │   └── orchestrator/
│   ├── byo/
│   └── provider/
├── packages/
│   └── tofu-search/       # 独立的搜索/抓取发行包
├── plugins/
│   └── tofu-trading/      # 可选的 entry-point 应用插件
├── docs/
│   ├── README.md            # 文档首跳地图
│   ├── contracts/           # 机器可读的行为契约（API、事件、工具）
│   ├── proposals/           # 设计记录（问题/决策/备选）
│   ├── runbooks/            # 运维手册
│   └── DEVELOPER_RUNTIME.md
├── tests/             # 按域分组的套件，与 lib/ 结构对齐（tests/<域>/test_*.py）
│   ├── agent_core/
│   ├── server/
│   ├── tasks_pkg/
│   └── ...            # 完整域图见 tests/README.md
├── scripts/
│   └── check_developer_runtime_artifacts.py
├── frontend/
├── routes/
├── server.py
├── serverctl.py    # exec shim -> tofu ctl
├── Dockerfile
├── pyproject.toml
└── MANIFEST.in
```

## 安全

- 无 Token 的 headless 模式只接受 loopback；CLI 会拒绝匿名的非本机监听。
- `/setup` 页面资源可以公开加载，但它读取、测试或修改 Provider 的 API 与 Agent
  API 使用同一 Bearer Token；跨站设置请求会被拒绝。
- 完整应用在统一中间件边界处理认证授权，并向 repository 传递显式 owner 身份。
- Provider endpoint 受统一出站访问策略校验。
- 不要把 API key 写进命令行参数或提交到仓库的环境文件；备份加密 Provider 时要把
  配置文件和密钥作为同一份机密处理。

详见 [API 契约](docs/contracts/API_CONTRACT.md)、[身份契约](docs/IDENTITY.md)和
[可靠性手册](docs/runbooks/RELIABILITY_RUNBOOK.md)。

## 许可证

MIT，见 [LICENSE](LICENSE)。
