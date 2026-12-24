<p align="center">
  <img src="static/icons/tofu-welcome.svg" width="140" height="160" alt="Tofu logo" /><br/>
  <img src="static/icons/tofu-brand-title.svg" width="280" height="78" alt="Tofu" /><br/>
  <sub><strong>Tofu v0.20.0</strong> —「数据不出本地、多端无缝协同、能力显式授权、交付逐项可溯源」的 24/7 私有 AI 团队工作台。<br/>100% 纯 Rust 单二进制运行时（42 个 Workspace Crate · 零 Python 依赖）。</sub>
</p>

<p align="center">
  <a href="README.md">English</a> ·
  <a href="#多端客户端与资源织网">多端客户端</a> ·
  <a href="#统一能力与授权管理">能力授权管理</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="site/index.html">产品官网页</a> ·
  <a href="docs/README.md">文档导航</a> ·
  <a href="CHANGELOG.md">更新日志</a>
</p>

# Tofu（豆腐）

**在自己的设备上运行主权可控的 AI 工作台——在显式能力授权边界内协同电脑、服务器、浏览器与手机多端算力，把研究数据与代码直接做成可溯源的论文、报告与可编辑演示稿。**

> **隐私提示：** 使用云模型、外部检索或消息渠道时，相关内容会发送给所配置的服务方。处理敏感材料前请核对模型、网络与能力授权配置。

## v0.20.0 核心升级亮点

- **100% 纯 Rust 架构（42-Crate 统一工作空间）：** 彻底移除 Python 后端、反向代理与 FFI 桥接，统一收敛至根目录 `Cargo.toml` + 单一 `Cargo.lock`；提供 Ed25519 签名校验与原子版本槽升级（`tofu update` / 秒级回滚）及**免重启热数据目录同步**（模型、价格、模板、MCP、技能动态下发）。
- **全平台多端客户端闭环：** 在 **设置 → 连接 → 多端客户端** 统一汇聚 **Windows / macOS / Linux** 原生桌面端（`tofu://pair` 一键配对、托盘、共享目录）、**Web / PWA 与远程访问**（Cloudflare 隧道 / 用户态 Tailscale / FRP / 局域网二维码 + 一键无密码 Magic Link）、**Chrome / Edge 浏览器扩展**（Skydive v2 WebSocket + CDP + 按源隔离密钥）、**Android / iOS** 原生客户端、**Headless CLI**（`tofu run` / `tofu node`）与 **TypeScript SDK**（`@rangehow/tofu-sdk`）。
- **统一能力与授权管理中心：** 在 **设置 → 能力 → 能力与授权** 集中管控全量设备的两端能力矩阵（`Home 上限 ∩ 设备开关`）、自治 Worker 与资源宪章（`desktop_nodes` / `personal_browser_domains` 白名单）、浏览器站点读写边界、OS Landlock/Seatbelt 沙箱态势及 API/移动端令牌撤销。
- **2D 虚拟办公室、顶会论文工坊与自主配图工坊：** 全新公司总图与项目工坊房间（`#/world`）、Git Worktree 并行 Swarm、11 阶段 CCF-A 论文核验流水线（数值溯源 + OpenAlex/Crossref 真 DOI 引文校验 + ACL/EMNLP/ICLR/NeurIPS/ICML 年度模板）以及 4 阶段自主配图工坊（双通道视觉评审 + 可编辑矢量 PPTX 导出）。

---

## 多端客户端与资源织网

每个对话只有唯一一个 **家（Home 服务器）** 负责持久化对话、凭证、审批与 Agent 循环；其余电脑、实验室 GPU 服务器与浏览器均作为平等的**出站节点（Node）**主动连接，无需任何入站端口，天然穿透 NAT、企业代理与 SSO 登录墙。

