# 独立审计证据：digest delivery status（f1ae）

> 这是针对下列固定 Git 对象的一次独立审计记录，不是当前产品合同，也不证明部署或实际送达。本文整理此前同一审计的观察；本次保存证据时没有重跑动态测试。动态结果是当时的执行记录，不应被当作真实平台、真实数据或其他版本的测试结果。

## 1. 固定范围与结论

- 候选：`f1ae5f5de0d804088bf9d5443bf3e80b1854f401`。
- 对比基准：`a3ea5eb995ba884f8eb074de10a2419f61bacabe`，也是该候选的直接父提交。审计时该提交是 `main`；这不表示当前 `main` 仍指向它。
- 固定完整 patch 的 SHA-256：`7611f34e609ae6efc02fa76491275a7d76f6284ed4c8e964a1cafd10057663e2`。差异清单仅有 `docs/ROUTER.md`、`lib/router/proactive/digest.py` 和新增 `tests/router/test_digest_delivery_status.py`。
- 结论：状态文案总体上区分了 outbox 返回与实际送达；但不能判定公开异常语义完全兼容，也不能把显式注入的 store 视为后台投递的完整隔离。scheduler 成功/失败计数、`last_run`、换绑竞态和 `unknown` 重发问题均未修复。
- 证据类型：源码路径和行号下文均指候选提交，除明确标注的父版对照外。静态条件性分析、合成运行结果和真实平台未知分开陈述；不得用结果文字反向推断结构化的送达结果。

## 2. 审计发现与固定源码指针

### 2.1 公开异常行为发生变化

候选的 `lib/router/proactive/digest.py:261-266, 311-327` 分别捕获账户枚举和应用内 fallback 的异常并返回 `(False, ...)`。父版同文件 `:257, 272-285` 中，相应异常会向 `run_digest` 的直接调用者传播。合成父版/候选对照中，账户查询异常和报告发布异常分别表现为父版抛 `RuntimeError`、候选返回 `False`。

scheduler 外层在 `lib/scheduler/manager.py:992-1000` 原本也会捕获异常并返回失败；这不等于直接调用者的异常契约未改变。另据 `lib/conversations/coordinator_reports.py:138-147, 163-196` 的静态路径，应用内报告可能先追加 Turn，再在后续步骤抛错；“in-app fallback failed”表明调用失败，不能证明报告一定未提交。

### 2.2 注入 store 的读写与唤醒边界不同

候选 `lib/router/proactive/digest.py:257-276` 将显式注入的 client 包装为同一个 owner-scoped `ChannelStore`，用于账户读取和 outbox 入队；`lib/channels/store.py:49-73, 120-137` 显示 store 的 owner 前缀和 client 边界。父版账户读取使用注入 client，但 enqueue 未传该 store，因而使用默认 store。

这一修正可改变旧调用者看到的 bool 和 fallback 路径：在注入 authority 可用、默认 authority 不可用、Router 不可用的合成对照中，父版为 `False`，候选在注入侧入队后为 `True`。这并不是声称所有环境都会发生同样变化。

`lib/channels/outbox.py:94-104, 129-164, 327-330` 的注册和 `kick` 按 owner/channel 定位，不携带注入 store；默认 bot supervisor 和 session 的 store 路径见 `lib/channels/bots/supervisor.py:62-77`、`lib/channels/bots/session.py:268-281`。一个补充合成测试使用两个隔离的内存 authority 和注册的 fake 执行器：注入侧摘要保持 `queued`，wake 则触发执行器消费其另一合成 store 中已有的条目。该结果不证明真实环境必然发送，也不证明注入摘要写回默认 store；它证明仅靠注入 client 不能保证 wake/消费也处于同一存储作用域。

### 2.3 状态、fallback 与实际目标

