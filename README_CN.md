> **纯 Rust 运行时（2026-12-04）。** 原 Python 应用、Python 测试与 Python 构建工具链已全部移除。统一 Cargo 工作空间包含 **39 个 Rust crate**（`Cargo.toml`），无 Python 反向代理、无 `libtofu_db.so` 动态库桥接、客户端 crate 无 `tofu-db` 传递依赖。服务入口为 `tofu-server`，运维 CLI 为 `tofu`，生命周期管理器为 `tofu-manager`。架构总览见 `docs/ARCHITECTURE.md`。

<p align="center">
  <img src="static/icons/tofu-welcome.svg" width="140" height="160" alt="Tofu logo" /><br/>
  <img src="static/icons/tofu-brand-title.svg" width="280" height="78" alt="Tofu" /><br/>
  <sub>「数据不出本地、交付逐项可溯源」的 24/7 私有 AI 团队工作台 — 纯 Rust 单二进制本地运行。</sub>
</p>

<p align="center">
  <a href="README.md">English</a> ·
  <a href="site/index.html">产品官网页</a> ·
  <a href="docs/COMMERCIALIZATION.md">产品定位与商业化（ToC / ToB）</a> ·
  <a href="docs/DEVELOPER_RUNTIME.md">开发者运行时</a> ·
  <a href="docs/README.md">文档导航</a> ·
  <a href="CONTRIBUTING.md">开发指南</a>
</p>

# Tofu（豆腐）

**不把数据交出去，不让 AI 瞎编——把你的电脑与现有算力，变成一支在微信 / 企微 / 飞书里随时派活、交付物逐项可溯源的 24/7 私有 AI 团队。**

云端 AI 聊天框有两个致命硬伤：私有代码/未发表论文/内网登录态不敢交出去，生成内容又动辄编造引文与数据。**Tofu** 用一套统一架构同时解决这两个问题：
- **底层是「私有可控的执行力」**：总负责人（Global Router）→ 项目负责人 → Git Worktree 隔离工位（`#/world` 2D 虚拟办公室可视监控），支持微信 / 企业微信 / 飞书 / QQ / GitHub 随时远程派活、真实登录态浏览器控制、多订阅聚合与多机算力织网；
- **上层是「硬门禁可溯源的成品工坊」**：覆盖 **科研与顶会论文**（11 阶段 0 幻觉门禁、OpenAlex/Crossref 实名引文核查、数值溯源、官方年度 LaTeX 校验）与 **专业交付成品**（双栏保版式 PDF 精译、可编辑 Morph PPTX、深度研报、配音动画讲解视频与双人播客）。

## 核心能力架构

| 层级 | 核心能力 | 不可替代的价值 |
|---|---|---|
| **私有执行底座** | **24/7 虚拟 AI 团队与多通道指挥**（`#/world` + 微信/企微/飞书/QQ/GitHub） | 人不在电脑前也能在常用 IM 里随时派活，隔离工位长程执行，只汇报待拍板事项与成品 |
| **私有执行底座** | **真实登录态浏览器 + 多订阅溢出 + 多机织网** | 直连已登录标签页穿透付费墙/内网；统一聚合国内 Coding Plan 与海外订阅自动溢出；零信任 `tofu://` 串联笔记本与实验室 GPU |
| **硬门禁成品工坊** | **零幻觉科研与顶会论文工坊**（[`docs/DOCUMENT_PIPELINE.md`](docs/DOCUMENT_PIPELINE.md)） | 代码级门禁强制 **0 编造数字**（绑定实验源文件）、**真 DOI 引文核查**、ACL/EMNLP/ICLR/NeurIPS/ICML 模板强校验与双盲 A/B 采纳 |
| **硬门禁成品工坊** | **一站式专业交付流水线** | 拖入一篇论文或资料，一站式产出双栏保版式精译 PDF、可编辑 Morph 动效 PPTX、论文播客与配音讲解视频 |
| **ToB 交付优势** | **纯 Rust 单二进制、零 Python 依赖、原生 TofuDB** | 断网/内网与国产 Linux 一键部署，默认自带 WAL/COW B+Tree 与混合检索，多用户无缝切换 PostgreSQL |

## 使用方式与商业版本（源码自建全功能无锁 · ToC / ToB 分层）

> **开源承诺**：直接从本仓库源码自建（`git clone` / `make deploy`）默认即为 **「自建完整版（Self-Hosted）」**——全部本地能力开放、不限设备、零弹窗；仅官方商业发行包在注入 `TOFU_LICENSE_PUBLIC_KEYS` 后启用商业授权分级。完整中国市场 ToC / ToB 策略见 [商业化与产品化架构](docs/COMMERCIALIZATION.md)。

| 适用形态 | 目标人群 | 价格（国内 / 海外） | 核心价值 |
|---|---|---|---|
| **源码自建版（MIT）** | 开发者、极客、贡献者 | **¥0 / $0 永久完整** | GitHub 源码自建默认全功能无锁、不限设备、原生 Rust 运行时与 TypeScript SDK |
| **按需冲刺加油包（ToC）** | 赶论文截稿/答辩/研报的个人用户 | **¥19 体验 / ¥49 论文冲刺 / ¥199 深度交付**（$5 / $15 / $49） | **零配置开机即用**：不用配 API Key、不绑年费，内置钱包/微信支付宝/兑换码 60 秒跑出首份核验成品 |
| **个人省心版 Pro（ToC）** | 硕博科研人、独立开发者、一人公司、分析师 | **¥39/月 · ¥299/年**（早鸟 **¥199/年** · 学生 **¥99/年**）<br>$19/月 · $149/年（早鸟 $99/年） | 官方一键桌面安装包与自动更新、**免公网服务器微信/企微/飞书云中继**、最多 5 台设备加密穿透、年度顶会与演示模板库、无水印导出与 SHA-256 凭证（自带订阅/Key 零算力加价） |
| **高校课题组版（ToB）** | 高校导师（PI）、重点实验室、医院科研科 | **¥19,800/年**（25 席 · 折合 ¥66/人/月）<br>院系版 ¥49,800/年（100 席）· 海外 $2,900/年 | **精准卡在高校免招投标直采红线内**；支持断网 Ed25519 离线授权、不限校内 GPU 节点、多用户隔离、共享本地模型与文献语料、科研经费 1 页采购说明书（[`site/lab-brief.html`](site/lab-brief.html)）与增值税专票 |
| **企业私有化 / Overlay（ToB）** | 研发团队、投研咨询、政企与合规机构 | **团队私有版 ¥58,000/年起**<br>**定制 Overlay ¥12万–¥30万/项目起** | 企微/飞书/钉钉深度私有接入、SSO/LDAP、内部网关与知识库私有 Overlay（[`PUBLIC_CORE.md`](docs/PUBLIC_CORE.md) `tofu.bundles`）、国产 Linux 单二进制离线交付与审计 |

双语产品页见 [`site/index.html`](site/index.html)，1 页可打印高校采购说明书见 [`site/lab-brief.html`](site/lab-brief.html)，离线 Ed25519 授权引擎位于 [`packages/tofu-front-rs/host/src/licensing/`](packages/tofu-front-rs/host/src/licensing/)。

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