| 客户端 | 支持平台与形态 | 核心能力与接入方式 |
|---|---|---|
| **桌面端**（`Tofu` / `Tofu.exe`） | Windows（`.exe` 安装包与便携 `.zip`）、macOS（`.dmg` Apple Silicon / Intel）、Linux（`.tar.gz` / `.deb`） | 内置本地 `tofu-server` + `tofu-db`，独立原生窗口、系统托盘、`tofu://pair` 一键加入算力织网、共享目录管理、Skydive v2 键鼠桌面控制 |
| **Web 与 PWA** | 任意桌面 / 手机现代浏览器 | 完整工作台 + **多端客户端中心**（`设置 → 连接 → 多端客户端`）：局域网/公网二维码、一键无密码 Magic Login 链接（Cloudflare / Tailscale / FRP）、添加到主屏幕 PWA |
| **浏览器扩展**（`Tofu Browser Bridge` v5.10） | Chrome / Edge（MV3，仅保留 12 项最小必要权限） | 复用日常已登录标签页穿透内网与付费墙、DevTools Bridge 控制台/抓包调试、带 Cookie 文件流式回传、多服务器快速切换与按源隔离密钥 |
| **Android 客户端**（`android/`，v0.20.0） | 原生 Kotlin + Jetpack Compose + WebView | 多 Home 服务器切换、`tofu://connect` 扫码接入、加密凭证库、远程 `tofu-manager` 启停、可选手机端**本地内核**（proot + TofuDB） |
| **iOS 客户端**（`ios/`，v0.20.0） | 原生 SwiftUI + WKWebView（`TofuClientCore`） | 多 Home 档案管理、Keychain 密钥存储、`tofu://connect` 引导、交互式 SSO 与重认证协调（通过 `ios/project.yml` 源码构建） |
| **Headless 节点与 CLI**（`tofu` / `tofu node`） | Linux（`musl` / `gnu`、`x86_64` / `aarch64`）、macOS、Windows | `tofu run` 终端自治执行（内置 OS Landlock/Seatbelt 沙箱）、`tofu node --join '<link>'` 一行接入 GPU/容器、`tofu conv` 五大对话监管原语 |
| **TypeScript SDK**（`@rangehow/tofu-sdk`） | Node.js 18+ / ESM | 强类型 v4 API 客户端：Agent 执行与断线续传游标、对话监管、知识库、研究流水线、2D 办公室、MCP、`/v1/responses` 与 Webhook |

详见 [桌面客户端指南](docs/DESKTOP_CLIENTS.md)、[多机网络拓扑设计](docs/MULTI_DEVICE_NETWORK_DESIGN.md)、[Resource Fabric 资源织网](docs/modules/resource_fabric.md)、[Android 文档](android/README.md) 与 [iOS 文档](ios/README.md)。

---

## 统一能力与授权管理

Tofu 坚持 **「发现不等于授权（Observation is never authorization）」** 原则——所有执行与网络边界默认拒绝、可审计，并可在 **设置 → 能力 → 能力与授权** 以及各设备本地统一管理：

| 授权维度 | 强制执行模型 | 管理入口 |
|---|---|---|
| **设备两端权限** | 两端交集生效：`实际生效 = Home 上限 ∩ 设备本地开关`，覆盖 `read`、`write`、`exec`、`gui`、`egress`、`codex_login` | 设置内全量节点权限矩阵、设备抽屉、桌面系统托盘、`tofu://pair` 授权弹窗、`tofu node config set-permissions` |
| **共享目录（`share_roots`）** | 设备本地逐级路径约束（拒绝 `~`、`..` 与符号链接越界），所有权限档位均生效 | 桌面托盘「共享目录」子菜单、`tofu://pair` 弹窗、`tofu node config {list-roots, add-root, remove-root}` |
| **自治 Worker 与资源宪章** | 显式供给策略（`free_first` / `balanced` / `quality_first` / `local_private`）、4 项资源开关（算力/存储/网络/隔离浏览器）及 `desktop_nodes`、`personal_browser_domains` 白名单 | 能力与授权 → 资源宪章、`#/resources` 供给图谱（CAS 版本校验防覆盖） |
| **跨节点网络与服务共享** | 四方双向授权（`P_home ∩ P_node ∩ P_resource ∩ P_task`），严格单跳（`max_hops = 1`），禁止传递转发 | Resource Fabric 审批流（`tofu://service/<id>`、`tofu node forward`）、能力与授权 → 网页与网络边界 |
| **浏览器与站点边界** | 按域名拒绝浏览器读取、按浏览器配置持久化写授权、全局 URL/通配符禁用表（`search.skip_domains`）、扩展最小 12 权限 | 能力与授权 → 浏览器边界、`设置 → 能力 → 搜索与网页访问` |
| **OS 沙箱与在场桌面控制** | Linux Landlock / macOS Seatbelt 工作区沙箱（默认屏蔽 `$HOME/.ssh`、`.aws`、`.gnupg` 等敏感路径）+ 单对话独立键鼠授权与硬件 `Esc-Esc` 人工接管急停 | 能力与授权 → OS 沙箱态势、单对话输入框授权开关、CLI `--sandbox auto\|workspace\|none` |
| **访问令牌与商业授权** | 显式作用域 PAT 与限期移动登录令牌（支持一键吊销）；纯 Rust 离线 Ed25519 授权（MIT 源码自建默认 `SelfHosted` 全功能无锁） | 能力与授权 → 访问令牌总览、`设置 → 系统 → 版本与授权`、私有模式 `/admin` 签发台 |