候选 `lib/router/proactive/digest.py:277-328` 报告每个返回 item 的状态，`sent` 显示为 `marked sent`，返回状态不证明收件人收到；`failed`、`discarded` 和部分 enqueue 异常的结果带 `FAILED`。`contracts/channels_v1.schema.json:145` 在该固定提交中的 outbox 状态枚举为 `draft`、`queued`、`sending`、`unknown`、`sent`、`failed`、`discarded`；`accepted` 不是单独的持久 outbox 状态。调用返回或 `queued`、`sending`、`unknown` 均不是送达证明。

对于非空摘要，没有合格 command chat 或所有 enqueue 调用抛错时会尝试应用内 fallback；只要有调用返回 item，即使 item 为 `draft`、`failed` 或 `discarded`，也不 fallback 且旧 bool 仍为 `True`。空摘要跳过也返回 `True`；账户枚举本身抛错时则直接返回 `False`，不尝试 fallback。入队可能在提交记录后因索引或 wake 抛错；合成测试验证了已提交的 outbox 项与成功的 fake fallback 可以并存。应用内 `publish` 的失败也不必然证明没有提交，见 2.1。

返回文本中的渠道标签不是收件人身份验证。实际目标来自账户记录中的 command chat；这些线程可以具有不同参与者，不能声称只会送给本人。现有 `draft` 通知路径还可能把草稿正文作为通知排队到 command chat（`lib/channels/outbox.py:327-330, 348-367`）；`draft` 不是“绝无其他自动出站副作用”的证明。

### 2.4 仍未解决的旧风险

1. **调度统计和水位。** 返回失败状态 item 或部分通道失败后 fallback 成功时，`run_digest` 仍可能返回 `True`；`lib/scheduler/manager.py:1323-1340` 将 bool 作为 success 记录。SQL owner `lib/storage_authority_sql/operations_pkg/_timers.py:681-701` 据此设置状态和递增 `fail_count`；`:704-746` 在 claim 时更新相应时间，结果记录也更新 `last_run`。摘要在 `lib/router/proactive/digest.py:205-223` 使用 `last_run` 构造窗口。因此 scheduler success/`fail_count` 仍可能与投递失败不一致，`last_run` 不是确认送达水位。此处是 SQL 路径静态分析，未验证实际运行的后端。
2. **换绑竞态。** 摘要先读取 command chat 再入队（`digest.py:237-243, 270-276`）；若其间换绑，旧线程在特定回复策略与权限条件下仍可能排队（`lib/channels/outbox.py:225-252, 281-297`）。这是条件性旧风险，不是声称已在真实平台发生。
3. **`unknown` 重发。** 新增测试只证明摘要再次读取已有 `unknown` item 时不主动 kick；独立 executor 在对账未找到消息时仍可能重新排队并发送（`lib/channels/outbox.py:709-755, 1647-1668`）。历史查询抛错和查询返回空结果不能视为同一证据。
4. **同日重试。** 摘要正文包含时间戳，而 key 按 owner、日期和 channel 构造；相同目标、同日且正文变化可能导致幂等冲突，换目标也不提供跨目标去重（`lib/router/proactive/digest.py:219-223, 273-275`；`lib/channels/outbox.py:320-326`）。没有据此声称重试语义被修复。

## 3. 此前的合成验证结果

以下为此前执行的结果，当前文档整理未重跑。候选摘要实现和新增测试从固定 Git 对象提取到 scratch；测试时直接相关 owner 文件与固定父提交未见工作区差异，候选与父版只有第 1 节所列三个文件变化。所有动态 sender 为 fake，内存 authority 使用合成身份；这些结果不验证真实平台。

