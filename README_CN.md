> **纯 Rust 运行时（2026-12-04）。** 原 Python 应用、Python 测试与 Python 构建工具链已全部移除。统一 Cargo 工作空间包含 **39 个 Rust crate**（`Cargo.toml`），无 Python 反向代理、无 `libtofu_db.so` 动态库桥接、客户端 crate 无 `tofu-db` 传递依赖。服务入口为 `tofu-server`，运维 CLI 为 `tofu`，生命周期管理器为 `tofu-manager`。架构总览见 `docs/ARCHITECTURE.md`。

<p align="center">
  <img src="static/icons/tofu-welcome.svg" width="140" height="160" alt="Tofu logo" /><br/>
  <img src="static/icons/tofu-brand-title.svg" width="280" height="78" alt="Tofu" /><br/>
  <sub>你的 24 小时本地 AI 办公室与零幻觉科研交付工坊 — 基于统一纯 Rust 工作空间打造的生产级 Agent 内核。</sub>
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
| **零幻觉顶会论文与科研工坊** | 面向 ACL / EMNLP / ICLR / NeurIPS / ICML 的 11 阶段断点续跑流水线（[`docs/DOCUMENT_PIPELINE.md`](docs/DOCUMENT_PIPELINE.md)） | 代码级门禁强制要求 **0 编造数字**（逐项溯源至实验文件）、**OpenAlex/Crossref 真引文核查**、官方年度 LaTeX 模板强校验与 **双盲 A/B** 采纳 |
| **一站式专业交付工坊** | 双栏保版式 PDF 精译、可编辑 Morph 动效 PPTX、论文双人播客、配音字幕动画讲解视频 | 拖入一篇论文或资料，一站式产出可直接答辩、分享与发表的全套专业成品 |
| **多订阅聚合 +「API 增金」自动溢出** | 统一纳管 ChatGPT Codex、Claude、Gemini/Antigravity、Kimi 与 Coding Plan 额度 | 确定性分层路由（`主订阅 → 附赠 API 增金 → 自备 Key`），把你花钱买的会员额度榨干 |
| **真实登录态浏览器扩展 + 多机织网** | Chrome/Edge 扩展直连你已登录的真实标签页；Resource Fabric 将多台电脑与实验室 GPU 织成私有集群 | 畅通登录墙/付费墙/内网系统，零信任 `tofu://` 分布式工作空间跨机调度 |
| **TofuDB 与纯 Rust 混合索引库** | 个人默认原生 Rust 存储引擎（`packages/tofu-db`，内置原生 gram-posting 全文检索引擎）+ 独立零 unsafe BM25+HNSW 检索库 crate（`packages/tofu-harness-index`） | 崩溃安全 WAL、COW B+Tree、认证 O(delta) 上下文续读、原生 gram-posting 检索与独立 Unicode/CJK BM25 + 纯 Rust HNSW 向量库，默认路径零 C-SQLite 依赖 |

## 版本矩阵（Open Core + 商业版）

| 版本 | 适用人群 | 核心权益 |
|---|---|---|
| **社区版（MIT Open Core）** | 个人体验与开发者 | 完整本地工作空间、原生 Rust 运行时与 TypeScript SDK、`tofu-search`、标准 2D 办公室、全部交付工坊的完整体检摘要与预览导出 |
| **个人工作室 Pro** | 硕博科研人、独立开发者、一人公司 | 顶会论文 / 双栏 PDF / Morph PPT / 高清视频无水印导出、多订阅自动溢出、免公网配置微信/飞书/Telegram 云中继、最多 5 台设备织网（自带订阅/Key，无算力加价；离线 Ed25519 授权） |
| **高校课题组 / 团队私有版** | 实验室与研发团队（10–50 席位） | 内网/断网 GPU 服务器一键部署、多用户 PostgreSQL 权限隔离、不限计算节点、课题组共享模板与私有 Overlay 扩展 |

完整商业定位与授权协议见 [商业化与产品化架构](docs/COMMERCIALIZATION.md)，中英双语产品落地页见 [`site/index.html`](site/index.html)，离线 Ed25519 授权校验与签发模块位于 [`packages/tofu-front-rs/host/src/licensing/`](packages/tofu-front-rs/host/src/licensing/)。

---

## 使用原生 API 与 TypeScript SDK

按照 [原生源码安装指南](docs/INSTALL.md) 安装工作空间，并在 **设置 → 服务商** 中配置模型。浏览器前端与外部 API 客户端共用同一个原生 `tofu-server` 服务及已选存储引擎。

官方 [TypeScript SDK](clients/typescript/README.md)（`@rangehow/tofu-sdk`）直接对接 v4 API：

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

