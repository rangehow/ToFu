# ToFu Harness 基准研究与排序差距台账（2026-11-26）

状态：只读研究 + 文档。本文不修改产品代码，不改变任何权限默认值。
测量时间：2026-11-26T17:52:33Z（host local 2026-11-27 01:52 CST）。
范围：前后端、任务协同、负责人/所有权、任务进展、错误诚实度、延迟与流式。
结论可核对；未核实处逐条标注。

## 0. 结论摘要

**选对象的标准是“在要比较的轴上确实领先”，不是名气。** 本报告用四类对象：
agentic 编码 CLI（Claude Code、Codex CLI/Cloud）、托管 agent 产品（Devin、GitHub Copilot coding agent）、多 agent/工作流框架（LangGraph、OpenAI Agents SDK、Microsoft Agent Framework、Temporal 作为 durability 参照），以及 ToFu 自己已经做过、可复现的 harness 基准（`docs/HARNESS_PERFORMANCE.md`、`docs/METRICS.md`）。没有把“Codex CLI 没有共享任务列表”这类缺失当成它的失败来打分；没有该机制就写“没有”。

**ToFu 已经领先、不应重造的部分：**
- 授权绑定的所有权：grant/binding/revocation、live validation、workspace 隔离、proof-only stale residue（`lib/project_dispatch/repository.py:1428-1449`、`:1637-1651`、`lib/project_dispatch/admission.py:276-299`、`lib/project_mod/stale_residue.py:36-79`）。
- 重启/中断恢复：restart-paused Turns 自动续跑、被中断的工具轮以“结果未知”收尾、swarm 子 agent 恢复（`docs/RUN_CONTINUITY.md:32-239`、`:1358-1425`、`:1428-1485`）。
- 类型化错误与结构化拒绝：`lib/error_envelope/__init__.py:1-30`、`lib/tasks_pkg/stream_handler/_intent_stall.py:239-256`。
- 流式/重连：last-event-id 重放、15s heartbeat、37.5s reconnect grace、7 天 replay retention（`frontend/src/api/conversation-sync.generated.ts:23-28`）；本机基准里 warm TTFR 102ms、settle 14.3ms，均为对照最好（`docs/HARNESS_PERFORMANCE.md:76-110`）。
- 上游额度等待：一等状态、用户可见 phase、reaper 豁免（`lib/tasks_pkg/provider_wait.py:1-31`、`:102-143`）；2026-11-26 16:27–17:08 的 29 个 burst 任务（可用日志全窗口 35 个唯一任务）被误杀，修复后为 0（§10）。

**最大的三个真实差距（按本文评分排序）：**
1. **负责人没有真正落到看板上**：`delegate_project_work` 的 `board_task_keys` 是可选字段，当前 2212 份 dispatch 文档中 **0 份**带 key；133 条 completed 看板行中 **0 条**能关联到 assignment（§7 G1）。
2. **“进行中”不是证据**：看板 `progress` 是模型写的文字；`task_is_idle` 只检查 `pending`，不检查 `in_progress`；当前 27 条 in_progress 中 3 条只有 `next_action` 且已超过 11.9 小时，另有 1 条 `needs_external_resource` 同样超过 11.9 小时；看板本身不投影每条任务的 `lastEvidenceAt`/phase（§7 G2）。
3. **“完成”不等于“已验证”**：133 条 completed 行没有一条带 assignment/delivery/checkpoint 证据；看板头注释明确说它是 model-authored、不是 evidence（`lib/conversations/coordinator_progress.py:1-15`）。用户看到“已完成”时，无法从看板区分 delivered、reviewed、reported-only（§7 G3）。

**前三个增量：** G1 负责人绑定 → G2 进展证据投影 → G3 完成证据/“reported complete, unverified”。三件都复用现有 dispatch/Turn/Attempt/delivery/radar 数据，不新建第二套状态机；各自有可复现的度量与验收（§9）。

**不作为前三件：** 并发 round 延迟已经被 execution shards 修到目标内（20 sessions 125–221ms，`docs/HARNESS_PERFORMANCE.md:381-386`）；当前真正的延迟缺口是 cold start 7.4s vs ≤2s（`:1628-1637`、`:1918-1929`），但它的回归风险高、且不影响“谁在做什么”的判断。共享任务领取队列（G7）会改变“谁能启动工作”，属于权限/默认语义，**需 owner 决定**，本报告不擅自推荐实施。

## 1. 方法与证据边界

- 只读：Git 工作树无产品代码变更；数据库用 `mode=ro` URI；日志只用 `rg -a` 读取。
- 外部来源：优先官方文档/官方博客/公开源码。`learn.chatgpt.com` 被 SSRF 防护拒绝、`developers.openai.com/codex/cli` 返回 403，因此 Codex 的结论只采用可访问的 OpenAI 官方博客与 `github.com/openai/codex`；Codex CLI 的 resume/fork 细节未核实，不作为论据。
- ToFu 基准：`docs/HARNESS_PERFORMANCE.md` 自己的 codex/claude-code/opencode/pi 对照与 `docs/METRICS.md` 的 M1–M7 定义/基线/目标，是“第一 harness”的现成度量框架；本文优先复用，不另造形容词。
- 看板数据是 2026-11-26T17:44Z 的**实时快照**（8 个 board head，测量期间有并发写入；27 vs 之前的 29 条 in_progress 是同一原因）。这不是历史统计。
- 未核实项集中在 §12.4；不要把“文档没写”当成“产品没有”。

## 2. 对象选择：为什么是它们