| 执行 | 实际结果 | 解释 |
| --- | --- | --- |
| 父版/候选六场景合成对照 | exit **0**；6 场景通过，0 跳过 | 包括两种异常行为差异、空摘要、不可用 Router、fallback 和部分失败 |
| 新增测试首次收集 | exit **3**；未运行测试 | pytest 内部错误，guard 阻断了所需元数据；skip 未报告 |
| 修正 scratch pytest 配置后 | exit **2**；收集失败 | guard 阻断所需元数据；skip 未报告 |
| 进一步定位后 | exit **1**；20 项 setup error | guard 阻断 `tofu_db` 导入；没有通过项，skip 未报告 |
| 显式 fake 存储边界后 | exit **0**；**20 passed，0 skipped** | 固定候选新增合成测试；不接入真实 storage transport |
| 补充合成测试 | exit **0**；**3 passed，0 skipped** | 不同 authority 的 bool、fake executor wake/store 边界、提交后错误与 fake fallback 并存 |

新增测试覆盖七个 outbox 状态、空摘要、部分失败、幂等冲突、fake sender 和 fallback 等。覆盖仍有限：`failed` 的状态断言可能仅匹配结果前缀 `FAILED:`，未严格证明该渠道对应片段正确；多渠道测试也未逐一绑定标签与状态。已有 `unknown` 测试不等于执行器重发已修复。

## 4. 隔离、自检、拦截与未验证事项

此前本人执行的动态测试由 `env -i` 启动，并使用 `Python -S -B`；在导入 `site`、`lib` 和 pytest 前安装 Python guard。HOME、XDG、`TOFU_DATA_DIR`、项目路径和两份配置均指向私有 scratch，测试使用 `ChannelStore`、合成 `MemoryAuthority` 与 fake sender，真实 storage transport 用显式 stub 替代。guard 记录到两份合成配置被打开。

- 自检中，外部合成 canary 的 `open`/`stat`、IPv4 socket 创建、DNS 和 `subprocess.Popen` 均被拦截。
- 成功运行中还各有一次未归类的外部 `open`、`stat`、`listdir` 尝试被拦截；具体路径未保留，不能补写为已知或推断为某类用户数据。早期运行还拦截过 `/dev/urandom`、scratch 祖先目录元数据及 `tofu_db` 代码导入；上述真实 exit 已逐次列出。
- 该 guard 是 Python 级审计/包装，**不是 OS 沙箱**，不能证明原生代码或所有系统调用均受约束。Git 命令禁用了系统和全局 Git 配置，但没有系统调用级审计，不能证明它没有读取仓库内部 Git 配置元数据。
- 一个独立动态分支以 `invalid_prompt` 失败；平台报告该分支有 17 次工具调用，但没有返回可核验的执行结果。不能将其计入通过，也无法据此证明该分支全过程没有其他活动。完整验证需要受限、脱敏的执行证明或在 OS 强制隔离环境中重新审计。
- 定位期间曾对 router、scheduler、channels 目录做关键词检索；一个静态分支还检索了整份 `docs/ROUTER.md`，返回摘要段外少量匹配及一行 `AGENTS.md`。这是对原指定阅读范围的偏离；额外内容未被展开或用于判断。
- 此前本人没有有意读取真实应用摘要、账户、应用日志或应用配置作为证据，也没有有意执行真实发送；受失败分支和非 OS 沙箱限制，不能将此提升为整个委托过程的绝对证明。未读取历史派生 fixture 作为本人测试输入；失败分支的实际活动不可核验。真实发送、收件人收到、真实平台行为和当前部署状态均未知。

## 5. 固定对象读取方式

reviewer 应从本证据文件所属 checkpoint 读取本文，再用下列**固定对象**检查源码，不以工作树当前文件替代候选：

```text
f1ae5f5de0d804088bf9d5443bf3e80b1854f401:lib/router/proactive/digest.py
a3ea5eb995ba884f8eb074de10a2419f61bacabe:lib/router/proactive/digest.py
f1ae5f5de0d804088bf9d5443bf3e80b1854f401:docs/ROUTER.md
f1ae5f5de0d804088bf9d5443bf3e80b1854f401:tests/router/test_digest_delivery_status.py
```

第 2 节列出的 channels、scheduler、SQL 和报告 owner 指针同样以候选对象为准。本文不包含真实摘要、账户记录、凭据或原始应用日志。
