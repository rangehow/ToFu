# Paper 批量进度独立审计摘要

## 结论

**固定 checkpoint `2eff33f68c574b0650fb2e927eb0e290b09836c4` 未通过完整验收。** 在合成环境中，两条 Paper 路径的 101 项进度能够逐项经过真实 producer、fake push、实际前端订阅、reducer 和 retained renderer/jsdom；但终态迟到事件、后处理身份缺失及敏感标题的三个边界不满足要求。

本报告仅保留脱敏结论、源码位置、测试计数和限制，不含可执行测试脚本、原始事件或真实用户数据。以下动态结论只属于固定的 `2eff`，不是对当前 canonical 或线上部署的验证。

## 按验收项逐条核对

### 1. 生产合同和真实 UI 路径：未完全满足

- **已验证的正例：**report 和 recommend 各自以真实 Paper executor 和 `TaskRuntime` 产生合成帧，通过 fake push 捕获，再逐帧交给对应的实际前端订阅、Paper reducer 和 retained renderer。两条路径各有 101 个 progress 帧；每项都在状态和 jsdom 中更新。合成的未成功项以“至少未成功”显示。
- **已验证的后处理正例：**真实 insight hook 产生带 `insight:true` 的工具事件。主报告完成后，在仍有活动 worker 的合成生命周期中，实际订阅继续接收这些帧；主报告和 insight 使用相同 round 时，具有完整身份的帧能正确配对。模型生成本身由合成替身替代，主报告终态帧也是合成的，不能作为完整服务端任务或真实网络传输测试。
- **未满足——普通迟到 start：**主报告完成且后处理观察仍活跃时，普通迟到 `tool_start` 仍被创建为 `searching` 行，jsdom 中可见 spinner。`frontend/src/features/paper/report-events.ts:288-305` 的 start 分支没有终态来源 fence。单独阻挡迟到 progress 不足以阻挡这一假活动。
- **未满足——不完整身份：**在已存在 insight 工具行时，带 `insight:true` 而缺少 `toolCallId` 的 progress 可以凭唯一 round 匹配并推进该行；错误的非空 call ID 则被拒绝。`frontend/src/features/paper/batch-progress.ts:21-36,48-72` 当前允许以 call ID **或** round 匹配；这不能证明完整 occurrence 身份的精确匹配。producer 也允许空 ID，见 `lib/paper/tools.py:1414,1541`。需要明确的不完整身份处理及稳定的生产者身份合同。

### 2. 异常、上下界和隐私：未完全满足

- **已覆盖：**合成后端测试覆盖 provider 失败、无匹配空结果、无效项、重复项、预先或中途停止、schema 拒绝、owner 替换和不同事件发布边界。前端 jsdom 测试覆盖普通 progress、拒绝、停止、旧批次和会话替换等路径；并未覆盖所有异常与两个 lane 的全部组合。
- **计数语义：**`batchItem` 标识原始 occurrence，`batchDone` 是完成序号，`batchTotal` 包含重复和无效项。`batchOk:false` 只表示该项未成功，可能是失败、无效或取消，不等于精确 provider 失败数；所测前端以带下界符号的“未成功”文案显示已观察数量。无 engine error 的 `no_matches` 可视为成功。见 `lib/paper/tools.py:985-1073` 和 `frontend/src/features/paper/batch-progress.ts:48-72`。
- **未满足——敏感标题：**将真实 producer 产生的合成批量 fetch 事件交给两条实际 UI 路径时，report 和 recommend 的可见标题都出现了合成的敏感标志。`lib/tasks_pkg/tool_display/_renderers.py:20-57,151-181` 保留完整批量查询或 URL；`lib/paper/tools.py:1429-1440,1548-1565` 将显示标题放入 start。progress 的安全 item 标签不等于整条工具行都已脱敏。
- **身份显示边界：**所测 UI 的可见文本没有显示合成 `toolCallId`；这不证明所有 HTML 属性或其他工具呈现面都不含 ID。事件协议内部仍携带原始 call ID 用于配对，不应声称 wire 已清除该字段。
- **缺口边界：**缺 start 的 progress 没有凭空创建工具行。另一合成缺口场景中，界面显示 producer 给出的完整分母计数，但没有指出此前 item 结果缺失。这个计数可以表示 producer 已结算相应 occurrence，**不能**证明全部成功、所有结果已观察或 replay 完整；本次不将它误称为精确成功数。
- **负控有效性：**在独立测试进程内模拟禁用 report progress 投影后，14 个前端断言失败；模拟移除 owner/carrier 校验后，report 和 research 的旧 owner 隔离断言均失败。这些负控作用于真实路径，而非只测试 formatter；没有修改被测源码。

### 3. 环境与限制：部分满足

