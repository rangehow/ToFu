# 独立审计：固定候选 a28afe127bfae8582b83ea88fa9c50225495ffeb

审计日期：2026-11-27。**结论：不通过，不建议把此固定树作为已验证完成的候选发布。** 本报告只检查已提交 Git 对象与合成数据，不依赖作者的私有推理。以下源码坐标均指 `a28afe127bfae8582b83ea88fa9c50225495ffeb` 中的文件，而非本检查点的生产树。

## 版本与范围

- 候选：`a28afe127bfae8582b83ea88fa9c50225495ffeb`，树 `f1222553626e8025f3ca0513153bfffd21d441db`。
- 原始审计完成时，共享 canonical 为 `032325d74a543bb2047a75e6e37ab4153f4e51c8`；第 1 轮复核修订开始时为 `1213bf507d1e7640faa80c34dcc1e9d9d80f559a`，随后前进至 `ed177b421982569e77d56d66dad260009fe965bc`、`a3ea5eb995ba884f8eb074de10a2419f61bacabe`；本轮最后核验为 `966fc81f61ae1c7ce7c50caadc9edefee506699f`。它与固定候选的共同祖先仍为 `164f69acdda5d5c0c62ae0094561ebc7410bed89`。原始审计起点是 `2445eecfaed02eb23e081938222d22b29eb0f054`。这些比较点均由 Git 对象核验；它们并不证明候选作者曾以哪个版本为基线。
- 共同祖先到候选的变更仅五项：`docs/CHANNELS.md`、`lib/channels/bots/session.py`、`lib/channels/bots/supervisor.py`、`lib/channels/outbox.py`、`tests/channels/test_bot_lifecycle_faults.py`。这说明**候选自己的补丁**落在频道实现、文档和测试内。
- `git diff --name-status 966fc81f a28afe12` 还包括 canonical 领先的七个 `audit/ca3bb2-*` 文件、八个 `audit/tofudb-sync-e2ec9ec/*` 文件和三个搜索审计文件被标为删除，travel 测试与 prehook 契约/测试被标为修改，以及 context、continuation、storage、paper 和 task 等非频道文件被标为修改或删除。因此**整个固定候选树相对于本次核验的 canonical 的直接差异并非仅限授权范围**。这些是不同分支进度造成的反向差异，不能归因于候选主动编辑这些文件，也不能忽略或将原候选树当成可直接替换 canonical 的树。

## 第 1 轮独立复核：审计材料本身的修订

1. 原 `session/probe.py` 的组合故障断言要求第二次 reconcile 一定返回 `stopping`，会把“补写成功、已持久化 `kicked` 且未启动 replacement”的正确结果误判为丢失。修订后的 oracle 分别验证：重试仍失败时保留相同 pending、按身份持有 session、返回 `stopping` 且无替代；重试成功时确实持久化终态和 detail、清除 pending、无替代，可返回 `kicked`，仅在确有尚未完成的 join 且仍持有旧对象时允许暂时返回 `stopping`。十一项纯内存自检覆盖成功、持续失败、错误返回值、pending/owner 丢失和替代反例；其 fake supervisor 不是候选或生产修复。随后的独立复核指出，仅创建但未接纳的替代对象不应判作已启动，registry 被换成未在 factory 记录中的对象也不能漏检；已改为核验 registry 对象身份、executor callback、启动中状态及 run/outbox 线程或 reservation。fake account 现在保存并校验当前状态的 detail，而非只依赖历史写入记录。原始日志按当时的测试保留，不把旧断言视作对所有实现的有效判定。固定候选重放实际仍是 `old_owned=False`、`second=started`、创建两个实例，且 watchdog 独立探针也有该轨迹。
2. 原 `session/run.sh` 无条件截断已留存的 `session/run.log`；修订后默认写 stdout/stderr，历史日志原样保留。复现若需另存，应使用 `mktemp` 建立一次性、唯一的目标文件；调用者显式重定向到现有文件仍由调用者负责。
3. 原 watchdog 只禁止英文 `send again`、`reconnect` 和 `nothing was sent` 三个子串，却输出 `unsafe_resend_hint=0`，该标签过宽。`Earlier attempts may exist; please retry now.` 不含三个子串，但仍提出重试。修订后的标签和证据只覆盖实际断言的范围；当前候选文案的审阅不证明任意语言或等义表述都安全。
4. 对修订版的附加独立静态核对发现，watchdog 用例 04 无条件断言 `_report` 未调用，却同时期待 `needs_login`；若终态被正确保留，候选会把它作为不健康状态并调用 `_report`。已按实际 `starting` 与 `needs_login` 状态分支，并新增两种合成状态的信号边界自检；该测试只确认 fake `_report` 的调用，不能证明实际告警持久化或唤醒。