`agents.start` 返回任务 ID 与位置，`agents.stream` 基于绝对事件游标断线续传且不重复触发工具副作用。凭据、模型选择与流式语义见 [Headless API 契约](docs/contracts/HEADLESS_API.md)；可通过 `GET /api/v4/meta` 校验服务端 API 主版本。

## 原生存储与混合检索栈

Tofu 在统一的 **39-crate** 纯 Rust 工作空间内交付完整的存储与检索组件（无 Python 反向代理、无 `libtofu_db.so`、客户端 crate 无 `tofu-db` 传递依赖）：

| 组件 | 目录 | 核心职责 |
|---|---|---|
| 原生存储权威 | [`packages/tofu-db`](packages/tofu-db/AGENTS.md) | 个人默认 storage.v2 引擎：带校验和的 `CONTROL` 槽位、缓冲 WAL 屏障、COW B+Tree 实体存储、9 域事务 IR、原生 gram-posting 全文检索投影、认证上下文续读、在线 GC/备份与崩溃恢复 |
| SQL 存储权威 | [`packages/tofu-sql-authority`](packages/tofu-sql-authority/AGENTS.md) | 同一语义契约下的 storage.v1 SQL Sidecar，用于显式 SQLite 覆盖与多用户 PostgreSQL 部署 |
| 混合记忆索引库 | [`packages/tofu-harness-index`](packages/tofu-harness-index/README.md) | 独立零 unsafe（`#![forbid(unsafe_code)]`）工作空间库 crate，提供基于 COW-KV 的 Unicode/CJK Okapi BM25 + 纯 Rust HNSW 向量 ANN + RRF 融合检索 |

架构细节与设计不变量见 [`docs/STORAGE_TOFUDB.md`](docs/STORAGE_TOFUDB.md) 与 [`docs/TOFUDB_HARNESS_DATABASE.md`](docs/TOFUDB_HARNESS_DATABASE.md)。

## 运行完整工作空间

完整产品在原生 Rust 运行时之上提供对话工作台、浏览器 UI、持久化存储、账号权限、论文与媒体库、定时调度及运维控制。

