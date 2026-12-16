# 新 Agent 能力上手指南 — 挂在共享底盘上,不要重造轮子

> **铁律(charter 2026-07-27,owner 拍板):** 新增任何 agent 驱动的功能 MUST 建在共享底盘上:
> agent 循环用 `packages/tofu-core-rs/` 的会话引擎(+ `AbortSignal`),
> 「一句话 → 成品」类能力用 `packages/tofu-media-studio/` 的 ProductionRuntime +
> `AgentToolWorkflow` 固定节点契约，编译到共享阶段图。
> **禁止**新增私有的多轮工具调用循环、私有的中止逻辑、私有的崩溃恢复。
> 棘轮 the owning crate's test suite 会把新私有循环打成红。
> 底盘缺能力时**改底盘**,不在调用方打补丁。

---

## 1. 你要建的是哪种能力?

| 形状 | 例子 | 该用的底盘 |
|---|---|---|
| 多轮「LLM ↔ 工具」循环,直到模型不再调工具 | paper 报告、QA、自由检索、综述 | `run_agent_loop` + `AbortSignal`(本文档) |
| 固定交付节点、节点内允许模型工作的 agent-based 工具 | PPT、完整视频制作、研究交付、长篇报告 | `AgentToolWorkflow` + `WorkflowNode` + 现有 `Stage` / ProductionRuntime，见 `docs/modules/production.md` |
| 单发 LLM 调用(无工具、无循环) | 翻译、摘要、术语回填 | 直接 `dispatch_chat` / `dispatch_stream`,**不需要** agent 底盘 |

判断错了形状才会觉得底盘不够用——先对号再动手。

固定流程工具与自由委托有不同的控制权：流程及节点契约由代码声明，模型只在
节点内工作，输出必须通过 JSON schema 和领域门禁。定义可用 `describe()`
导出，schema 为 `contracts/agent_tool_workflow_v1.schema.json`；这份描述不授予
模型、工具或文件权限。复用现有调用、任务、检查点、取消和质量交付入口。

普通对话直接选用语义工具，不要求用户切换 Goal 模式。返回 task_id 只是接收
工作，对话可以继续处理同次委托的其他事项；后台任务的实际结果决定是否交付。
固定流程不会自行获得递归自我改进的能力。

## 2. `run_agent_loop` 五分钟接入

底盘拥有**控制流 + 三处中止检查**(轮前 / 流后 / 工具间——第三处修过「Stop 点了没反应」的真 bug,不可省);
你的引擎只提供几个钩子,所有引擎特定的 I/O(事件、内容缓冲、usage 累加)都留在钩子里。

```python
from lib.agent_loop.agent_loop import AbortSignal, LoopDirective, run_agent_loop

# ① 中止信号:三种存量机制统一成一个谓词,按你的场景选一个构造器
abort = AbortSignal.from_event(task['abort_event'])   # threading.Event(paper 引擎)
abort = AbortSignal.from_task_flag(task)              # task['aborted'] 旗标(chat)
abort = AbortSignal.from_callback(self.abort_check)   # 回调(swarm);None → 永不中止
abort = AbortSignal.never()                           # 没有中止路径(如定时器轮询)

# ② 钩子:一轮 LLM 调用(包 dispatch_stream,带上你自己的回调)
def dispatch(rnd, tools):
    return dispatch_stream(messages, model=model, tools=tools, ...)

# ③ 钩子:执行一个工具调用并自己发事件/追加 tool 消息
def execute_tool(rnd, tc): ...

outcome = run_agent_loop(
    abort=abort,
    round_tools=MY_TOOLS,
    dispatch=dispatch,
    execute_tool=execute_tool,
    on_round_result=lambda rnd, msg, finish, usage: accumulate(usage),   # 可选
    on_tool_round=lambda rnd, msg: messages.append(assistant_turn(msg)), # 可选
    retry_bonus=detect_premature_close,  # 可选:识别流过早关闭并重试
)

if outcome.aborted:
    ...  # 不要落盘最终结果;outcome.exit_reason 说明在哪一处中止
```

**契约要点:**
- `dispatch(rnd, tools)` 返回 `(msg, finish, usage)`;`msg['tool_calls']` 非空则驱动工具执行。
- `round_tools` 每轮保持可用；没有“工具轮数”超参数。模型返回无工具调用的
  assistant 消息时自然结束。不要靠末轮撤掉工具来逼模型收束。
- `execute_tool` 只在「工具间中止检查」通过后被调;它负责发自己的 `tool_start`/`tool_done` 事件并把 `role:'tool'` 消息追加进 messages。
- 循环**不捕异常**——dispatcher 的 `AbortedError` 原样传播到你的 handler。
- `AbortSignal` 实例可直接传给 `dispatch_stream(abort_check=signal.is_set)`。
- provider continuation、预算/oracle 门和任务特定熔断只能由
  `decide_round` / `before_tools` / `after_tools` 返回 typed
  `LoopDirective`；调用方不再写自己的 `continue` / `break` 循环。