## 主要发现

### F1 — 终态报告与 drain 并发时，内部停止可丢失终态

**合成复现，失败；旧缺陷是否新引入未动态比较。** 已从 fake poller 获得 `needs_login`，但 fake store 在条件求值前阻塞该报告；未改变 owner 或 binding，执行 drain，释放报告并 join 后，`status` 仍为 `starting`、`_unstored_terminal` 已清空；下一 hosting lifecycle 的同绑定 reconcile 返回 `started`。详见 [`watchdog/probe.py`](watchdog/probe.py) 用例 04 和 [`watchdog/replay-tmpdir.log`](watchdog/replay-tmpdir.log)。

原因线索：`lib/channels/bots/session.py:314-318` 的条件包含 `not _stop_requested`，`:320-338` 却把被条件拒绝、实际未写的 `_status` 调用当成成功，并清除 pending。这不等同于 owner 禁用或更换 binding。该测试没有进程崩溃；也没有证明真实平台发生了错误。建议区分内部 stop 与明确的 owner 新决策，在确认已提交或已不再适用之前保留终态证据。

### F2 — 终态写入失败叠加第二线程 start 失败，可丢失待补写状态

**两套独立合成探针复现，失败；候选新增的重试保证存在组合边界缺口。** 原 session 探针针对“补写成功”的反事实 oracle 过严，见上节；以下关于固定候选的具体 trace 有旧对象丢失且替代启动的独立观察，并非单凭那条过严断言。poller 的 `SessionEnded` 终态第一次写入抛错，`_unstored_terminal` 仍在；随后第二个 outbox 线程启动抛错。`supervisor.py:181-203` 的异常清理在旧线程已 join 时移除 session，却没有检查待补写终态。观察到首次 reconcile 为 `error`、旧对象仍有 pending 但已不被 registry 持有、下一次同 binding reconcile 为 `started`，创建第二个实例。见 [`session/run.log`](session/run.log) 的 `supervisor_partial_start` / FAIL，及 [`watchdog/replay-tmpdir.log`](watchdog/replay-tmpdir.log) 用例 08。

原基线终态写本就只是 best effort，未对该组合做基线动态对照；不把这个未覆盖的候选保证称作已证实的新引入缺陷。建议在移除已 join 的失败启动 session 前检查其终态持久化义务，并测试内部 stop 条件拒写与真正提交的区别。

### F3 — 新增终态补写在全局 supervisor 锁下等待存储

**合成复现的新阻塞点；不是已证实生产死锁。** `supervisor.py:105,128-130` 在全局 `_LOCK` 内调用 `retry_unstored_terminal`；后者经 `session.py:314-336` 进入 `ChannelStore.set_status` 的读取/CAS 存储 I/O。全局锁和其他存储访问本来就存在；以核验的共同祖先和 `966fc81f` canonical 比较（两者的 `lib/channels`、`docs/CHANNELS.md`、`tests/channels` 无差异），候选 diff 新增了这条补写调用路径；这不是对作者实际开发基线的推断。当 fake store 的补写被门闩卡住时，锁的非阻塞获取失败，另一 owner 的 `reconcile_owner` 和 `stop_bot_sessions` 在 250ms 观察窗内没有结束；放行后均结束。见 [`retry_global_lock.log`](retry_global_lock.log) 和 [`watchdog/replay-tmpdir.log`](watchdog/replay-tmpdir.log) 用例 03。`stop_timeout` 不能约束先取得 `_LOCK` 的等待；`begin_stopping_bot_sessions` 本身无该锁，仍可先发停止请求。建议将耗时补写移出全局锁，重入锁后按 session 对象身份及 account 条件验证，避免替换/注销错误对象。未证明存储实现中存在必然的锁环。

### F4 — 不能泛称所有 unknown 会一直保留；存在既有 Watchdog 窗口