测试使用空环境启动、私有 scratch、Python 和 Node 预导入文件 guard，以及可由后代进程继承的内核网络限制。合成 canary 证实 Python 和 Node 的外部内容访问被 guard 阻止，Python 网络 socket 与 Node 子进程网络连接被内核拒绝。没有发起真实外网请求或故意读取真实配置、真实会话、用户文本或运行日志。

文件 guard 不是对所有原生依赖的内核级文件系统沙箱，不能绝对证明每个原生进程没有读取任何外部文件。环境无法创建所请求的网络命名空间，故不声称使用了它；fake 搜索的 vertical 能力元数据因 guard 限制回退为空，未覆盖真实 vertical capability。结果来自 **jsdom，非真实浏览器**；fake push 和内存 replay 不等同于线上 WebSocket、轮询、服务进程或部署状态。

有界内存 replay 可截断或清空旧帧；前端最高已见 seq 门控可能在 push 乱序后拒绝较低序号，即使其随后出现在 replay。见 `frontend/src/features/paper/push-transport.ts:62-74,83-116` 和 `lib/agent_core/task_runtime.py:825-855,923-972,1439-1512`。本审计没有修复这些传输限制，也没有实测线上时序。

## 结果与退出码

| 检查 | 实际结果 | 解释 |
|---|---:|---|
| Paper 后端事件与隐私测试 | **exit 0；44 passed；0 skipped** | 使用合成 provider 和受控运行时。 |
| 既有前端 jsdom 路径测试 | **exit 0；1 passed；0 skipped** | 内含 34 个检查。其 post-done 部分直接调用保存的回调，不能单凭绿灯证明订阅仍活跃；独立后处理正例使用当前订阅表。 |
| 两个真实 producer 的 101 项跨语言串联 | **exit 1；Node exit 0；40 PASS / 2 FAIL** | 逐项进度和下界检查通过；两个失败分别是 report/recommend 的合成敏感标题暴露。计数包含既有检查。 |
| 真实 insight hook 合成帧到 UI | **exit 0；Node exit 0；38 PASS / 0 FAIL** | 验证合成主报告完成后的活跃订阅、同 round 身份配对和 DOM 更新；计数包含既有检查。 |
| 迟到帧、身份缺失与隐私对抗 | **exit 1；Node exit 0；49 PASS / 3 FAIL** | 失败对应普通迟到 start、不完整 insight 身份以及敏感标题。测试补全了 jsdom reader 端口；仍有非浏览器环境的局部警告。 |
| owner/carrier 正反控 | **变异负控 exit 1；2 failed；0 skipped** | 两个预期断言确实检测到失效；未变异正例包含在 44 passed 中。 |
| 前端 progress 投影负控 | **驱动 exit 0；Node exit 0；20 PASS / 14 FAIL** | 驱动的 exit 0 表示成功检测到预期的负控失败，不是缺陷版本通过。 |

启动过程中还出现并如实保留了环境诊断结果：初始两次 pytest 启动各 **exit 1**，分别的合并运行有 **exit 3** 和 **exit 2**，另一次隔离导入探针 **exit 1**；原因依次为 guard 未放行本地测试依赖或 `/dev/null`、快照缺少必要顶层源码包。补齐固定提交内容并修正 guard 后，隔离导入和上述正式测试才运行。网络命名空间探针 **exit 1**；文件和网络 canary **exit 0**。两条并行工作进程因平台拒绝而失败，未产生可采信结果；上述结果均由本审计主进程取得。

## Canonical 与部署

审计中观察到 canonical `main` 从 `940babe947fe4c44d741027408f6de397a9e9405` 前进到 `519d39edab54e30b4e87bd9b56fc9c9377831c4d`，随后到 `484b2024cf5774fd0f8a5726348bf385226a2eb9`。在这三棵已观察的 main 树及 `2eff` 中，`lib/paper/tools.py` 的 Git blob 均为 `c00d13435362e274daf02464919cf5c3383e3156`；`519d` 到 `484b` 的本审计相关 Paper 和 TaskRuntime 源码路径未变。

固定 checkpoint 不是所观察 `main` 的祖先。canonical 当前前端与 checkpoint 不同：已观察的 canonical 树没有 checkpoint 的 Paper batch-progress helper，report reducer 静态上按 round 取首行，recommend 未处理该批量 progress；这些是源码对比，不是对 canonical 的动态通过结论。`519d` 的 TaskRuntime 终态发布增加了 carrier/owner 校验，但本次动态测试未覆盖该版本。共享分支持续变化的情况下，应重新核对目标版本；**源码已合并不代表服务已重启或线上已部署**。

报告只读审计固定快照，不含产品修复。为准备本脱敏版，干净 worktree 切换到最新已观察 canonical 时，Git 自动输出了一条提交摘要元数据；未打开任何真实会话历史或运行日志。原有较详细的合成审计 artifact 保留为历史记录，不作为本脱敏报告的发布候选。