---

## 核心能力架构

| 层级 | 核心能力 | 不可替代的价值 |
|---|---|---|
| **私有执行底座** | **24/7 虚拟 AI 团队与多通道指挥（`#/world`）** | 总负责人 → 项目负责人 → Git Worktree 隔离工位，支持微信 / 企业微信 / 飞书 / QQ / GitHub 仓库监控随时派活，只汇报待拍板决策与交付成果 |
| **私有执行底座** | **CLI 级 Agent 闭环与多订阅智能溢流** | 编辑后 LSP 3.17 自动纠错、时光机检查点 Diff/回滚、OAuth（Codex/Claude/Gemini/Colab）+ 国内 Coding Plan + BYO 额度自动溢流与 429 断点续传、签名热数据目录同步 |
| **硬门禁成品工坊** | **科研论文与自主配图工坊**（[`docs/DOCUMENT_PIPELINE.md`](docs/DOCUMENT_PIPELINE.md)） | 11 阶段检查点核验实验数字来源、**OpenAlex/Crossref 真 DOI 引文校验**、ACL/EMNLP/ICLR/NeurIPS/ICML 官方模板校验，以及 4 阶段视觉评审自主配图工坊（输出 SVG 与可编辑矢量 PPTX） |
| **硬门禁成品工坊** | **多格式专业交付流水线** | 拖入一篇论文或资料，一站式产出双栏保版式精译 PDF、可编辑 Morph 动效 PPTX、论文双人播客与配音讲解视频 |
| **原生存储底座** | **纯 Rust 原生 TofuDB + 混合检索栈** | 默认 `storage.v2` 引擎（[`packages/tofu-db`](packages/tofu-db/AGENTS.md)）：校验和 `CONTROL` 槽位、WAL 屏障、COW B+Tree、原生 gram-posting 全文检索、`#![forbid(unsafe_code)]` BM25+HNSW（[`packages/tofu-harness-index`](packages/tofu-harness-index/README.md)），无缝切换 SQLite / PostgreSQL（[`packages/tofu-sql-authority`](packages/tofu-sql-authority/AGENTS.md)） |

---

## 快速开始