- **bridge unknown**：独立 reader 合成进程的 local registry 为空，resident seam 明确注入不可询问，`bridge_state` 保持 `unknown`，`channel_health` 在旧 synthetic `connected` 下仍 `can_send=False`、拒绝码 `channel_bridge_unverified`。两个进程是先后独立运行，并未实现或验证真实 resident IPC。见 [`unknown-host.log`](unknown-host.log)、[`unknown-reader.log`](unknown-reader.log)。静态检查当前候选 `outbox.py:208-221` 的这两条英文拒绝文案：它们说明本次未创建/提交，并提醒同一 idempotency key 的先前结果可能存在，文本未要求用户重发；这不是对其他措辞或所有语言的语义保证。
- **outbox item unknown**：合成存储先写 unknown 再上报，历史读取失败时保持 unknown；但若纯文本历史读取成功且无匹配，既有 `outbox.py:708-755,1656-1667` 会将其重新排队并再次提交；bot sender 的 `history_since` 返回空列表（`session.py:106-107`）。watchdog 探针实际观察到下一次 synthetic fake send 后 `sent/acceptance_unverified`（用例 05）。因此如果“unknown 必须保留”要求对不确定的纯文本持续不自动重发，**该项不满足**；这不是本候选新改出的逻辑，也不是实际重复投递的证据。带附件/`trackPartSubmission` 的路径不同，不作一概而论。
- `lib/router/watchdog/snapshot.py:218-226` 先读 durable account 再读 bridge，`:183-186` 组合旧 `connected` 与 `running` 判 `can_send`。静态交错上，进程重启后可能把旧 account 快照与新注册、尚未连接的 executor 拼接成健康状态。假 HTTP 阻塞/403 用例只证明该受控调度下不会提前 connected，不证明所有跨快照调度安全；此窗口是既有代码，未合成重放，不称发生过真实误报。
- 普通 `error`/`disconnected` 可能在下一次 Watchdog tick 的 `reconcile` 先写 `starting` 后才读状态上报（`supervisor.py:75-82,118-169`），因此一次错误未必产生对应信号。静态推断，非本次观测到的真实故障。

## 锁顺序与生命周期审查

- 撤册时键为 `(owner, channel)`，并用保存的 callback 对象身份比较（`outbox.py:94-114`、`session.py:190,348-350,364-370`）。合成测试在 `_report_end` 阻塞、普通异常、可逃逸 `BaseException`、两次替代、不同 owner/channel 和 stop 竞态下，验证旧对象不会撤销替代 callback；报告阻塞时 executor 已及时撤销。一个真实 outbox 入口也只对 fake bridge 作合成发送。
- `request_stop` 新的 `_stop_lock -> _EXECUTORS_GUARD` 顺序（`session.py:245-250`）与 `outbox.py:129-135` 先释放 guard 后 wake 的路径静态核对未见反向取得；`transport.close()` 在线程中、锁外执行。并发 stop 与部分 start 在测试调度内不会提前报告 join；真实 run 线程仍 alive 时 `session.alive()` 已为 false 不能单独当成线程终止。
- 未发现本候选在普通账户数据锁内新增包住平台网络发送的代码，但这不是“所有网络 I/O 都无锁”的证明。全局 supervisor 锁下仍有同步存储调用（F3），已有微信 owner 级 executor **文件锁**跨 `_execute_pass` 与发送 I/O（`outbox.py:1678-1698`）；不能把后者说成此候选新加或泛称所有锁均不会跨 I/O。
- 中断线程启动的“确定没启动”证明依赖 `CPython 3.12` 私有 `_active_limbo_lock/_limbo`，其他版本/实现回退保留，可能一直不 join（`session.py:62-76`）；本次仅验证 CPython **3.12.2**。shutdown 对 registry 的 lock-free 快照同样依赖实现/GIL 语义，不能推广到 free-threaded Python 或别的解释器。
- 已知 preflight 后到 wire 前 disable、凭据改变后又回到相同 `account_binding`（只含 appId、credential 名称、API base、QR，不含持久 generation）仍有间隙；不得称已解决。`_unstored_terminal` 是进程内存，不能跨进程崩溃提供证据。本审计未观察或验证真实误投。
- 既有风险的静态补充：drain 顺序调用各 `request_stop`，一个 closer 的线程启动若卡住会推迟后续 session 的停止信号；QQ/企业微信 transport 内部 heartbeat daemon 不在 `BotSession._threads` join 清单，若其发送阻塞且 run/close 却能返回，不能仅凭 session stop 推断 heartbeat 结束。未以真实服务或所有线程调度验证。

## 合成运行证据与真实结果