## 3. 现成的 `execute_tool` 范本:别重抄

`packages/tofu-paper/` 的 **`make_research_tool_executor`** 是共享闭包工厂:
解析+schema 修复参数 → 发 `tool_start` → 跑 `_execute_report_tool` → 发 `tool_done`(带
engineBreakdown/verticals)→ 经 `ToolResultEnvelopeV2` 追加 8k 单结果/24k 轮聚合上限的
tool 消息，超限证据转 owner-scoped artifact。paper 的 insight 与 recommend
两个引擎曾经各自内联了一份逐字节相同的闭包,现在只剩这一个。你的能力若需要
web_search / fetch_url 工具,**直接复用** `_execute_report_tool`(它复用 chat 的
`_web_search_one`/`_fetch_url_one`,前端渲染 schema 与聊天模式完全一致)——另起炉灶的
平行实现会静默丢掉 chat helper 计算的字段。

## 4. 已在底盘上的调用方(照抄最近的一个)

| 调用方 | 文件 | 特点 |
|---|---|---|
| paper 报告引擎 | `packages/tofu-paper/` | threading.Event 中止 + 内容缓冲 + 事件投影,最全范本 |
| paper QA 引擎 | `packages/tofu-paper/` | 最小接入,适合入门抄 |
| paper 综述/洞察/立意/自由检索 | `survey` / `insight_engine/_synthesize` / `ideate` / `recommend_engine/_research` | facade 打补丁纪律(测试 patch 引擎属性而非 dispatch 本体) |
| scheduler timer | `packages/tofu-scheduler/` | `AbortSignal.never()` 的无中止路径范本 |
| 视频分镜作者 | `packages/tofu-media-studio/` | 窄工具集 + 每场景 token 预算 + 失败降级范本 |
| root chat | `packages/tofu-tasks/` | typed policy hooks + task wire/event 投影；主迁移范本 |

## 5. 私有循环零豁免

生产代码中已没有祖父豁免的 LLM↔tool 私有循环。
the owning crate's test suite 扫描所有受管代码，并用合成 AST
样例自测检测器；检测器不再依赖一个真实违规循环留在仓库里。

## 6. Standalone Headless `AgentRunner` & `tofu chat` / `tofu run` 底盘接入

单二进制无守护进程模式（`tofu run` / `tofu chat`）同样挂在统一底盘 `packages/tofu-core-rs/src/engine/agent_runner.rs` 上，绝不另起私有循环或私有压缩/撤销实现：

- **L1 取代账本（`InMemoryContextLedgerPort`）**：复用 `packages/tofu-compaction/src/context_ledger/`（`MemoryLedgerStore` + `l1_skeleton` + `reconcile_watermarks` + `context_compiler`）接入 `AgentRunner`。
  - *Problem*：长程编码 20–60 轮中重复 `read_file`/`edit_file`/`git_status` 输出不断堆积，此前独立模式 `ledger_active=false` 且 `RuntimeOptions.ledger=None`，只能等到 85% 全量重总结。
  - *Decision*：在 `AgentRunner` 中接入纯内存 `InMemoryContextLedgerPort`（零 DB/零守护进程），水位以下 100% 保持已发送前缀逐字节不变（OpenAI/Responses KV-cache 零失效），跨过 L0 高水位后批量将过期文件读取折叠为 24-token `SupersededReceipt` 墓碑并保留 `recall_span` 无损召回；`/compact` 统一走 `packages/tofu-compaction/src/prompt.rs` 的 `SUMMARY_SYSTEM_PROMPT` 结构化压缩管线（离线时回退到确定性证据提取），完整保留 `Current Working State`、`Modified Files`、`Errors & Blockers`、`Ruled Out / Dead Ends`。
  - *Alternatives considered*：直接截断消息文本（破坏工具/路径/报错证据）或在每轮前动态重写旧消息（破坏上游 KV-cache 前缀）。
- **统一时光机（Shadow-Git 检查点 + JSONL 会话树）**：复用 `packages/tofu-core-rs/src/engine/tools/checkpoint_git.rs` 的零干扰影子 Git，通过可复用服务端口 `WorkspaceCheckpointPort` / `ShadowGitCheckpointService` 暴露给 CLI 与后端/Web Diff Drawer。
  - *Problem*：`tofu chat /tree <NODE>` 此前只切换对话分支，磁盘文件停留在未来状态导致对话与代码分裂。
  - *Decision*：`AgentRunner` 通过 `ShadowGitCheckpointHook` 在含文件写/命令变更的 Turn 自动捕获前后检查点（零只读开销、绝不修改用户 `.git/HEAD` 或 `.git/index`），并将 `workspace_checkpoint_id` 写入 `packages/tofu-core-rs/src/engine/jsonl_session.rs` 的 `SessionEntry`；`/diff [NODE]`、`/rewind <NODE>` 与 `/tree <NODE> [--sync-workspace]`（以及 `tofu run --diff/--rewind/--tree`）原子同步工作区与对话树。
  - *Alternatives considered*：对用户真实 `.git` 执行 `git stash`/`git checkout`（破坏用户暂存区与分支状态）。