| 平台 | 安装与启动方式 |
|---|---|
| **Linux / macOS（一键安装）** | `curl -fsSL https://raw.githubusercontent.com/rangehow/ToFu/main/install.sh \| bash`（Ed25519 签名校验 + 原子版本槽，后续 `tofu update` 一键升级 / `tofu update rollback` 秒级回滚） |
| **Windows（PowerShell 一键安装）** | `irm https://raw.githubusercontent.com/rangehow/ToFu/main/install.ps1 \| iex`，或从 [GitHub Releases](https://github.com/rangehow/ToFu/releases/latest) 下载 `Tofu-<ver>-windows-x86_64.exe` 安装包 |
| **macOS 桌面端** | 从 [GitHub Releases](https://github.com/rangehow/ToFu/releases/latest) 下载 `Tofu-<ver>-macos-arm64.dmg`（Apple Silicon）或 `Tofu-<ver>-macos-x86_64.dmg`（Intel） |
| **Linux 桌面端** | 从 [GitHub Releases](https://github.com/rangehow/ToFu/releases/latest) 下载 `Tofu-<ver>-linux-x86_64.tar.gz` 或 `aarch64.tar.gz`，解压后运行 `./install.sh --autostart` |
| **Docker** | `git clone https://github.com/rangehow/ToFu.git && cd ToFu && docker compose up -d` |
| **源码本地构建** | `git clone https://github.com/rangehow/ToFu.git && cd ToFu && bash install.sh --no-update`（前置依赖见 [源码安装指南](docs/INSTALL.md)） |

启动后打开 <http://localhost:15000>，在 **设置 → 模型 → 服务商** 添加模型（或通过 `.env` 配置 `LLM_BASE_URL` / `LLM_API_KEYS` / `LLM_MODEL`）；随后在 **设置 → 连接 → 多端客户端** 接入桌面端、手机或浏览器扩展，在 **设置 → 能力 → 能力与授权** 按需管理各端权限。

### 配套浏览器插件

在欢迎页卡片或 **设置 → 连接 → 多端客户端** 安装 **Tofu Browser Bridge**（`browser_extension/`），即可让 Agent 复用日常已登录网页、读取 DevTools 控制台与网络证据并流式传输认证文件。本机手动加载时，在 Chrome（`chrome://extensions`）或 Edge（`edge://extensions`）开启「开发者模式」并加载仓库的 `browser_extension/` 目录；远程浏览器可直接点击 **下载扩展 ZIP**。

---

## 原生 API 与 TypeScript SDK

官方 [TypeScript SDK](clients/typescript/README.md)（`@rangehow/tofu-sdk` v0.20.0）直接对接 v4 API，与网页前端共用同一个 `tofu-server` 与存储权威：

```ts
import { Tofu } from '@rangehow/tofu-sdk';

const tofu = new Tofu({
  baseUrl: 'http://127.0.0.1:15000',
  apiKey: process.env.TOFU_API_KEY,
});

const result = await tofu.agents.run({
  messages: [{ role: 'user', content: '总结这个仓库的架构与核心模块' }],
  trajectory: 'summary',
});
console.log(result.content);
```

`agents.start` 返回任务 ID 与位置，`agents.stream` 支持绝对事件游标断线续传且不重复触发工具副作用。详见 [Headless API 契约](docs/contracts/HEADLESS_API.md)，可通过 `GET /api/v4/meta` 校验服务端 API 主版本。

---

## 开源承诺与商业版本（ToC / ToB）

> **开源承诺：** 从本 MIT 仓库源码构建与自建部署默认运行在 **`SelfHosted`（全功能无锁）** 模式，不限设备、无付费墙。商业发行包在构建时通过 `TOFU_DISTRIBUTION_PUBLIC_KEYS` 固定验签公钥。详见 [商业化与授权说明](docs/COMMERCIALIZATION.md)。

| 适用形态 | 目标人群 | 价格（国内 / 海外） | 核心价值 |
|---|---|---|---|
| **源码自建版（MIT）** | 开发者、研究者与贡献者 | **¥0 / $0 永久完整** | GitHub 源码自建默认全功能无锁、不限设备、纯 Rust 运行时与 TypeScript SDK |
| **个人 Pro** | 经常交付客户汇报、项目方案或研究简报的个人 | 早鸟 ¥199/年 · 标准 ¥299/年 · 学生认证 ¥99/年 · 30 天 ¥39（海外 $99 / $149 / $19） | 商业发行版离线 Ed25519 激活、最多 5 台设备、完整导出与首次配置协助（自备模型或订阅） |
| **Research Lab** | 课题组与院系 | 25 席 ¥19,800/年 · 100 席 ¥49,800/年（海外 $2,900 / $7,200） | 14 天 25 席试用，附 [可打印高校采购预算说明](site/lab-brief.html) |
| **团队私有部署** | 研发、咨询与企业团队 | ¥58,000/年起（海外 $8,900/年起） | 按实际环境评估模型网关、统一登录与消息集成方案 |

[爱发电主页](https://ifdian.net/a/rangehow_tofu) · [购买或申请试用](mailto:rangehow@foxmail.com) · [核款与交付手册](deploy/DEPLOY_GUIDE.md) · [双语产品官网页](site/index.html)。价格供预算参考，采购、开票和服务范围单独确认。

---

## 开发、验证与项目结构

开发环境需要 **Rust 1.85+**（根目录统一 **42-crate** Cargo 工作空间 [`Cargo.toml`](Cargo.toml) + 单一 [`Cargo.lock`](Cargo.lock)）与 **Node.js 22**（版本锁定于 [`.node-version`](.node-version)）。

```bash
# 构建全部生产 Rust 二进制到 target/release/
make build-native

# 核心 Rust 工作空间单测
make test

# 前端全套静态校验（i18n、样式 Token、导航目标、类型检查、Vite 构建）与单测
npm ci
npm run check:frontend
npm run test:unit

# 隔离端口实机拉起与 SIGTERM 重启烟雾验证
make verify-live

# 完整 CI 门禁：fmt、统一 lock 校验、package-map、docs-paths、contracts（173 文件）与全量测试
make ci
```

| 领域 | 核心源码位置 |
|---|---|
| 原生进程生命周期、CLI 与桌面启动器 | [`packages/tofu-manager`](packages/tofu-manager/) · [`packages/tofu-cli`](packages/tofu-cli/) |
| 服务端组合、HTTP/SSE/WS 路由与离线授权 | [`packages/tofu-server`](packages/tofu-server/) · [`packages/tofu-front-rs/host`](packages/tofu-front-rs/host/) |
| 常驻任务执行宿主与 Agent Turn 引擎 | [`packages/tofu-server/src/execution_host`](packages/tofu-server/src/execution_host/) · [`packages/tofu-core-rs`](packages/tofu-core-rs/) |
| 多端节点、浏览器桥接与资源织网 | [`packages/tofu-node`](packages/tofu-node/) · [`packages/tofu-browser`](packages/tofu-browser/) · [`packages/tofu-resource-fabric`](packages/tofu-resource-fabric/) |
| 原生持久化存储与混合检索 | [`packages/tofu-db`](packages/tofu-db/) · [`packages/tofu-sql-authority`](packages/tofu-sql-authority/) · [`packages/tofu-harness-index`](packages/tofu-harness-index/) |
| 论文、研究与多媒体交付工坊 | [`packages/tofu-paper`](packages/tofu-paper/) · [`packages/tofu-research`](packages/tofu-research/) · [`packages/tofu-media-studio`](packages/tofu-media-studio/) |
| Web 前端、浏览器扩展、移动端与 SDK | [`frontend/src`](frontend/src/) · [`browser_extension`](browser_extension/) · [`android`](android/) · [`ios`](ios/) · [`clients/typescript`](clients/typescript/) |
| 协议契约、自动化校验与文档地图 | [`contracts`](contracts/) · [`packages/tofu-xtask`](packages/tofu-xtask/) · [`docs/README.md`](docs/README.md) · [`docs/PACKAGE_MAP.md`](docs/PACKAGE_MAP.md) |

## 安全

- 应用在统一默认拒绝的中间件边界集中完成认证与授权，并向存储层传递显式 owner/tenant 身份。
- 所有 Provider 端点与出站请求均经统一出站策略校验（[`docs/NETWORK.md`](docs/NETWORK.md)）；Shell 沙箱默认隔离宿主敏感凭证目录。
- 请勿将 API Key 写入命令行参数或提交到仓库的 `.env` 文件；备份加密 Provider 配置时须将其与密钥一并妥善保管。

详见 [API 契约](docs/contracts/API_CONTRACT.md)、[身份契约](docs/IDENTITY.md) 与 [可靠性手册](docs/runbooks/RELIABILITY_RUNBOOK.md)。

## 许可证

MIT，见 [LICENSE](LICENSE)。