| 范围 | 结果 | 说明 |
|---|---|---|
| [`session/run.log`](session/run.log)（历史） | **13 PASS、1 FAIL、0 SKIP，exit 1** | 保存了复核前的原日志；该版 F2 oracle 会误判另一个合理的成功补写时序，不能作为该反事实的正确测试。该次实际 trace 仍显示旧对象不被持有且创建了替代；PASS 中 `stop_then_direct_terminal_retry_observation` 是记录不期望行为。 |
| [`session/review-round1.log`](session/review-round1.log)（中间版）及 [`session/review-round1-corrected.log`](session/review-round1-corrected.log)（最终） | **各 13 PASS、2 FAIL、0 SKIP，exit 1** | 两个设置分别测试后续存储恢复/继续失败；候选都在第二次尝试写状态前丢失旧对象并启动替代（`terminal_attempts_fail=[True]`）。两项失败是同一组合故障的两种预设，不是两种独立生产缺陷。 |
| [`session/oracle-selftest-review1.log`](session/oracle-selftest-review1.log)（中间版） | **9 PASS、0 SKIP，exit 0** | 首次修订的纯 fake 自检；后来静态复核又指出仅创建对象与实际接纳、当前 detail 的边界。 |
| [`session/oracle-selftest-review1-corrected.log`](session/oracle-selftest-review1-corrected.log)（中间失败） | **10 PASS、1 FAIL、0 SKIP，exit 1** | 新增 registry 身份检查后，旧自检仍匹配旧异常文字而失败；这是审计自检适配错误，不是候选故障。已保留日志、修正匹配并重跑。 |
| [`session/oracle-selftest-review1-final.log`](session/oracle-selftest-review1-final.log)（最终） | **11 PASS、0 SKIP，exit 0** | 验证成功/失败补写、仅构造未接纳的正例、registry/executor/线程替换及当前 detail 反例；未修复候选。 |
| [`session/launcher-selftest-review1.log`](session/launcher-selftest-review1.log) | **5 PASS、0 SKIP，exit 0** | 完全合成命令替身验证成功/失败/超时退出码、并发 scratch 互不混淆及历史哨兵不变；实际 session 重放前后历史 `run.log` 的 SHA-256、mtime 和 inode 亦未变。 |
| [`watchdog/replay-tmpdir.log`](watchdog/replay-tmpdir.log)（历史） | **6 PASS、2 FAIL、0 SKIP，exit 1** | FAIL 为 F1、F2；原用例 04 的信号断言对“正确保留 needs_login”的反事实存在矛盾，不应用其推断该反事实。 |
| [`watchdog/review-round1.log`](watchdog/review-round1.log)（修订后） | **8 PASS、2 FAIL、0 SKIP，exit 1** | 文案反例和 `starting`/`needs_login` 信号边界新自检通过；候选 F1、F2 的受控交错仍失败。假 `_report` 的调用不证明真实告警投递。 |
| [`retry_global_lock.log`](retry_global_lock.log) | **exit 0，观察性断言 PASS** | 意味着成功复现 F3 的受控等待，不意味着实现安全。 |
| [`unknown-host.log`](unknown-host.log)、[`unknown-reader.log`](unknown-reader.log) | **各 exit 0** | 不同进程、无 IPC；reader 的 resident 不可询问通过假 seam 注入。 |
| [`candidate_pytest.log`](candidate_pytest.log) | **77 passed，0 skipped，1 warning，exit 0** | 候选生命周期测试、内存 outbox、六个企业微信 fake-session 邻近测试；`--confcutdir=tests/channels`，非项目完整 pytest/集成门禁。警告是禁用插件后的未知 pytest `timeout` 配置；外部 120s 超时仍启用。 |

早期 pytest 实际失败均留档：默认 fd capture 企图打开 `/dev/null` 被 guard 拒绝（exit 1）、日志插件默认 `/dev/null` 被拒绝（pytest exit 3）；后一次因 guard 拒绝 OS 熵设备 `/dev/urandom` 而得到 **35 failed、13 passed、29 errors，exit 1**，并非将其归咎于候选。修正方法是关闭默认 fd capture、将 pytest 日志导向 scratch、只对该测试只读放行 `/dev/urandom`；最终 77 项为重新运行的实际结果，未把旧失败隐藏为通过。见 `candidate_pytest_initial_failure.log`、`candidate_pytest_logging_failure.log`、`candidate_pytest_urandom_failure.log`。

用户提到的**以前 82 个 skipped**不在本次选定的仓库证据中找到其完整运行清单或环境，不能当作已通过，也不能与本次选集的 0 skipped 等价。要关闭该缺口，需要原先的命令、版本、收集清单和跳过原因，再在相同严格隔离下逐项运行。