- **交互式 TUI v2（`packages/tofu-core-rs/src/engine/headless_cli.rs`）**：TTY 下启用 raw-mode 多行输入、历史导航、`@path` 工作区模糊补全与注入、`/` 命令菜单、流式 ANSI Markdown/代码块高亮、实时工具 spinner、`edit_file` 彩色 inline diff、紧凑底部状态栏（model / reasoning / ctx% / cache% / cost），非 TTY/管道自动优雅降级；`HeadlessSignalGuard` 与 `Esc`/`Ctrl-C` 绑定单轮 `CancelToken`（中断当前轮并返回提示符，连续两次空闲 `Ctrl-C` 退出）；`tofu chat --server URL` 走真实 SSE 多轮延续。

## 7. Headless 执行内核底盘能力（复用而非重造）

所有 coding / Terminal-Bench / 无头执行能力默认继承以下 `packages/tofu-core-rs/` 底盘保障：

- **OS 进程组隔离与收割器 (`packages/tofu-core-rs/src/engine/tools/command.rs`)**：受管前台命令与 PTY 会话统一通过进程生命周期专用线程派生，并在 `pre_exec` 中挂载 `setsid()`、Linux `PR_SET_PDEATHSIG(SIGKILL)`（含 `getppid()` 竞态防护）、`oom_score_adj=1000` 与 `os_sandbox`；配合 RAII `ProcessGroupReaperGuard` 在正常退出、取消、超时或 `Drop` 时向整个进程组与会话树发送 `SIGTERM -> SIGKILL`，从内核机制杜绝孤儿测试/编译进程残留。显式持久化 `background: true` 命令保留脱离父进程存活语义。
- **有状态交互式 Unix PTY 会话 (`packages/tofu-core-rs/src/engine/tools/pty_session.rs`)**：基于 `libc` 原生 `posix_openpt` / `TIOCSWINSZ` / `TIOCSCTTY` 实现跨调用复用（并可通过 `ProductionToolPort::with_shared_pty_sessions` 跨轮共享）的交互式 PTY 管理器，通过 `run_command` 可选字段（`pty`、`session_id`、`stdin`、`close`、`rows`、`cols`、`wait_ms`、`list`）暴露，零破坏 `ToolProfile::MinimalCoding` Turn-1 体积，支持真实 `isatty()`、REPL 状态保持与 `Ctrl-C` (`\x03`) / `EOF` (`\x04`)。
- **零冷启动编辑后即时诊断 (`packages/tofu-core-rs/src/engine/tools/fs_ops.rs`、`ast_parser.rs`、`lsp.rs`、`mod.rs`)**：首次 `read_file` 代码文件即非阻塞触发 `lsp::warm_session_async` 预热；编辑后 `after_file_mutation` 通过 `lsp::post_edit_instant_diagnostics` 优先返回热身 LSP 诊断，并在冷启动/无头容器环境下即时回退到进程内亚毫秒级词法/结构语法门禁（`ast_parser::check_syntax_for_path`）与隔离的原生脚本检查（`python3 -B -m py_compile`、`node --check`、`sh -n`/`bash -n`）。
- **严格 Grammar 兼容的 `$defs` 内联编译 (`packages/tofu-core-rs/src/schema.rs`)**：`inline_schema_defs`、`sanitize_wire_tools`、`sanitize_structured_output_schema` 与 `sanitize_response_format` 在发出边界统一完成循环引用安全的 `$defs`/`definitions` + `#/...` 内联展开并剥离不受上游严格 grammar 转换器支持的元字段，保证工具 schema 与 structured output 永不泄露 `$defs`/`$ref`。

## 8.  checklist(提交前自查)

- [ ] 没有新写 `while` + LLM 调用 + 工具处理的循环(棘轮会红)。
- [ ] 中止走 `AbortSignal` 三个构造器之一,没有自己读 `task['aborted']` / 自造 Event 谓词。
- [ ] 工具执行复用或仿照 `make_research_tool_executor`,没有平行实现 search/fetch。
- [ ] 崩溃恢复/去重/进度若是「成品类」能力,走 `packages/tofu-media-studio/` 而非自建 TaskRuntime。
- [ ] 跑了 the owning crate's test suite 与 the owning crate's test suite。