| 平台 | 启动方式 |
|---|---|
| Linux / macOS（一键远程安装） | `curl -fsSL https://raw.githubusercontent.com/rangehow/ToFu/main/install.sh \| bash`（Ed25519 签名校验 + 原子版本槽，后续 `tofu update` 一键升级 / `tofu update rollback` 秒级回滚）。 |
| Windows（PowerShell 一键安装） | `irm https://raw.githubusercontent.com/rangehow/ToFu/main/install.ps1 \| iex`，或从[最新 Release](https://github.com/rangehow/ToFu/releases/latest)下载安装包。 |
| macOS 桌面端 | 从[最新 Release](https://github.com/rangehow/ToFu/releases/latest)下载 `Tofu-<ver>-macos-arm64.dmg` 或 `Tofu-<ver>-macos-x86_64.dmg`。 |
| Android | 从 [Android Releases](https://github.com/rangehow/tofu-android/releases/latest/download/tofu-android.apk) 安装 `tofu-android.apk`。 |
| 源码 / Docker | `git clone https://github.com/rangehow/ToFu.git && cd ToFu && docker compose up -d` |

**历史重置（v0.19.2）。** `main` 以全新的根提交重新发布，旧的 `master` 分支和旧版本标签已删除。v0.19.2 之前的 checkout 无法快进（`git pull --ff-only` 和应用内更新会报告历史分叉）。请重新 clone 一次，并保留 `data/` 目录（以及使用中的 `.env`）：

```bash
mv ToFu ToFu.old && git clone https://github.com/rangehow/ToFu.git && cd ToFu
mv ../ToFu.old/data ./data   # 保留对话和设置
```

此后照常用 `git pull --ff-only`（或应用内更新）即可；用 `git fetch --tags` 获取发布标签。

在 Linux 或 macOS 的现有源码目录运行 `bash install.sh --no-update`，即可本地构建并启动原生 Rust 应用。构建前置依赖见 [源码安装指南](docs/INSTALL.md)。无需先配置模型 Key 即可启动。

打开 <http://localhost:15000>，在 **设置 → 服务商** 中添加模型；无人值守部署也可用 `LLM_BASE_URL`、`LLM_API_KEYS` 和 `LLM_MODEL`。TofuDB 是全新与存量个人部署的默认存储引擎（既有 SQLite authority 在通过认证导入前继续提供服务，并保留 `TOFU_PERSONAL_STORAGE_BACKEND=sqlite` 显式覆盖开关），PostgreSQL 是同一存储契约后的显式分布式选项。首次登录后请安装下方的浏览器插件——所有依赖真实浏览器的能力都由它提供。Kubernetes 部署目前仍为单副本预览模式，其安全边界见 [分布式上线手册](docs/runbooks/EPIC_D_SCALE_ROLLOUT_RUNBOOK.md#preview-safety-boundary)。

## 浏览器插件

首次登录后安装一次配套浏览器插件。它是让 Agent 进入你真实浏览器的桥梁，而不是空白、未登录的抓取器；以下能力只有装了插件才能用：

- **浏览器控制**：Agent 租用你浏览器里的真实标签页，完成导航、阅读、滚动、点击和填表。
- **需要登录和验证的页面**：任务在你已登录的会话里执行，登录墙、验证码或反爬检查、付费墙、仅内网可达的页面仍然可用。
- **Web 调试证据**：DevTools Bridge、console 读取、网络抓包和截图，让 Agent 直接获取被测页面的实时证据。
- **依赖 Cookie 的文件传输**：需要浏览器 Cookie 才能访问的 URL，由插件流式写入服务器的有界暂存区。

同一份未打包插件同时支持 Chrome 和 Edge。首次登录后欢迎页会显示 **安装浏览器扩展** 卡片，点击直达统一的安装或升级流程；浏览器扩展连接后卡片自动消失。也可以从 **设置 → 搜索与网页访问 → 安装或升级扩展** 进入。当 Tofu 与浏览器在同一台机器上时，界面会自动识别浏览器并打开对应的扩展管理页。

本机手动安装时，在 Chrome 中打开 `chrome://extensions` 或在 Edge 中打开 `edge://extensions`，开启「开发者模式」，再加载仓库的 `browser_extension/` 目录作为已解压扩展。如果浏览器与 Tofu 不在同一台机器上，请改用安装对话框中的 **下载扩展 ZIP**。

## 开发与发布

开发环境需要 **Rust 1.85+**（根目录统一 39-crate 工作空间 [`Cargo.toml`](Cargo.toml) + 单一 [`Cargo.lock`](Cargo.lock)）和 **Node.js 22**（版本锁定于 [`.node-version`](.node-version) 和 [`package.json`](package.json)）。

```bash
# 构建全部生产 Rust 二进制到 target/release/
make build-native

# 运行核心 Rust 工作空间测试
make test

# 安装前端依赖、校验生成产物并运行前端单测
npm ci
npm run check:frontend
npm run test:unit

# 完整 CI 门禁：fmt、统一 lock 检查、package-map、docs-paths、contracts 与完整工作空间测试
make ci
```

`vX.Y.Z` tag 会统一构建并校验原生 Rust 二进制、桌面安装包与 `@rangehow/tofu-sdk`（[`clients/typescript/`](clients/typescript/)）后再发布，包版本与 [`VERSION`](VERSION) 保持一致。

[文档导航](docs/README.md) 列出了每个子系统的当前契约与 owner；仓库开发规范见 [AGENTS.md](AGENTS.md)。

## 项目结构

| 领域 | 源码位置 |
|---|---|
| 原生进程生命周期与安装 | [tofu-manager](packages/tofu-manager/) 与 [tofu-cli](packages/tofu-cli/) |
| 服务端组合与 HTTP/SSE/WebSocket 路由 | [tofu-server](packages/tofu-server/) 与 [tofu-front-rs/host](packages/tofu-front-rs/host/) |
| 常驻任务执行宿主与 Turn 引擎 | [tofu-server execution host](packages/tofu-server/src/execution_host/) 与 [tofu-core-rs](packages/tofu-core-rs/) |
| 持久化存储与混合检索 | [TofuDB](packages/tofu-db/)、[SQL authority](packages/tofu-sql-authority/) 与 [tofu-harness-index](packages/tofu-harness-index/) |
| 浏览器前端与 API 客户端 | [frontend](frontend/src/) 与 [TypeScript SDK](clients/typescript/) |
| 协议契约与校验工具 | [contracts](contracts/)、[tofu-xtask](packages/tofu-xtask/) 与 [Rust 构建指南](docs/RUST_BUILDS.md) |

全部 39 个工作空间 crate 与子系统归属见 [文档导航](docs/README.md) 与 [包地图](docs/PACKAGE_MAP.md)。

## 安全

- 应用在统一中间件边界集中完成认证与授权，并向存储层传递显式 owner 身份。
- Provider endpoint 受统一出站访问策略校验。
- 不要把 API key 写进命令行参数或提交到仓库的环境文件；备份加密 Provider 文件时须将配置文件与密钥作为同一份机密保管。

详见 [API 契约](docs/contracts/API_CONTRACT.md)、[身份契约](docs/IDENTITY.md) 和 [可靠性手册](docs/runbooks/RELIABILITY_RUNBOOK.md)。

## 许可证

MIT，见 [LICENSE](LICENSE)。