复核修订的最小复现命令均默认写 stdout/stderr、不覆盖历史日志；前两个为只用合成替身的测试，后两个运行固定候选且因已观察的行为返回非零：

```sh
sh audit/a28afe12/session/run_oracle_selftest.sh
sh audit/a28afe12/session/test_launcher_no_clobber.sh
sh audit/a28afe12/session/run.sh
sh audit/a28afe12/watchdog/run.sh
```

如要捕获输出，应先在任务 `$TMPDIR` 使用 `mktemp` 创建唯一文件，再显式重定向；不得使用留存的 `run.log` 等历史文件作为目标。

## 环境、隔离与诚实边界

- 所有动态运行以 `git archive` 将固定候选解到一次性 scratch；`env -i`、合成 HOME/TMPDIR/XDG/TOFU_DATA_DIR、`python -S`，先显式装 guard 再 import `lib`；记录 `lib.__file__` 位于候选 archive，且只读取 scratch 内合成 `server_config.json`、`features.json`。fake store、fake transport、fake HTTP 输入、fake router，未使用真实微信、账号、消息或凭据。除明确放行的只读 `/dev/urandom` 与 watchdog 流设备外只允许 scratch/解释器依赖根。
- 网络和文件 canary 包括 fake loopback、文档保留地址 `192.0.2.1`、synthetic DNS、外部合成文件和 symlink；guard 在 Python 层拒绝 connect/bind/DNS 和越界读取。watchdog 的 urllib3 导入确曾尝试一次 IPv6 bind，hook 在实际 bind 前拒绝；没有连接真实服务、代理或执行实际网络通信。只运行了 fake 端点；不是对真实服务的恢复验证。
- **没有 OS 级隔离。** `unshare --net` 及额外命名空间试验均遭 `Operation not permitted`；Python 级 guard 不保证拦截原生库直接系统调用，所以无法提供 OS sandbox 那样的证明。历史日志 `watchdog/replay-tmpdir.log` 记录 72 次范围外读取/元数据拒绝，`session/run.log` 记录 65 次路径拒绝；复核后的最终 `watchdog/review-round1.log` 记录 **77 次 `outside read` 和 1 次 IPv6 bind 拒绝**（均为 canary 之后的统计），`session/review-round1-corrected.log` 记录 **67 次路径拒绝**（包括五次有意 canary，余项含依赖探索）。统计口径不同，不能把这些被拒绝尝试全部称为通过。
- 审计早期 guard 在拒绝范围外文件前对路径调用 `realpath`，可能已经对目标或祖先做过 `lstat` 元数据查询，虽然文件内容的打开被拦截；不得声称早期运行零范围外元数据触碰。已保留 `session/guard_before_metadata_fix.py` 和早期日志；随后守卫改为先词法拒绝、解析期间拒绝越界目标，再重新运行最终 session、锁、unknown 和 pytest 探针。watchdog 也记录了类似初期限制并以收紧后的 guard 重放。Python guard 及共享依赖仍不是系统级安全边界。
- 无真实数据库重启、真实 execution host/resident IPC、真实 Watchdog 投递到用户、浏览器 UI、长期压力及所有平台线程调度；未知保持未知，不把这些合成结果称作微信恢复。

## 四项验收逐项结论

1. **未完全满足。** SHA 与版本差异已固定；fake bridge 真实入口覆盖 blocked/raise、两次 replacement、stop/partial start、状态补写。F1/F2 的合成交错失败，不能确认所请求的持久化/并发条件均成立。
2. **未完全满足。** 锁序、owner 身份、稳定 binding、部分企业微信/QQ 非微信 fake 路径有证据；F3 为新增补写活性风险；F4 的 pure-text unknown 与跨快照窗口不能称保证已实现；真实死锁及全面非微信回归未验证。既有 generation 间隙、跨崩溃证据缺口明确保留。
3. **有条件满足合成隔离，非 OS 级证明。** 无真实服务和用户数据输入；隔离、canary、guard 早期元数据限制和所有真实 exit/pass/skip 如上。此前 82 skip 的原始清单未验证。
4. **仅审计证据/测试。** 本检查点只包含 `audit/a28afe12/` 的报告、启动器、守卫、合成探针及合成日志；候选生产代码只存在于运行时归档 scratch，未合并入审计生产树。审计的初始及保存前工作树仅跟随当前 canonical 快进。