| 类别 | 对象 | 在哪个轴上确实领先（可核对） | 来源 |
|---|---|---|---|
| Agentic CLI | **Claude Code** | 子 agent 独立上下文/工具/权限；agent teams 的共享任务列表、依赖阻塞、lead-assign/self-claim、文件锁；`/rewind` checkpoint；allow/ask/deny 权限；agent view 的后台会话总览 | [sub-agents](https://code.claude.com/docs/en/sub-agents)、[agent teams](https://code.claude.com/docs/en/agent-teams)、[checkpointing](https://code.claude.com/docs/en/checkpointing)、[permissions](https://code.claude.com/docs/en/permissions)、[agent view](https://code.claude.com/docs/en/agent-view) |
| Agentic CLI / 托管 | **Codex CLI + Codex Cloud** | CLI 的 stateless Responses 循环、SSE 流、prompt cache、compaction；Cloud 的“每任务独立云沙箱、并行、实时进度、终端/测试输出引用”；sandbox + approval + managed network policy + OTel | [Unrolling the Codex agent loop](https://openai.com/index/unrolling-the-codex-agent-loop/)、[Running Codex safely](https://openai.com/index/running-codex-safely/)、[Introducing Codex](https://openai.com/index/introducing-codex/)、[openai/codex](https://github.com/openai/codex) |
| 托管 agent 产品 | **Devin** | 统一 Progress 视图（shell/IDE/browser 日志同屏）、实时接管、side chat 只读、并行 managed Devins、Session Insights | [Devin docs](https://docs.devin.ai/)、[session tools](https://docs.devin.ai/work-with-devin/devin-session-tools)、[when to use](https://docs.devin.ai/essential-guidelines/when-to-use-devin) |
| 托管 agent 产品 | **GitHub Copilot coding agent** | session vs environment 分离；cloud sandbox/Actions；session logs；跨客户端可恢复 session；59 分钟硬上限（作为平台约束对照） | [About coding agent](https://docs.github.com/en/copilot/concepts/agents/coding-agent/about-coding-agent) |
| 多 agent 框架 | **LangGraph** | 每个 super-step checkpoint、pending writes、`exit/async/sync` durability、time travel、HITL interrupt | [persistence](https://docs.langchain.com/oss/python/langgraph/persistence)、[checkpointers](https://docs.langchain.com/oss/python/langgraph/checkpointers) |
| 多 agent 框架 | **OpenAI Agents SDK** | 默认 tracing（task/turn/agent/generation/function/guardrail/handoff spans）；handoff 作为工具、同一 run 内转移控制、输入/输出 guardrail 边界 | [tracing](https://openai.github.io/openai-agents-python/tracing/)、[handoffs](https://openai.github.io/openai-agents-python/handoffs/) |
| 多 agent 框架 | **Microsoft Agent Framework** | 函数式/图工作流、显式多 agent 执行路径、长任务/HITL 状态管理、Harness Agent 的 planning/todo/compaction/observability | [overview](https://learn.microsoft.com/en-us/agent-framework/overview/agent-framework-overview) |
| Durability 参照 | **Temporal** | Event History 重放、已完成步骤不重跑、Activity retry/heartbeat timeout、Worker 崩溃后工作转移 | [durable execution](https://docs.temporal.io/encyclopedia/durable-execution) |

**反稻草人声明：** 本文不声称 Codex CLI 有共享任务列表，也不声称 LangGraph 有用户可见的任务看板，更不把“GitHub Copilot 有 59 分钟上限”当成它的失败——那是托管平台的前置条件。对照表只比较该对象确实提供的机制；缺失的机制不参与打分。

## 3. 基准对照表

> 每行三列：他们怎么做 / ToFu 今天怎么做（file:line）/ 差距。差距为“ToFu 领先”时也明确写，不为了凑差距而造差距。

| 轴 | 他们怎么做（代表） | ToFu 今天（file:line） | 差距 |
|---|---|---|---|
| 子任务编排 | Claude Code subagents/agent teams；Devin 并行 sessions；Codex Cloud 并行任务 | `delegate_project_work` 立即返回、独立 birth、review loop、poll phases（`docs/PROJECT_COORDINATION.md:6573-6650`、`:721-790`；`lib/conversations/review_loops.py:39`） | ToFu 是 Coordinator 驱动，没有共享可领取任务列表；board↔assignment 覆盖事实为 0（G1） |
| 任务/所有权语义 | Claude Code lead-assign/self-claim + file lock（文件所有权仅建议）；Devin pause/takeover；Temporal workflow/run identity | immutable grant/binding/association/workspace；cancel revokes；proof-only residue（`lib/project_dispatch/repository.py:1428-1449`、`:1637-1651`、`lib/project_mod/stale_residue.py:36-79`） | authority 更强；board 不显示 owner；无跨 binding handoff；路径所有权仅事后 radar（G1/G4/G5） |
| 进度/可观测性 | Claude Code agent view（15s row summary）；Devin unified Progress；Codex Cloud 实时进度+日志引用 | 看板 one source、typed blocker、due commitment、双时钟 liveness、provider wait（`lib/conversations/coordinator_progress.py:1-52`、`lib/tasks_pkg/liveness.py:99-124`、`lib/tasks_pkg/provider_wait.py:1-31`） | `progress` 是 prose；`in_progress` 可无 live dispatch；无 `lastEvidenceAt` 投影；`workEvidence` coverage=unknown（G2） |
| 中断恢复 | Claude Code checkpoint//rewind/resume（背景 subagent 不恢复）；LangGraph super-step checkpoint/pending writes；Temporal event-history replay | restart-paused Turn 自动续、interrupted tool round 不重跑、swarm 子 agent 恢复（`docs/RUN_CONTINUITY.md:32-239`、`:1358-1425`、`:1428-1485`） | ToFu 在 agent-specific 恢复上领先；没有 Claude Code 式一键 code+conversation rewind（整轮回退被明确拒绝） |
| 权限/边界 | Claude Code allow/ask/deny；Codex sandbox+approval+managed network；Copilot cloud sandbox/Actions | default deny、workspace 隔离、approval delegate 不放宽（`lib/project_dispatch/scope.py:437-438`、`docs/contracts/TOOL_EXECUTION_POLICY.md:458-475`、`:777-806`） | 执行边界同级或更强；缺用户可编辑的规则/解释视图（需 owner 决定，不改默认值） |
| 错误诚实度 | Claude Code 明确写 status lag/checkpoint 限制；Codex Cloud 日志/测试引用；Copilot 明说 logs 不替代 review | typed error envelope、结构化 intent stall、board 明说非 evidence（`lib/error_envelope/__init__.py:1-30`、`lib/tasks_pkg/stream_handler/_intent_stall.py:239-256`、`lib/conversations/coordinator_progress.py:1-15`） | 错误消息强；completed 无证据（0/133）、in_progress 可无 live dispatch（G2/G3） |
| 延迟/流式 | Codex SSE+prompt cache+compaction；Claude Code agent view；Devin 实时 shell/IDE | warm TTFR 102ms、settle 14.3ms、0 prefix breaks、SSE replay；20-session 125–221ms；cold start 7.4s（`docs/HARNESS_PERFORMANCE.md:76-110`、`:381-386`、`:1628-1637`） | warm 流式领先；cold start 7.4s vs ≤2s；单 session steady 45.8ms vs codex 38.3ms（G6） |

### 3.1 子任务编排

**他们怎么做**
- Claude Code：subagent 在独立 context window 运行，带自己的系统提示、工具白名单、独立权限；可用 `isolation: worktree` 隔离；agent teams 用共享任务列表协调，任务有 pending/in progress/completed，依赖未完成时显示 blocked，teammates 不能 self-claim blocked，但 lead 可以 assign；完成后可 self-claim 下一个未分配、未阻塞任务，claim 用 file locking 防并发重复领取（[sub-agents](https://code.claude.com/docs/en/sub-agents)、[agent teams](https://code.claude.com/docs/en/agent-teams)）。
- Devin：可并行多个 session；用 Ask Devin 先 scope，再 `/handoff` 把本地长任务交给 cloud Devin；managed Devins/API 用于批量编排（[when to use](https://docs.devin.ai/essential-guidelines/when-to-use-devin)）。
- Codex Cloud：每个任务在自己的云沙箱、预加载仓库，可并行许多任务（[Introducing Codex](https://openai.com/index/introducing-codex/)）。

**ToFu 今天怎么做**
- `delegate_project_work` 在参数完整时立即返回 `starting`，Worker 的实际 birth 在独立线程完成；失败通过后续 `poll` 以 `failed_to_start` 返回，不阻塞 Coordinator（`docs/PROJECT_COORDINATION.md:6573-6650`、`lib/conversations/coordinator_workers.py:227-289`）。
- 可选独立 review loop：reviewer Workers 按 role/round 复查，findings 通过普通 follow-up 回到作者（`lib/conversations/review_loops.py:39`、`:371-413`）。
- Coordinator 用 `poll` 看 Worker 的 `running/needs_review/reviewed/delivering/delivered/held/ended/cancelled` 阶段，wait 由现有 tool invocation 承载（`docs/PROJECT_COORDINATION.md:721-790`）。
- 看板覆盖是**可选**的 `board_task_keys`，契约明确说“omit for unknown coverage”（`contracts/project_dispatch_v1.schema.json:2180`）。

**差距**
- ToFu 的编排是 Coordinator 驱动：没有“共享可领取任务列表”，Worker 不能从看板 self-claim 下一件未阻塞任务；`board_task_keys` 事实上未使用（0/2212，§7 G1）。
- 反过来，ToFu 有 Claude Code task list 没有的 authority-bound delegation、review loop、typed blocker、due commitment；不是“编排能力缺失”，是“共享队列/领取”这一层缺失。该层若要做，必须复用 dispatch grant，不能造第二套调度器（§8、§11）。

### 3.2 任务与所有权语义

**他们怎么做**
- Claude Code agent teams：lead 可显式 assign，teammate 可 self-claim；claim 用 file locking；依赖完成会自动 unblock；但文件所有权只是**建议**（“给每个 teammate 不同文件，避免覆盖”），不是强制；“Task status can lag”——teammate 可能忘记标 completed，导致依赖一直 blocked（[agent teams](https://code.claude.com/docs/en/agent-teams)）。
- Devin：session 拥有自己的 VM/IDE/browser；接管前要求先 pause，避免并发编辑；side chat 只读，不能改文件/跑命令（[session tools](https://docs.devin.ai/work-with-devin/devin-session-tools)）。
- Temporal：workflow/run 的身份与进度由 Event History 持久化；完成步骤不重跑，Activity 失败按 Retry Policy 重试，Heartbeat Timeout 也算失败尝试（[durable execution](https://docs.temporal.io/encyclopedia/durable-execution)）。这不是“任务看板所有权”，但它是“谁拥有这次执行”的最强 durable 语义参照。

**ToFu 今天怎么做**
- 所有权不是一个字段，而是 **grant + binding + execution association + workspace**：
  - `validate_own` 每次重新校验 owner/project、grant 未 revoked、binding 未过期、Stop 未发生、source Turn 仍是 live（`lib/project_dispatch/repository.py:1428-1449`）。
  - `bind_execution` 的 execution association 不可变；同一 assignment 在 resumed attempts 间拥有同一个 checkout（`repository.py:1510-1545`、`lib/project_dispatch/admission.py:473-484`）。
  - 取消先 `revoke` grant（revision+1、revoked=True），再通过既有 cancellation port 停掉绑定的 Attempt/同 Worker conversation 的其他 live Attempt（`lib/project_dispatch/service.py:721-735`、`:753-777`、`repository.py:1637-1651`）。
  - workspace 由 `owned_workspace` 校验：必须是有 owner、task_id、project_root、workspace_path、workId 的 registered isolated checkout；config/cwd/cached receipt 不能转移 worktree（`admission.py:276-299`）。
  - stale residue 只有两种证明才可处置：blob 已在 branch 可达的 revision 中提交，或某个永远不能 publish 的 delivery 自己记录过该 blob；否则拒绝（`lib/project_mod/stale_residue.py:36-79`、`:81-121`、`:124-145`）。
- 看板的 `active_dispatch` blocker 不再读存储里的 `execution.status`（那只是 association），而是通过 `assignment_execution_status` 从绑定的 Attempt/Turn 派生 live 状态（`lib/conversations/coordinator_progress.py:485-528`、`lib/project_dispatch/continuation.py:453-466`）。这正是 2026-11-25 `3115e7c5`/`c9ed13c7` 修掉的“伪造 execution.status”坑。

**差距**
- ToFu 的 authority 语义比 Claude Code agent teams 更强（默认拒绝、不可变绑定、可撤销、proof-only residue）；但**看板没有把 owner 显示出来**：0/2212 dispatch 文档带 boardTaskKeys，0/133 completed 行能关联 assignment（§7 G1）。这是“机制存在但没被使用”，不是“机制不存在”。
- 跨 binding 的显式 handoff 不存在：`coordinator_progress` 的 head 属于当前 binding，replaced binding starts without a board（`lib/conversations/coordinator_progress.py:3-5`）。旧 Worker 的 grant 仍由 dispatch recovery 管，但新 Coordinator 看不到旧看板的开放任务；这是 G5。
- 路径所有权目前是**事后雷达**：`integration_radar` 记录每个 conversation 成功写过的路径，只给 notify-only 建议，不等待、不拒绝、不预分配（`lib/project_mod/integration_radar.py:1-25`）。两个 Worker 可以在同一路径上并行，冲突在 delivery 才被发现；这是 G4。

### 3.3 进度与可观测性

**他们怎么做**
- Claude Code agent view：所有 background session 一屏；每行有状态、age、PR 链接；working 行的 summary 最多每 15 秒从最近输出更新一次，turn 结束时由小模型写一条新 summary，长 turn 每几分钟重写；needs-input/completed 分组；有 peek panel 和 attach（[agent view](https://code.claude.com/docs/en/agent-view)）。但它自己文档承认 “Task status can lag”（[agent teams](https://code.claude.com/docs/en/agent-teams)）。
- Devin：Progress tab 把 shell commands、code edits、browser activity 放在一个 unified view；Session Insights 用于回看 trajectory（[session tools](https://docs.devin.ai/work-with-devin/devin-session-tools)、[when to use](https://docs.devin.ai/essential-guidelines/when-to-use-devin)）。
- Codex Cloud：实时显示进度；用终端日志和测试输出的引用来提供可验证证据（[Introducing Codex](https://openai.com/index/introducing-codex/)）。

**ToFu 今天怎么做**
- 看板是 Coordinator 写的唯一进度源，也是它的 checklist；`update_task_progress` 和 `todo_write` 写同一个 head，round 携带 `progress_view` 让浏览器实时刷新（`lib/conversations/coordinator_progress.py:1-52`）。
- pending 任务必须有 typed blocker：`active_dispatch`（同 binding 的 live assignment）、`blocked_by_dependency`、`needs_external_resource`、`needs_owner_decision`、`next_action`；free-text reason 不能代替（`coordinator_progress.py:143-177`；`docs/PROJECT_COORDINATION.md:2662-2737`）。
- due 是承诺：新/改 due 必须在未来；open commitment 不能消失或丢 due；同一 title 不能有两个 open；board 写在同一 CAS 里合并 commitment receipts，并按最早 due 臂一次 one-shot scheduler wake（`lib/conversations/coordinator_commitments.py:14-38`、`:75-105`）。
- liveness 用双时钟：`_t_last_event` 与 `_dispatch_heartbeat` 都必须 stale 才判 wedged；命令有自己的 silence ladder；explained wait 覆盖 storage/workspace admission/child invocation/device/provider quota/filesystem（`lib/tasks_pkg/liveness.py:54-71`、`:99-124`、`:126-154`、`lib/tasks_pkg/explained_wait.py:1-50`）。
- provider quota/limit 是一等 wait：marker 带 provider 的 `until`，phase frame 只在 hold 可能超过 reaper 阈值时发；`live_provider_wait` 到期后普通 silence 判断恢复（`lib/tasks_pkg/provider_wait.py:1-31`、`:102-143`、`:161-193`）。
- 看板的 `workEvidence` 只覆盖 latest request + 一个 newest admission-index page，`coverage=unknown`；它不是完整 active-assignment registry（`docs/PROJECT_COORDINATION.md:2462-2574`）。

**差距**
- 看板 `progress` 是模型文字；`task_is_idle` 只对 `pending` 生效（`coordinator_progress.py:179-196`），`in_progress` 即使没有 live dispatch 也不会被标记。当前 27 条 in_progress 中 3 条只有 `next_action` 且 >11.9h，另有 1 条 `needs_external_resource` >11.9h；看板不投影每条任务的 `lastEvidenceAt`/phase（§7 G2）。
- `workEvidence.coverage=unknown` 是诚实的设计，但用户仍无法回答“现在到底有几个 Worker 在为我做这件事、分别是哪几个”。Claude Code 的 agent view / Devin 的 Progress 至少把“正在做什么”放在一屏；ToFu 的看板把“任务”放在一屏，但 owner 仍需打开 Worker conversation 才知道细节。
- 反过来，ToFu 的 typed blocker、due commitment、provider wait 是 Claude Code task list/Devin Progress 没有的“可检查的等待语义”；不要因为要“像 agent view”而丢掉它们。

### 3.4 中断恢复

**他们怎么做**
- Claude Code：每个开始 turn 的 prompt 建 checkpoint，保留最近 100 个；`/rewind` 可恢复 code+conversation、只恢复 conversation、或只恢复 code；checkpoint 随 session 保存，resume 后仍可 rewind。限制：Bash-only 改动不跟踪；subagent 的 edits 通常不恢复；外部/其他 session 改动不跟踪；不是版本控制替代品（[checkpointing](https://code.claude.com/docs/en/checkpointing)）。resume 时 interrupted tool call 不会重跑；background subagent/Bash command 只会显示“didn't finish”，不会自动重启（[sessions](https://code.claude.com/docs/en/sessions)）。
- Codex：agent loop 是 stateless 的；压缩用 provider 的 compaction endpoint；SSE 流消费/重发；没有公开的“用户可 rewind 代码+对话”机制（[agent loop](https://openai.com/index/unrolling-the-codex-agent-loop/)）。
- LangGraph：每个 super-step checkpoint；节点失败时保留同 super-step 已完成节点的 pending writes，resume 不重跑成功节点；durability 有 `exit/async/sync` 三档，`exit` 明确不能在进程崩溃中恢复（[checkpointers](https://docs.langchain.com/oss/python/langgraph/checkpointers)）。
- Temporal：Event History 记录每一步；Worker 崩溃后另一个 Worker 重放 history 重建状态，已完成步骤不重跑；Activities 按 Retry Policy 重试，Start-To-Close/Heartbeat Timeout 算失败尝试（[durable execution](https://docs.temporal.io/encyclopedia/durable-execution)）。

**ToFu 今天怎么做**
- Restart-paused Turn 从 checkpoint 自动续跑，选择记录的 Turn 而不是 lane tail；later input supersedes 的不续；手动 shutdown/restart storm 不自恢复；失败有 restart notice（`docs/RUN_CONTINUITY.md:32-239`）。
- 被中断的工具轮不丢：`settle_interrupted_tool_round` 关闭最新 round，不重跑；有结果的保留结果+恢复提示，无结果的给显式 unknown-outcome；resumed agent 自己 reconcile（`docs/RUN_CONTINUITY.md:1358-1425`）。
- Restart 保留 Worker 的 sub-agents：重建的 session parent 借用 resumed Worker 的 live dispatch authority；Stop/revocation/settlement 仍 fence 子 agent（`docs/RUN_CONTINUITY.md:1428-1485`）。
- 文件层有 snapshot rewind / task redo，但没有 whole-round rollback promise（`docs/PROJECT_FILE_UNDO.md:116`）。

**差距**
- ToFu 在“agent topology 的中断恢复”上领先：Claude Code 明确不恢复 in-process teammates、不自动重启 background subagents/Bash；ToFu 恢复 swarm 子 agent、工具轮、重启 Turn。不要为了“像 Claude Code”而引入它的限制。
- ToFu 没有 Claude Code 那种“一个 `/rewind` 同时恢复 code+conversation 的最近 100 个 checkpoint”的用户入口；它有 per-file undo/redo + snapshot rewind，但明确不承诺 whole-round rollback。若 owner 要的是“像 /rewind 一样的一键回退”，这是一个产品决策，不是本文前三件；它也会和并发 writer 的隔离边界冲突（§8）。
- 跨 binding 的 handoff 仍是 G5：不是恢复失败，而是“新负责人看不到旧看板”。

### 3.5 权限与边界

**他们怎么做**
- Claude Code：allow/ask/deny 三类规则，按 deny→ask→allow 顺序，第一条匹配决定；规则由 Claude Code 执行，不由模型执行；默认 Manual，编辑/命令/网络请求前询问；另有 acceptEdits/plan/auto/dontAsk/bypassPermissions 模式（[permissions](https://code.claude.com/docs/en/permissions)）。
- Codex：sandbox 定义技术边界（可写哪里、能否联网、哪些路径保护），approval policy 决定何时必须问；managed network policy 允许已知目的地、阻止不想要的目的地、对不熟悉域名要求 approval；OTel 记录 user prompts/tool approvals/tool results/MCP/network allow-deny（[Running Codex safely](https://openai.com/index/running-codex-safely/)）。
- GitHub Copilot：cloud sandbox 或 Actions runner；无 repo write access 时 session 只读；repo ruleset/branch protection 可以阻止 PR（[About coding agent](https://docs.github.com/en/copilot/concepts/agents/coding-agent/about-coding-agent)）。

**ToFu 今天怎么做**
- `project_dispatch.scope.admit_tool` 在 consult/files/project/coordinator 每个 mode 都 default deny；ungranted name、custom tool environment、无法重新建立的 authority（lost carrier、revoked/rebound grant、unreadable record）都抛 `ToolAdmissionRefused`，settle 为 failed `tool_call_rejected`（`lib/project_dispatch/scope.py:437-438`；`docs/contracts/TOOL_EXECUTION_POLICY.md:777-806`）。
- workspace 是 registered owned isolated checkout；`owned_workspace` 拒绝 config/cwd/cached receipt 转移（`lib/project_dispatch/admission.py:276-299`）。
- approval delegate 是第三 receipt authority，但“never widens the gate”：approve 只绑定 exact call，deny 返回理由，undecided/malformed/timeout 回落到 human gate；policy 随 task 死亡、不继承、wildcard 拒绝、sub-agent 剥离（`docs/contracts/TOOL_EXECUTION_POLICY.md:458-475`）。
- 出站网络走共享 network authority（`docs/NETWORK.md`）；资源策略走 `docs/RESOURCE_CONTROL.md`，不为本地容量拒绝工作。

**差距**
- 执行边界上，ToFu 至少与 Codex/Claude Code 同级，且在“默认拒绝 + 不可变 grant + workspace 隔离”上更强；不建议改权限默认值。
- 差距在**可解释/可配置**：Claude Code 把 allow/ask/deny 规则放在 settings 里、用户可在 `/permissions` 查看每条规则来自哪个文件；ToFu 的规则主要是 role/profile/code，owner 看不到同等的“为什么这条被拒/怎么允许”的单页视图。改这个会触及权限语义，**需 owner 决定**，本文不把它列为增量。
- ToFu 有 typed refusal（`ToolAdmissionRefused` + error envelope），但没有 Claude Code 那种“用户编辑规则后下一条 tool call 立即生效”的热更新体验；这是 UX 差距，不是安全差距。

### 3.6 错误诚实度

**他们怎么做**
- Claude Code：错误页/限制文档明确写“task status can lag”“checkpoint 不恢复 subagent edits/Bash-only/external changes”；permission prompt/错误有明确 recovery；不假装成功（[agent teams](https://code.claude.com/docs/en/agent-teams)、[checkpointing](https://code.claude.com/docs/en/checkpointing)）。
- Codex：Cloud 提供 terminal log/test output 引用，让用户能 trace 每一步；“completed”对应 commit/PR，而不是一句自述（[Introducing Codex](https://openai.com/index/introducing-codex/)）。
- GitHub Copilot：明确“session logs do not replace your own review and testing”；59 分钟上限明确、不可延长（[About coding agent](https://docs.github.com/en/copilot/concepts/agents/coding-agent/about-coding-agent)）。
- Devin：统一日志是证据；side chat 只读；takeover 前要求 pause（[session tools](https://docs.devin.ai/work-with-devin/devin-session-tools)）。

**ToFu 今天怎么做**
- 所有用户可见错误走 closed enum 的 typed envelope：`kind/severity/retryable/message/hint/detail/model/context/source/raw/titleKey/hintKey`；`retryable` 是按 kind 的表，不是调用方随口说（`lib/error_envelope/__init__.py:1-30`、`lib/error_envelope/_constants.py:19-57`）。
- intent stall 的判定读结构化拒绝（`tool_rejection_descriptor` 的 `git_guard`），不读模型散文；只有 final tool batch 的失败才算 uncovered（`lib/tasks_pkg/stream_handler/_intent_stall.py:239-256`）。
- 看板头注释明确：board 是 model-authored summary，不是 evidence，也不授予 authority（`lib/conversations/coordinator_progress.py:1-15`）。
- typed blocker 让“等待”可检查；free-text 不能代替（`coordinator_progress.py:143-177`）。

**差距**
- 错误消息层很强；**状态诚实度**弱：completed 行没有 evidence（0/133），in_progress 行可以没有 live dispatch（3 条 >11.9h 只有 next_action），看板不显示 `lastEvidenceAt`。用户看到的“进行中/已完成”与真实状态可能不一致——这正是 owner 被烧过的形状。
- `worker_lost` 被标为 `retryable=True`，hint 说“retrying is safe; partial output may have been lost”（`lib/error_envelope/_constants.py:374-386`）。这在“reaper 杀了一个确实死掉的任务”时是诚实的；但在“任务其实在等 provider”时就会误导。2026-11-26 的 29 个 burst 任务误杀正是这个组合；修复后应保持“只有确认 wedge 才用 worker_lost”的语义（§10）。
- 与 Claude Code 相比，ToFu 的 typed envelope/hint 更系统；与 Codex Cloud 相比，ToFu 的“completed”缺少可点的 log/test output 证据链。G3 就是补这条链。

### 3.7 延迟与流式体验

**他们怎么做**
- Codex：SSE 逐事件流；请求 stateless、精确 prefix 以命中 prompt cache；上下文超过阈值时自动用 compaction endpoint；这些是它“长会话仍可用”的核心（[agent loop](https://openai.com/index/unrolling-the-codex-agent-loop/)）。
- Claude Code：background session 的 row summary 最多每 15s 更新，长 turn 每几分钟重写；peek/attach 不打断 session（[agent view](https://code.claude.com/docs/en/agent-view)）。
- Devin：shell/IDE/browser 实时可见；session 可 pause/takeover（[session tools](https://docs.devin.ai/work-with-devin/devin-session-tools)）。

**ToFu 今天怎么做**
- Warm server：TTFR 102ms / p95 120ms；settle after last response 14.3ms / p95 17.3ms；prefix breaks 0/930（`docs/HARNESS_PERFORMANCE.md:76-110`）。这是 ToFu 自己的对照基准，codex/claude-code/opencode/pi 同机同轮。
- SSE：每页一个 conversation event response；heartbeat 15s；reconnect grace 37.5s；replay retention 7 天；last-event-id cursor；multiplexed event source（`frontend/src/api/conversation-sync.generated.ts:23-28`、`frontend/src/core/conversation-sync.ts:1`）。
- 20 sessions：execution shards 已把 per-round overhead 从 2.1–6.5s 降到 125–221ms（second Turn 99–127ms），达到 ≤1.5× one-session 的目标（`docs/HARNESS_PERFORMANCE.md:381-386`）。
- 单 session steady `noop` 45.8ms vs codex 38.3ms（`docs/HARNESS_PERFORMANCE.md:1422-1430`）。
- Cold start：`serverctl start` 到两个 host ready 7.4s（6.5–8.8s）；suite execution host 7.3–8.1s；目标 ≤2s；剩余是 `import server` + pinning（`docs/HARNESS_PERFORMANCE.md:1628-1637`、`:1918-1929`）。

**差距**
- ToFu 在 warm TTFR、settle、prefix stability、reconnect/replay 上领先；不要为了“像 Codex”而重写流式层。
- 真实差距是 **cold start 7.4s vs ≤2s** 和单 session steady 45.8ms vs codex 38.3ms（约 7.5ms/round）。20-session 并发延迟已经不是差距；引用旧 baseline 2,029ms 会误导。
- frontend 有 630KiB 启动预算（`docs/FRONTEND_ARCHITECTURE.md:484-548`），但没有 p50/p95 first-paint 的用户可见 SLO；这是 measurement gap，不是已证实的 regression。若要做，先测再谈。

## 4. ToFu 已经领先的部分（不要重造）

1. **授权绑定而非“自述所有权”**：grant/binding 每次 live validate；revoke 立即 fence；workspace 不可转移；stale residue 只认两种 proof。对照 Claude Code agent teams 的“Task status can lag”和“文件所有权只是建议”，ToFu 的 authority 语义更强。
2. **agent-specific 中断恢复**：restart-paused Turn、interrupted tool round、swarm 子 agent、foreground command records、effect classification。Claude Code 明确不恢复 in-process teammates、不自动重启 background subagents/Bash；ToFu 在这条轴上领先。
3. **typed blocker / due commitment / provider wait**：等待有类型、有 deadline、有 wake receipt；不是“模型说在等”。这是 Claude Code task list/Devin Progress 没有的。
4. **typed error envelope**：closed enum + retryable + hint + titleKey；比大多数 CLI 的字符串错误更系统。
5. **流式/重连**：last-event-id、heartbeat、replay retention；warm TTFR/settle 是实测最好。
6. **proof-only stale residue**：不按 size/age/count 猜；不能证明就拒绝。这比“清理 working tree”的常见做法安全。

## 5. 所有权机制深挖

### 5.1 “owner”今天到底意味着什么

- **授权 owner**：`grant.owner` + `grant.tenant` + `request.coordinatorId` + `grant.bindingRevision` 四者同时匹配，且 grant 未 revoked、binding 仍 live、source Turn 仍 live、Stop 未发生（`repository.py:1428-1449`）。
- **执行 owner**：`execution` 是不可变 association（turnId/attemptId/taskId）；一个 assignment 的所有 resumed attempts 共用同一个 `taskId`/checkout（`repository.py:1510-1545`、`admission.py:473-484`）。
- **工作区 owner**：workspace row 必须匹配 owner/task_id/project_root/workspace_path/workId；config 或 cwd 不能把 Worker 引到另一个 checkout（`admission.py:276-299`）。
- **看板 owner**：board head 属于当前 Coordinator binding；replaced binding starts without a board（`coordinator_progress.py:3-5`）。
- **路径 owner**：没有 per-path claim；只有 workspace 隔离 + delivery merge；`integration_radar` 事后记录写过的路径，notify-only（`integration_radar.py:1-25`）。

### 5.2 六个真实失败模式

| 失败模式 | 今天发生什么 | 外部参照 | 目标机制 | 可移植？ |
|---|---|---|---|---|
| 两个 Worker 碰同一路径 | 各自 isolated checkout；写不阻塞；delivery 时三方 merge，冲突才暴露；radar 只给建议 | Claude Code 建议不同文件但不强制；agent teams 有 file lock 只锁 task claim，不锁文件 | 派工时展示“重叠写路径”（radar 的已有记录），不改变授权；可选 advisory claim | 可移植（只读投影）；强制文件锁不可移植到多 writer 共享 checkout |
| 重启后 owner 是谁 | grant/association 持久；live status 从 Attempt/Turn 派生；binding 过期则拒绝 | Temporal 用 Event History 重建；Claude Code 用 transcript+checkpoint | 已基本具备；缺的是看板显示 assignment/phase/lastEvidenceAt | 可移植（投影） |
| owner 转移/抢占 | 只有 revoke + reissue；没有 partial transfer；binding 替换后旧 board 不可见 | Claude Code 无跨 session teammate 恢复；Devin 要求 pause 后 takeover | 显式 handoff digest（只读）；若真要 transfer，需新 grant epoch，owner 决定 | 部分可移植；中心化 scheduler 的 lease 转移不可移植 |
| dead owner vs slow owner | 双时钟 + explained wait + command ladder；provider wait 有 deadline；修复后 29→0（burst 唯一任务） | Claude Code 只有 session 状态，没有统一 liveness judge；Devin 有 session status | 看板显示 live assignment 的 lastEvidenceAt/phase/waited-until | 可移植（已有数据） |
| owner 中途放弃 | delivery 记录 discarded/closed；stale residue 只有 proof 才处置；不会静默 takeover | Claude Code checkpoint/rewind 是用户主动；Devin pause/takeover | 看板把 abandoned 行标成 `ended`/`ready_to_dispatch`，不自动改状态 | 可移植（投影） |
| 看板可见性 | `workEvidence` 只覆盖 latest request + one page，coverage=unknown；0/2212 boardTaskKeys | Claude Code agent view 一屏；Devin unified Progress | Evidence Graph View：board task ↔ assignment ↔ attempt/delivery ↔ last evidence（只读） | 可移植（复用现有 owner） |

### 5.3 结论

ToFu 的“所有权”在**授权**层是领先的；缺的是**可见性**和**跨 binding 的 handoff**。不要引入中心化 lease manager 或第二套 claim 状态机——那会把“授权 owner”和“调度 owner”拆成两个真相。正确方向是：用现有 grant/association/delivery/radar 数据生成一个只读的 ownership/progress projection，让 owner 在看板上看到“谁、在做什么、最后证据是什么、下一步是什么”。

## 6. 任务进展深挖

### 6.1 什么才算 progress

本文采用的定义：**progress = 新的、可持久化的证据**。不是 token 数、不是 elapsed time、不是模型自述。可用的证据类：
1. 新的 model round 产生了新的 tool call/result（按 call+result 的 canonical hash 去重）；
2. 新的 file write / path change（`integration_radar.recorded_paths`）；
3. 新的 verification/check 结果（测试、lint、构建、acceptance check）；
4. assignment/delivery 的状态迁移（queued→running→completed→reviewed→delivered/held）。

这四类都可以从现有 owner 读出；不需要新建 progress store。Elapsed time/token count 只能做辅助，不能单独证明 progress。

### 6.2 今天的信号在量什么

- `liveness` 量的是 **silence**：event clock + dispatch heartbeat 双 stale；命令有自己的 output silence；explained wait 覆盖已知等待（`liveness.py:54-71`、`:99-124`、`explained_wait.py:1-50`）。
- `provider_wait` 量的是 **provider-named deadline**：只有 provider 自己给了 `Retry-After`/reset header/`resets_at`/pacing hold 才 publish（`provider_wait.py:10-31`）。
- 看板量的是 **Coordinator 的判断**：status + progress prose + typed blocker；不是证据（`coordinator_progress.py:1-15`）。
- `workEvidence` 量的是 **latest request 的可选证据**：coverage=unknown，不是完整 active set（`docs/PROJECT_COORDINATION.md:2462-2574`）。

### 6.3 当前信号在哪里说谎（实测）

- **in_progress 可以没有 live dispatch**：27 条 in_progress 中，16 条 `active_dispatch`、5 条 `next_action`、1 条 `needs_external_resource`、5 条 none；其中 3 条 `next_action` 和 1 条 `needs_external_resource` 已 >11.9h。`task_is_idle` 只检查 pending，所以这些行不会被标记（`coordinator_progress.py:179-196`）。
- **completed 没有证据**：133 条 completed，0 条 linked assignment；12 条已 >24h。看板头说它不是 evidence，但 UI 仍把它当“完成”展示。
- **owner 需要打开 Worker conversation**：看板不投影每条任务的 `lastEvidenceAt`/phase/rounds/waited-until；`workEvidence` 只有 latest request + one page，coverage=unknown。
- **“等待”的语义不统一**：typed blocker 有 5 类，但看板不把 `provider_wait`/`delivery held`/`review pending` 映射到同一组 phase；用户看到的是 status + reason，需自己拼。

### 6.4 slow vs stuck vs blocked

建议用同一组 evidence 判定，不新增阈值：
- **slow**：live assignment + `_dispatch_heartbeat` fresh + 最近 event 在阈值内；显示 `running` + lastEvidenceAt。
- **stuck**：live assignment + 双时钟 stale + 无 explained wait；reaper 的现有判定；显示 `stalled`（只读投影，不改状态）。
- **blocked**：typed blocker（dependency/resource/owner decision）或 provider wait（until）/delivery held；显示 `waiting for: X until Y`。
- **ready**：没有 live assignment、没有 open blocker、没有 due；显示 `ready_to_dispatch`（尤其 in_progress + next_action 但无 dispatch）。

### 6.5 可比性与 partial results

- 可比性：rounds、tool-call hashes、written paths、checks 是可加的；token/elapsed 不是。跨 assignment kind 比较时用“phase + evidence age + next deadline”，不要用“进行了多久”。
- partial results：被中断的 tool round 已有 unknown-outcome + partial output 保留（`RUN_CONTINUITY.md:1358-1425`）；delivery 有 held/preserved 状态；看板应把 partial/held 单独显示，不能折成 completed。
- 用户不打开 session 能推断什么：目标应是“phase + 最后证据时间 + 等待对象 + 下一步”；不是“模型写了什么”。

## 7. 排序差距台账

评分：Impact（对 owner 日常使用的影响，1–5）× Leverage（复用现有机制的程度，1–5）÷ Regression risk（1–5，越高越危险）。分数只用于排序，不假装是物理量；同分按依赖顺序打破。

| 排名 | 差距 | Impact | Leverage | Risk | 分数 | 一句话理由 |
|---:|---|---:|---:|---:|---:|---|
| 1 | G1 负责人绑定 | 5 | 5 | 2 | 12.5 | 看板是 owner 的主视图；字段/契约/live status 都已存在，只差使用 |
| 2 | G2 进展证据 | 5 | 5 | 2 | 12.5 | 数据都在 Turn/Attempt/delivery/radar；只读投影，不改状态 |
| 3 | G3 完成证据 | 4 | 4 | 1.5 | 10.7 | 影响信任，但依赖 G1 的 assignment link；可先只读标注 |
| 4 | G4 路径所有权 | 4 | 3 | 2 | 6.0 | 冲突成本高，但预分配会碰授权边界；先做只读重叠提示 |
| 5 | G5 跨 binding handoff | 3 | 3 | 1.5 | 6.0 | 频率低于日常进度，但换 Coordinator 时体验断裂 |
| 6 | G6 cold start | 3 | 4 | 3 | 4.0 | 7.4s→≤2s 有明确目标，但启动链回归风险高 |
| 7 | G7 共享领取队列 | 5 | 4 | 5 | 4.0 | 杠杆最高之一，但会改变“谁能启动工作”，需 owner 决定 |

### G1 负责人绑定（排名 1）

**现状（引用）**
- `delegate_project_work` 的 `board_task_keys` 是 optional；契约原文 “Optional explicit board coverage … Omit for unknown coverage”（`contracts/project_dispatch_v1.schema.json:2180`）。
- 实测：`project.dispatch.documents.v2` 共 2212 份，**0 份** `request.boardTaskKeys` 非空；当前 8 个看板 190 条任务，133 条 completed，**0 条**能按 board key 关联到 assignment。
- 看板 `active_dispatch` 只有在模型主动写 blocker 时才校验；不写就没有 owner 链接（`coordinator_progress.py:143-177`、`:485-528`）。

**目标行为**
- 从看板发起的 delegation 必须带一个**显式**的 board task key（来自 `update_task_progress(read={}).taskKeys`，不是 title 匹配）；`delegate_project_work` 的返回/存储/看板 read 都携带该 key。
- 看板每个任务显示 owner assignment/conversation/phase；没有 link 的显示 `unassigned`，不推断。
- 继续沿用现有 `workEvidence` 的 latest/older subset；不新建 registry。

**用户可见后果**
- 今天 owner 看到“任务”，但不知道“谁在做”；Coordinator 可能重复派工；completed 无法回溯到 Worker/delivery。
- 目标：每个 active task 一眼看到负责人和最后证据；completed 能点回 Worker conversation/delivery。

**可证伪度量**
- 新 delegation 中 `boardTaskKeys` 非空的比例：**0/2212 → ≥90%**（按新增 dispatch 文档计，不追改历史）。
- completed 行有关联 assignment 的比例：**0/133 → ≥90%**（新完成的行；旧行标 legacy）。
- 度量命令：`SELECT count(*) FROM storage_records WHERE namespace='project.dispatch.documents.v2' AND value_json LIKE '%"boardTaskKeys":["%'`，以及 §12.2 的 board join。

**为什么排第一**
- 直接命中 owner 的“负责人机制”；复用已有字段、已有 live status、已有 workEvidence；回归风险低（可选字段变必填只影响新调用，且可先在投影层提示）。
- 不做 title 匹配：`docs/PROJECT_COORDINATION.md:274-323` 已明确“title heuristics invent evidence”；0/2212 说明需要显式 key，不是猜。

### G2 进展证据（排名 2）

**现状（引用）**
- 看板 `progress` 是自由文本；`task_is_idle` 只对 `pending` 生效（`coordinator_progress.py:179-196`）。
- 27 条 in_progress：16 `active_dispatch`、5 `next_action`、1 `needs_external_resource`、5 none；3 条 `next_action` >11.9h，1 条 `needs_external_resource` >11.9h。
- `workEvidence` 只覆盖 latest request + one newest page，`coverage=unknown`（`docs/PROJECT_COORDINATION.md:2462-2574`）。

**目标行为**
- 看板 read 为每条任务投影一个 bounded `progressEvidence`：`phase`（queued/running/waiting/stalled/ended/delivered/held/ready_to_dispatch）、`lastEvidenceAt`、`rounds`、`toolCalls`、`wait{reason,until}`、`worker{assignmentId,conversationId}`、`filesTouched` 数、`verification` 状态。
- 对 `in_progress` 且无 live assignment/无新证据超过 liveness 阈值的行，标 `ready_to_dispatch`/`stalled`，**不改 status**；对 `next_action` blocker 但没有 dispatch 的行同样标记。
- 复用 `assignment_execution_status`、`worker_summaries`、`provider_wait_snapshot`、`integration_radar.recorded_paths`、delivery view；不新建 store。

**用户可见后果**
- 今天 owner 看到“in progress 11 小时”但不知道是在跑、在等、还是没人做；只能打开 Worker conversation。
- 目标：看板一屏回答“谁在跑、最后证据多久前、在等什么、下一步”；不再把 `next_action` 当成“进行中”。

**可证伪度量**
- `in_progress` 且 >6h、无 live dispatch、只有 `next_action` 的行：**3/27 → 0 unflagged**（全部显示 `ready_to_dispatch`/`stalled`）。
- 有 live assignment 的 active 行中 `lastEvidenceAt` 非空比例：**0/27 → 100%**（投影字段，不是存储）。
- 度量：同一 SQL 快照 + `progressEvidence` 字段断言；另加一个 synthetic read 测试，断言 ended assignment 不会显示 running。

**为什么排第二**
- 依赖 G1 的 owner link（没有 assignment 就不知道 lastEvidenceAt 属于谁），但数据已经存在；只读投影，风险低。
- 直接命中“任务进展”与“错误诚实度”：把“模型说在进行”换成“证据说在做什么”。

### G3 完成证据（排名 3）

**现状（引用）**
- 看板头：board 是 model-authored summary，不是 evidence（`coordinator_progress.py:1-15`）。
- 133 条 completed，0 条 linked assignment；12 条 >24h；completed 不要求 blocker/evidence。
- `workEvidence` 有 phase/coverage，但 completed 行的可见性不依赖它。

**目标行为**
- 看板 read 为 completed 行投影 `completionEvidence`：`verified_delivered`（delivery receipt/checkpoint 匹配）、`reviewed`（review 记录）、`reported_only`（只有模型/Coordinator 说完成）、`no_assignment`（本来就没有 Worker，如纯研究/问答）。
- 新 completed 行要求 typed evidence：assignment + terminal delivery/review，或显式 `no_worker` reason（schema 增加一个可选/必填字段；旧行 legacy 可读）。
- UI 对 `reported_only` 明确显示“reported complete, unverified”，不把它折成“已完成”。

**用户可见后果**
- 今天 owner 看到“已完成”时，可能是 delivered、reviewed、held、failed、或只是 Coordinator 的一句话；无法从看板区分。
- 目标：completed 不再是一个模糊词；owner 能点开证据链；held/failed 不会被伪装成完成。

**可证伪度量**
- 新 completed 行带 evidence 的比例：**0/133 → ≥90%**（新行；旧行标 legacy）。
- completed 行中 linked assignment 的 terminal phase 为 ended/failed/held 却显示 verified 的数量：**0 → 0**（回归断言）。
- 度量：§12.2 的 board join + delivery phase；加 synthetic 测试：completed + held delivery 必须显示 `reported_only`/`held`，不能 verified。

**为什么排第三**
- 影响信任，但它是 G1 的下游；先有 owner link 才能有 completion evidence。投影层可以先做（所有旧行标 `reported_only`），schema 强制可以后置。
- 风险最低：不改状态、不改权限、不改 delivery；只改 read/UI 与一个新字段。

### G4 路径所有权（排名 4）

**现状**：411/2224 份 dispatch 文档有 `request.profile.writePaths`，但**全部是 `['.']`**（whole-project），0 份有 path/glob 级范围；`integration_radar` 记录成功写过的路径，只给 notify-only 建议，不等待/不拒绝（`integration_radar.py:1-25`）；派工时没有 path claim；两个 Worker 可并行写同一路径，冲突在 delivery 才暴露。

**目标行为**：派工时从 brief/profile/已有 radar 记录生成“预计写路径”，在看板显示重叠；可选 advisory claim（只读提示，不是锁）。不做全局 path lock，不改授权。

**用户可见后果**：今天 owner 可能同时派两个 Worker 改同一文件，直到 delivery conflict 才发现；目标是在派工前看到“这两个 Worker 会碰同一路径”。

**可证伪度量**：非 `.` 的 path/glob 级 scope 的 delegation：**0/411 → ≥90%**（新 project delegation；按新 dispatch 文档计）；带重叠路径的 delegation 中，delivery conflict 率从 baseline（需先测）降到 ≤50%。baseline 未测，标“待测”，不编数字。

**为什么排第四**：冲突成本高，但预分配容易滑向“第二套权限”；先做只读重叠提示，风险中等。

### G5 跨 binding handoff（排名 5）

**现状**：board head 属于当前 binding；replaced binding starts without a board（`coordinator_progress.py:3-5`）。旧 Worker 的 grant 由 dispatch recovery 管，但新 Coordinator 看不到旧看板的开放任务。

**目标行为**：binding 替换时生成一个只读 handoff digest：开放 board tasks、linked assignments、last evidence、due commitments；新 Coordinator 可以读，但不继承旧 grant/authority；要继续工作必须重新 delegation/授权。

**用户可见后果**：换 Coordinator 后 owner 的进度视图断裂，新 lead 从零开始，容易重复劳动。

**可证伪度量**：binding 替换后旧 board 的开放任务在新 handoff 中可见比例 **0 → 100%**；新 Coordinator 首次 continuation 中重复派工数（按 assignment/title/路径）从 baseline 降到 0。baseline 未测，标“待测”。

**为什么排第五**：频率低于日常进度，但一旦发生体验断裂；只读 digest 风险低。

### G6 cold start（排名 6）

**现状**：`serverctl start` 到两个 host ready 7.4s（6.5–8.8s）；suite execution host 7.3–8.1s；目标 ≤2s；剩余是 `import server` + pinning（`docs/HARNESS_PERFORMANCE.md:1628-1637`、`:1918-1929`）。单 session steady `noop` 45.8ms vs codex 38.3ms（`:1422-1430`）。20-session 已达标（`:381-386`）。

**目标行为**：启动链减少 import/pin 的重复 pass；不引入硬件探针/容量上限；保持 byte identity。

**用户可见后果**：重启/更新后 owner 等 7–8s 才能用；并发 Worker 的场景已经不再是瓶颈。

**可证伪度量**：cold start 7.4s → ≤2s；单 session `noop` 45.8ms → ≤38.3ms（codex）。测量用 `docs/HARNESS_PERFORMANCE.md` 的现有 harness，前后同机同轮。

**为什么排第六**：目标明确、杠杆高，但启动链回归风险高（import/pin/asset validation），且不影响 owner 对“谁在做什么”的判断；不应排在前三。

### G7 共享领取队列（排名 7，需 owner 决定）

**现状**：没有“Worker 从看板领取下一个未阻塞任务”的命令；`boardTaskKeys` 只是 coverage，不是 claim；派工由 Coordinator 驱动。

**目标行为（若 owner 要做）**：`claim_project_task` 复用现有 dispatch grant/binding/workspace，不新建 scheduler；board 只作为 read model；claim 需要显式 owner 授权与 file/network 边界。**这会改变“谁能启动工作”，属于权限/默认语义，需 owner 决定。**

**用户可见后果**：今天 Coordinator 必须逐项派工；空闲 Worker 不会自己接活；看板 backlog 可能长时间不动。

**可证伪度量**：ready→start 时间；每 10 个 ready task 中无需 lead message 就启动的数量；Worker 空闲率。baseline 需先测。

**为什么排第七**：杠杆最高之一，但回归/权限风险最高；在 G1/G2 让 owner 能看见谁在做什么之前，加 claim 只会放大混乱。

## 8. 不可移植项（与对照表同等重要）

> 这些机制在他们的前置条件下成立；ToFu 没有那个前置条件。照搬会得到“看起来像第一名”的第二套状态机。

1. **Temporal 的 Event History / durable execution**
   - 前置：Temporal Service（中心化集群）、deterministic workflow code、Worker 池、Retention Period。
   - 为什么不能照搬：ToFu 是本地优先、单用户优先，没有中心 workflow service；引入它会产生第二个 scheduler/authority，违反“不得为已有 owner 的机制再造第二套实现”。ToFu 已有 Turn/Attempt/delivery 的 durable store 与 restart recovery。
   - 可移植的只是原则：已完成步骤不重跑、失败按 typed policy 重试、heartbeat/timeout 拥有等待；这些已分别落在 `docs/RUN_CONTINUITY.md` 与 `lib/project_dispatch`。

2. **Codex Cloud / GitHub Copilot coding agent 的托管沙箱**
   - 前置：托管的 VM/container fleet、GitHub 集成、云端任务服务、按账号计费。
   - 为什么不能照搬：ToFu 的 Worker 跑在 owner 的机器/本地 worktree；没有“电脑睡了任务还在跑”的云执行面。Copilot 的 59 分钟硬上限是平台约束，不是可复制机制；ToFu 的 “hardware never limits work” 明确拒绝这类 ceiling。
   - 可移植：每任务隔离环境（ToFu 用 worktree）、终端/测试输出引用（ToFu 有 tool results/turn trace）、实时进度（ToFu 有 SSE）。

3. **Claude Code agent teams 的 shared task list + self-claim + file locking**
   - 前置：一个 CLI 进程内的多 session/teammate、本地 task store、文件锁；文件所有权只是建议，不是强制。
   - 为什么不能照搬：ToFu 的 board 是 owner-scoped、model-authored、不是 dispatch authority；让 Worker 自 claim 会绕过 grant/binding authorization，或者需要把 board 变成第二套任务状态机。后者是权限/默认语义，需 owner 决定（G7）。
   - 可移植：依赖阻塞的**显示**、claim 的**审计**、ready→start 的度量；实现必须复用 `project_dispatch`。

4. **LangGraph 的 checkpointer / thread 状态**
   - 前置：graph runtime + `thread_id` + checkpointer 表；状态是 graph state。
   - 为什么不能照搬：ToFu 的权威状态在 Turn/Attempt/delivery，不在 graph；再加一个 checkpointer 会复制状态并制造双写。ToFu 已有 `docs/RUN_CONTINUITY.md` 的 checkpoint/resume。
   - 可移植：pending-write 语义（同 batch 成功节点不重跑）和 time-travel **读模型**，可以投影到现有 Attempt/Turn 记录上，而不是新建 checkpointer。

5. **Claude Code `/rewind` 的 code+conversation 快照**
   - 前置：CLI 独占文件快照、单 session 文件改动、最近 100 个 checkpoint。
   - 为什么不能照搬：ToFu 的 shared checkout 有并发 writer；整树 rewind 会覆盖别人的未提交工作。ToFu 已有 per-file journal/undo/redo 和 snapshot rewind，并明确“no whole-round rollback promise”（`docs/PROJECT_FILE_UNDO.md:116`）。
   - 可移植：用户可见的“这一轮改了什么/回到这里”的读模型；真正的整轮回退需要 workspace 隔离和 owner 决策。

6. **Codex sandbox modes / Claude Code permission modes 的默认值**
   - 前置：单机 CLI 的 OS sandbox（Seatbelt/bwrap）、用户可编辑的 allow/ask/deny settings。
   - 为什么不能照搬：ToFu 是 server + resident execution host + 多 Worker；权限默认值是 owner 的决定，不能由 agent 改。照搬 mode 名称而不具备同样的 OS 边界，会制造“看起来有 sandbox”的假象。
   - 可移植：技术边界与 approval 分离、每条规则的来源可解释、default deny；ToFu 已有（`scope.py:437-438`、`TOOL_EXECUTION_POLICY.md:777-806`），缺的是用户可编辑的规则视图（需 owner 决定）。

7. **Devin 的 VM-per-session + browser profile 持久化**
   - 前置：托管 VM、持久 browser profile、组织 blueprint。
   - 为什么不能照搬：ToFu 的 browser 依赖 owner 的浏览器扩展/本机；复制 cookie/profile 会带来凭据与隐私边界问题，且 ToFu 的 workspace 不是 VM。
   - 可移植：pause-before-takeover、side chat 只读、统一 Progress 视图；这些是交互语义，不需要 VM。

8. **中心化 lease manager / 全局 path lock**
   - 前置：中心调度器、租约存储、时钟同步、失败检测。
   - 为什么不能照搬：ToFu 的“所有权”是 grant/binding/workspace，不是 lease；加 lease 会产生第二套失效/续租/抢占语义，并与 `workspace_lease` 的“cooperative checkout/file exclusion, not authorization”冲突。
   - 可移植：从现有证据派生“lease-like”显示（最后心跳、等待 deadline），不新增锁。

## 9. 前三个增量

> 实现由另外的 Worker 做；本节只给起点、度量和验收。每件都先做**只读投影/显式字段**，再考虑强制。

### 增量 1：把负责人落到看板（G1）

**动作**
- `delegate_project_work` 增加/使用显式 `board_task_key`（来自 `update_task_progress(read={}).taskKeys`），写入 `request.boardTaskKeys`；返回和 `workEvidence` 都带 assignment/conversation/phase。
- 看板 read 对每个任务显示 `worker`（assignmentId/conversationId/phase）或 `unassigned`；不做 title 匹配。
- 兼容：没有 key 的旧 delegation 保持 `coverage=unknown`；新 delegation 若从看板发起而没 key，工具结果给出明确提示（不静默）。

**推动的度量**
- `boardTaskKeys` 非空：0/2212 → ≥90% 新 delegation。
- completed 行 linked assignment：0/133 → ≥90% 新完成行。

**为什么排最前**
- 直接命中 owner 的“负责人机制”；字段/契约/live status/workEvidence 都已存在；不改权限、不改调度、不新建 store。回归风险最低，且它是 G2/G3 的前置。

**验收**
- 一个 synthetic delegation 带 key：存储的 `request.boardTaskKeys` 含该 key；看板 read 的 `workEvidence` 对该 task 返回 assignment/conversation/phase。
- 不带 key：`coverage=unknown`，不按 title 猜。
- 一个已结束 assignment：phase=ended，不显示 running。
- 不改变 grant/binding/revocation 的任何语义。

### 增量 2：把进展变成证据（G2）

**动作**
- 看板 read 增加 bounded `progressEvidence`：phase、lastEvidenceAt、rounds、toolCalls、wait{reason,until}、worker、filesTouched、verification。
- 数据源：`assignment_execution_status`、Attempt/Turn metadata、delivery view、`provider_wait_snapshot`、`integration_radar.recorded_paths`；一次 page，不扫全历史。
- `in_progress` 且无 live assignment/无新证据超过 liveness 阈值 → 标 `ready_to_dispatch`/`stalled`；不改 status、不自动 cancel。

**推动的度量**
- 3/27 stale `next_action` in_progress → 0 unflagged。
- active 行 `lastEvidenceAt` 非空：0/27 → 100%。
- 可选：owner 为回答“现在在做什么”而打开 Worker conversation 的次数（需前端埋点；baseline 未测）。

**为什么排第二**
- 依赖 G1 的 owner link，但数据已在；只读投影，风险低。它把“任务进展”从模型自述变成证据，直接命中 owner 的第二个重点。

**验收**
- 一个 running assignment：`phase=running`、`lastEvidenceAt` 近、rounds/toolCalls 与 TurnTrace 一致。
- 一个 ended assignment：`phase=ended`，不显示 running；一个 provider wait：`wait.reason=quota`、`wait.until` 与 marker 一致。
- 一个 `in_progress` + `next_action` + 无 assignment：`ready_to_dispatch`，status 仍是 in_progress（不篡改）。
- read 成本 bounded：一个 page + 现有 point reads；不新增全量扫描。

### 增量 3：完成要有证据（G3）

**动作**
- 看板 read 对 completed 行投影 `completionEvidence`：`verified_delivered`/`reviewed`/`reported_only`/`no_assignment`。
- UI 对 `reported_only` 显示“reported complete, unverified”，并给出 Worker/delivery 链接（若有）。
- 新 completed 行要求 typed evidence（assignment terminal delivery/review，或显式 `no_worker` reason）；旧行 legacy 可读。

**推动的度量**
- 新 completed 行带 evidence：0/133 → ≥90%。
- completed 行 linked assignment 的 terminal phase 为 failed/held 却 verified：0 → 0（回归断言）。

**为什么排第三**
- 影响信任，但它是 G1 的下游；先有 owner link 才能有 completion evidence。先做只读标注（所有旧行 `reported_only`）风险最低；强制字段可以后置。

**验收**
- completed + delivered assignment → `verified_delivered`；completed + held delivery → `reported_only`/`held`，不能 verified。
- completed + no assignment + `no_worker` reason → `no_assignment`（合法，如纯研究）。
- 旧 board 读取不失败；新 board 写入缺 evidence 时给出 typed refusal 或明确 `reported_only`（按 owner 决定）。

## 10. 已修复 / 需持续验证

### 10.1 上游额度等待被 reaper 误杀（已修复，日志可证）

**事故证据**
- 2026-11-26 16:27:36–17:08:47，`[Manager] reap_stuck_running_tasks force-failed` 与 `_abort_reason=stuck_no_progress` 涉及 **29 个唯一任务**。**93 条匹配日志行**全部是 `REAPED task reached finalize`：29 个 burst 任务在 `app.log`、`error.log`、`incident.jsonl` 各一份（87 行），另有 6 条更早的 finalize 行；可用日志全窗口为 **35 个唯一任务**，最早 2026-11-24 20:01:49。
- 例：`app.log.2026-11-26.00004:22591`（Task `b902bcea…`，`no event/dispatch progress for 1833s (had_output=True)`）；同 task 的 `TurnTraceSummary` 显示 `waitMs=1873884`、`retryWaitMs=1868101`（`:22593`）——它在 provider retry wait 里，不是 wedged。
- 同一 rotated file 中 15 条 TurnTrace 的 `retryWaitMs≥1800s`；这说明该 burst 不是单个任务。

**修复**
- `2ea88251`（2026-11-26 17:51:36 +0800）`fix(tasks): make a provider quota wait a first-class, resumable state`。
- `5fa658e0`（2026-11-26 19:40:09 +0800）`fix(tasks): bind provider waits to the invocation, not just the chat stream`。

**修复后证据**
- 17:51 之后 `stuck_no_progress` 计数 **0**（到 01:36 local，约 7.7h 窗口）。
- 可用日志中 `waitingQuotaReset`/subscription quota phase 日志 **339** 条；说明等待被显示，而不是被杀（不是 7.7h 窗口内的唯一计数）。
- 结论：这是“修好了”，不是“提示得更好”。但 7.7h 不是 7 天，需继续观察；指标是“unexplained-silence terminations per 7 days”，目标 0，同时 fault-injection 的真实 wedge 仍必须被 finalize。

**残留**
- `provider_wait` 只为 provider-named hold 发布（`provider_wait.py:10-31`）。如果 provider 只给 429/5xx 而不给 reset signal，dispatcher 的 retry loop 仍要靠 `note_dispatch_wait`/heartbeat；本轮没有证据说它还误杀，但应把“generic retry wait”纳入同一个 explained-wait 测试矩阵，而不是再加超时/重试次数。

### 10.2 看板 `active_dispatch` 读伪造的 `execution.status`（已修复）

- `3115e7c5`（2026-11-25 11:30 +0800）`Fix task-board active dispatch status validation`；`c9ed13c7`（11:36）文档 + queued evidence。
- 当前 `_read_assignment` 调 `assignment_execution_status` 从 Attempt/Turn 派生 live status，不读存储 association 的伪 status（`coordinator_progress.py:485-496`、`lib/project_dispatch/continuation.py:453-466`）。
- 测试：`tests/project_mod/test_coordinator_progress.py::test_active_dispatch_uses_live_execution_status_from_the_stored_assignment`。
- 这不是“提示更好”，是“状态来源换了”。

### 10.3 Stale residue（已有正确机制，保持）

- `stale_residue.prove` 只认 `superseded`（blob 已在 branch 可达的 revision 提交）或 `discarded_delivery`（一个永远不能 publish 的 delivery 自己记录过该 blob，且路径是它自己改的）；否则拒绝（`lib/project_mod/stale_residue.py:36-79`、`:81-121`）。
- `discard` 对 staged 路径、删除已提交路径、非普通文件、证明期间 bytes 变化都拒绝（`:124-145`）。
- 已知限制：`discarded_delivery` 只看当前 project_root 的 workspace rows；另一个 project root 或 ad-hoc `refs/tofu/discarded/*` 的字节可能无法证明，landing 仍会被拒绝。这是“证明不足时拒绝”的设计，不是误放行；若要扩展 proof 范围，必须保持 proof-only，不能加 age/size/count 启发式。

## 11. 试过但不建议 / 需 owner 决定

| 方案 | 为什么不建议 | 状态 |
|---|---|---|
| 加一个中心 scheduler / claim queue | 会与 project_dispatch grant/binding 形成第二套任务状态机；改变“谁能启动工作” | **需 owner 决定**（G7 只给设计边界） |
| 改默认 allow/deny 或加 bypass 模式 | 权限默认值是 owner 的决定；agent 不得擅自改 | **需 owner 决定**；本文不推荐具体默认值 |
| 引入 Temporal/LangGraph 作为运行时 | 中心化服务/第二套 checkpoint store；违反单一 authority | 拒绝 |
| 用 title 匹配 board task ↔ assignment | 文档已明确 title heuristics invent evidence（`docs/PROJECT_COORDINATION.md:274-323`）；0/2212 说明要显式 key | 拒绝 |
| 调大 reaper 超时 / 加重试次数 | 把“等待”藏起来，不是修机制；违反 principle 5（no tuning knobs） | 拒绝 |
| 自动把 delivery receipt 写成 board completed | board 是 Coordinator 的判断，不是 delivery 的镜像；会掩盖 held/failed | 拒绝（G3 只做 evidence 标注） |
| 全局 path lock / 预分配授权 | 会把 advisory path ownership 变成第二套权限；与 workspace_lease 的“not authorization”冲突 | 拒绝；G4 只做只读重叠提示 |
| 整树 `/rewind` 覆盖 shared checkout | 会覆盖其他 writer 的未提交工作；ToFu 明确 no whole-round rollback | 拒绝；用 per-file undo + 隔离 checkout |
| 为“第一 harness”新增一堆阈值/开关 | 违反 design principle 5；优化应靠更少/更聪明的证据，而不是新 knob | 拒绝 |

## 12. 证据附录

### 12.1 关键命令与真实输出

```sh
# 1) 工作树只读状态（本报告只改 docs/evidence）
git status --short
# （输出为空；最终提交只含 docs/evidence/harness-benchmark-20261126/*）

# 2) 修复提交时间
git show -s --format='%ci %h %s' 2ea88251 5fa658e0 3115e7c5 c9ed13c7
# 2026-11-26 17:51:36 +0800 2ea88251 fix(tasks): make a provider quota wait a first-class, resumable state
# 2026-11-26 19:40:09 +0800 5fa658e0 fix(tasks): bind provider waits to the invocation, not just the chat stream
# 2026-11-25 11:30:11 +0800 3115e7c5 Fix task-board active dispatch status validation
# 2026-11-25 11:36:14 +0800 c9ed13c7 Document active dispatch validation and cover queued evidence

# 3) reaper 事故窗口（唯一任务数，不是日志行数）
# 93 条 stuck_no_progress 行；app.log/error.log 重复，29 个 burst 唯一任务
# 全窗口 35 个唯一任务；first=2026-11-24 20:01:49；last=2026-11-26 17:08:47

# 4) 修复后计数（0）
rg -a 'stuck_no_progress' logs/* | awk '$1" "$2 >= "2026-11-26 17:51:00"' | wc -l
# 0

# 5) 配额等待 phase 日志（339）
rg -a -c 'waitingQuotaReset|stream.phase.waitingQuotaReset|subscription quota' logs/app.log* | awk -F: '{s+=$2} END{print s+0}'
# 339
```

**看板/dispatch 实测**（read-only SQLite；完整脚本见 `measurements.json`）：

```python
# 2026-11-26T17:52Z, data/tofu.db mode=ro
# 8 boards, 190 tasks:
# completed=133, in_progress=27, pending=8, cancelled=22
# in_progress blockers: active_dispatch=16, next_action=5,
#   needs_external_resource=1, none=5
# in_progress >6h: 3 next_action + 1 needs_external_resource (11.9h)
# completed with linked assignment by boardTaskKeys: 0/133
# dispatch docs: 2212; with non-empty boardTaskKeys: 0
```

### 12.2 文件/行号索引

| 主张 | 证据 |
|---|---|
| 看板是 model-authored、one source、非 evidence | `lib/conversations/coordinator_progress.py:1-52` |
| typed blockers / check_blockers | `lib/conversations/coordinator_progress.py:143-177` |
| `task_is_idle` 只查 pending | `lib/conversations/coordinator_progress.py:179-196` |
| active_dispatch 从 Attempt/Turn 派生 live status | `lib/conversations/coordinator_progress.py:485-528`；`lib/project_dispatch/continuation.py:453-466` |
| replaced binding starts without board | `lib/conversations/coordinator_progress.py:3-5` |
| due commitment 规则 / wake | `lib/conversations/coordinator_commitments.py:14-38`、`:75-105` |
| liveness 双时钟 / 命令 ladder | `lib/tasks_pkg/liveness.py:54-71`、`:99-124`、`:126-154` |
| explained wait 类别 | `lib/tasks_pkg/explained_wait.py:1-50`、`:75-135` |
| provider wait 一等状态 | `lib/tasks_pkg/provider_wait.py:1-31`、`:102-143`、`:161-193` |
| reaper 执行 verdict | `lib/tasks_pkg/manager/_maintenance.py:354-470` |
| grant live validation | `lib/project_dispatch/repository.py:1428-1449` |
| immutable execution association | `lib/project_dispatch/repository.py:1510-1545` |
| revoke | `lib/project_dispatch/repository.py:1637-1651` |
| cancel revokes + stops attempts | `lib/project_dispatch/service.py:721-735`、`:753-777` |
| workspace ownership | `lib/project_dispatch/admission.py:276-299`、`:473-484` |
| stale residue proofs | `lib/project_mod/stale_residue.py:36-79`、`:81-121`、`:124-145` |
| radar notify-only | `lib/project_mod/integration_radar.py:1-25` |
| default deny / approval delegate | `lib/project_dispatch/scope.py:437-438`；`docs/contracts/TOOL_EXECUTION_POLICY.md:458-475`、`:777-806` |
| typed error envelope | `lib/error_envelope/__init__.py:1-30`；`lib/error_envelope/_constants.py:19-57` |
| worker_lost retryable | `lib/error_envelope/_constants.py:374-386` |
| intent stall 读结构化拒绝 | `lib/tasks_pkg/stream_handler/_intent_stall.py:239-256` |
| restart-paused resume | `docs/RUN_CONTINUITY.md:32-239` |
| interrupted tool round / swarm | `docs/RUN_CONTINUITY.md:1358-1425`、`:1428-1485` |
| no whole-round rollback | `docs/PROJECT_FILE_UNDO.md:116` |
| delegation returns at once | `docs/PROJECT_COORDINATION.md:6573-6650` |
| poll phases / waits | `docs/PROJECT_COORDINATION.md:721-790` |
| workEvidence coverage unknown | `docs/PROJECT_COORDINATION.md:2462-2574` |
| typed blockers docs | `docs/PROJECT_COORDINATION.md:2662-2737` |
| board coverage contract | `contracts/project_dispatch_v1.schema.json:2180` |
| SSE heartbeat/replay | `frontend/src/api/conversation-sync.generated.ts:23-28` |
| frontend failure rules | `docs/FRONTEND_ARCHITECTURE.md:2097-2113` |
| warm TTFR/settle/prefix | `docs/HARNESS_PERFORMANCE.md:76-110` |
| 20-session after shards | `docs/HARNESS_PERFORMANCE.md:381-386` |
| steady noop vs codex | `docs/HARNESS_PERFORMANCE.md:1422-1430` |
| cold start after improvements | `docs/HARNESS_PERFORMANCE.md:1628-1637`、`:1918-1929` |
| M1–M7 baseline/targets | `docs/METRICS.md:98-116` |

### 12.3 外部来源

- Claude Code: [sub-agents](https://code.claude.com/docs/en/sub-agents), [agent teams](https://code.claude.com/docs/en/agent-teams), [checkpointing](https://code.claude.com/docs/en/checkpointing), [permissions](https://code.claude.com/docs/en/permissions), [agent view](https://code.claude.com/docs/en/agent-view), [sessions](https://code.claude.com/docs/en/sessions)
- Codex: [Unrolling the Codex agent loop](https://openai.com/index/unrolling-the-codex-agent-loop/), [Running Codex safely](https://openai.com/index/running-codex-safely/), [Introducing Codex](https://openai.com/index/introducing-codex/), [openai/codex](https://github.com/openai/codex)
- Devin: [docs](https://docs.devin.ai/), [session tools](https://docs.devin.ai/work-with-devin/devin-session-tools), [when to use](https://docs.devin.ai/essential-guidelines/when-to-use-devin)
- GitHub Copilot: [About coding agent](https://docs.github.com/en/copilot/concepts/agents/coding-agent/about-coding-agent)
- LangGraph: [persistence](https://docs.langchain.com/oss/python/langgraph/persistence), [checkpointers](https://docs.langchain.com/oss/python/langgraph/checkpointers)
- OpenAI Agents SDK: [tracing](https://openai.github.io/openai-agents-python/tracing/), [handoffs](https://openai.github.io/openai-agents-python/handoffs/)
- Microsoft Agent Framework: [overview](https://learn.microsoft.com/en-us/agent-framework/overview/agent-framework-overview)
- Temporal: [durable execution](https://docs.temporal.io/encyclopedia/durable-execution)

### 12.4 未核实 / 边界

- Codex CLI 的 `resume`/`fork`、approval 具体命令：官方 CLI 文档在本次环境被 SSRF/403 拦截；未作为论据。
- Devin 的 session sleep/resume、machine snapshot、超出 browser profile 的持久化：docs 页面未给出；未作为论据。
- GitHub Copilot coding agent 的精确 progress 状态/通知时序：docs 页面未给出；只使用“session logs/可恢复/59 分钟”这些明确语句。
- Claude Code agent teams 的文件所有权是否在“建议”之外强制执行：docs 只说 recommend different files；未声称有强制。
- ToFu 的 M1–M7 最新值：本文引用 2026-11-06..13 的 standing baseline；没有重跑 7 天采集（会读 1.46GB/约 26 分钟）。当前 board 数字是 17:52Z 快照，不是 7 天统计；dispatch 文档在测量期间从 2212 增到 2224（live 增长），分母是各自快照。
- 修复后的 reaper 观察窗口约 7.7h，不是 7 天；7 天率仍需观察。
- `boardTaskKeys` 为 0 的原因：可能是模型从未传该可选参数，也可能 DB 中 2212 份文档早于该功能；无论哪种，当前状态下 owner 看不到 link，G1 的目标不变。
- 路径重叠的 delivery conflict baseline 未测；G4 的冲突率目标标“待测”，没有编数字。
- 用户“打开 Worker conversation 次数”的前端埋点 baseline 未测；G2 的该指标标“可选/待测”。

## 13. 验收对照（1–6）

1. **真实领先对象 + 可核对来源**：§2 表；每个对象有官方文档/官方博客/公开源码；§2 明确反稻草人声明。
2. **基准对照表（三列，覆盖 7 轴）**：§3.1–§3.7；每轴“他们怎么做 / ToFu 今天怎么做（file:line）/ 差距”。
3. **排序差距台账（现状/目标/用户后果/可证伪度量）**：§7 G1–G7；评分公式与排序理由；每条有引用、目标、用户后果、度量。
4. **不可移植项**：§8，8 项；每项写前置条件、为什么不能照搬、可移植的原则。
5. **前三个增量 + 推动的度量 + 为什么最前**：§9；G1/G2/G3 各自的动作、度量、理由、验收。
6. **只读研究 + 写文档，不改产品代码**：本文件与 `measurements.json` 是唯一变更；没有改 `lib/`、`frontend/`、`contracts/`；没有改权限默认值。最终提交见 Git 记录。
