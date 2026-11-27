# a28afe12 独立 watchdog / bot 生命周期合成审计

## 结论

候选 `a28afe127bfae8582b83ea88fa9c50225495ffeb` 的最终独立探针 **8 项中 6 PASS、2 FAIL、0 SKIP；Python 真实退出码 1**。仅为合成复现，不代表发生过真实事故。生产代码未修改、候选未合并、未提交。最初最终证据为 `run-needs-login.log`；将运行时 scratch 改到任务 `$TMPDIR` 后再次重放的证据为 `replay-tmpdir.log`（同为 6 PASS、2 FAIL、0 SKIP，exit 1）。完整探针为 `probe.py`，启动守卫为 `guard/sitecustomize.py`。

### FAIL 1：drain 与终态写入并发，终态被清除

`probe.py::test_04_stop_racing_terminal_report_preserves_terminal_across_lifecycle`：真实 `BotSession` 的假 transport 抛出微信真实可能产生的 `SessionEnded('needs_login', ...)`；状态写入在应用其条件之前被门闩卡住。此时无 owner 改动、绑定不变，`begin_stopping_bot_sessions` 执行后释放写入、join 完线程。观察到 `status_after_join=starting`、`unstored_terminal=None`；下一 hosting lifecycle 的同绑定 reconcile 结果是 `started`，两个实例先后创建；`report_channel_status` 对当前 `starting` 状态没有发出终态报告。断言期望终态不丢失，故如实 FAIL。

候选源码坐标：`a28afe12:lib/channels/bots/session.py:314-337` 的 `_status` 以 `not _stop_requested` 作条件，但 `_report_end` 将条件拒绝视为成功，`retry_unstored_terminal` 随即清空 pending；`:340-370` 处理 poller 终结。候选 `docs/CHANNELS.md:1701-1705,1711-1722` 同时记载了终态阻止同绑定重启、进行中写入须保留及失败写入须重试；本实验是同一进程内的 lifecycle 重启，不是文档明确未保证的进程崩溃恢复。证据仅覆盖此合成时序。基线存在相同的 `_status` 停止条件，本探针**未运行基线**，不能认定该缺陷由候选引入。

### FAIL 2：终态存储失败叠加第二线程启动失败，已 join 后丢弃待补写状态

`test_08_terminal_storage_failure_plus_partial_start_failure_is_not_lost`：第一个 poller 已结束，合成首个 `needs_login` 写入抛错，`_unstored_terminal=('needs_login', 'synthetic terminal')` 尚在；第二 outbox 线程的 start 再抛异常。清理将已 join 的 session 从 registry 移除，存储状态变为 `error`，下一同绑定 reconcile 返回 `started`。断言需要保留未提交终态的 session，故如实 FAIL。源码坐标：`a28afe12:lib/channels/bots/supervisor.py:181-209`。这是候选“保留并重试未存储终态”的组合边界缺口；既有基线本来也只尽力报告，未对基线做动态重放，因此不声称是新引入回归。

### 额外活性观察：终态补写占用全局锁

`test_03_other_owner_and_global_stop_block_during_retry_write`：首次终态写失败后，重试写被门闩阻塞，另外 owner 的 `reconcile_owner` 与 `stop_bot_sessions` 在至少 250 ms 观察窗内均未完成；释放门闩后均完成。`a28afe12:lib/channels/bots/supervisor.py:105,128-130,246-249` 显示补写发生在全局 `_LOCK` 下。**这是有界观察的跨 owner / stop 延迟，不是已证实死锁或线上事故。** 新增的 retry 调用相对审计基线 `2445eecfaed02eb23e081938222d22b29eb0f054` 出现在候选 diff 中；未运行基线作动态对照。

## 每项覆盖

| 用例 | 结果 | 合成观察 |
|---|---|---|
| 01 | PASS | 第二线程 start 被门闩暂停时 drain 找到已登记的 session；session `alive()` 已 false 但实际 poller 线程仍 alive；bridge 撤销、stop 不能过早成功、全部 join 后结束。 |
| 02 | PASS | 终态首次写和一次 retry 均失败，下一次 retry 成功；真实 Watchdog `FaultSignals` 通过假 CAS authority 记录 `channel_needs_login`，随后调用假 wake；期间没有 replacement。 |
| 03 | PASS（观察） | 补写阻塞持有全局锁时另一个 owner 和全局 stop 受阻；释放后恢复，不宣称死锁。 |
| 04 | **FAIL** | drain 与终态写并发导致 `needs_login` 丢失并同绑定重启。 |
| 05 | PASS | 真实 outbox + 假发送器：unknown 持久行先于上报、历史读取失败时不丢失不重发；bridge unknown / not_hosted 拒绝不改同 idempotency 行，文本不要求用户重发；历史成功无结果后文本路径按候选逻辑自动重试，`sent` 只显示 `acceptance_unverified`。outbox Watchdog 报告边界 `_report` 此项为假函数。 |
| 06 | PASS | 真实 `WeChatTransport.run` 注入假 HTTP，poll 尚未完成时 `starting` 且不可发送；假 403 后为 `needs_login`，从未声称 connected。 |
| 07 | PASS | 第二线程 OS launch 后模拟 Thread.start 抛异常，真实 poller 存活时旧对象继续被持有、bridge 撤销；join 完才启动 replacement。 |
| 08 | **FAIL** | 首次终态写失败与第二线程 start 异常组合导致待补写终态随旧 session 丢失并同绑定重启。 |

## 可复现与隔离

从仓库根目录运行（当前环境需 `.venv/bin/python3` 指向本机 CPython 3.12 环境及 `/mnt/rangehow/miniconda3` 依赖；结果应返回 **1**，不是把失败包装成成功）：

```sh
sh audit/a28afe12/watchdog/run.sh > audit/a28afe12/watchdog/replay.log 2>&1
rc=$?
printf 'actual script exit=%s\n' "$rc"
```

脚本将 candidate 用 `git archive` 创建到本审计专属随机 scratch；归档 SHA-256 为 `210ba381469d3011aa6ac83130f7eca9e61fa212e460905c5857ad978302bc90`。scratch 在脚本退出时清理，不保留候选副本或候选生产代码。首次运行的临时 scratch 位于 `audit/a28afe12/watchdog/`；随后根据项目规则将脚本改为在任务 `$TMPDIR` 下随机创建两个专用目录，并得到 `replay-tmpdir.log`。子 Python 的 `HOME`、`TMPDIR`、`XDG_*`、`TOFU_DATA_DIR` 和 `TOFU_PROJECT_PATH` 全设为该 scratch 下的合成位置。

Python 以 `env -i` 和 `-S` 启动；`PYTHONPATH` 为 guard 在前、归档候选在后；先显式 import guard，再引入 candidate/第三方库。`-S` 避免共享 `.pth` 在 guard 之前执行。最终输出记录 CPython `3.12.2` 和 candidate 内的 `lib.__file__`；合成 `server_config.json`、`features.json` 实际读取均有记录。

最终 guard 在 Python 层拒绝 scratch/依赖范围外配置和数据读取及 scratch 外写入，且阻止 AF_INET/AF_INET6 connect、connect_ex、bind、sendto 和 DNS（含 loopback/代理）；synthetic 外部 `chmod 000` canary 对 open、io.open、os.open、stat、lstat、access、listdir，及 scratch 内指向外部的 symlink 读/解析均被拒。`socketpair` 保持可用。例外仅为 `/dev/null` 和只读 `/dev/urandom` 等设备流，后者供真实 ChannelStore 的 UUID 熵源使用，不是用户配置或数据。警惕 guard 是 Python 级防护，不能拦截绕过 Python API 的任意原生代码/系统调用：`unshare --net` 在本机返回 `Operation not permitted`，**没有 OS 级网络/文件系统隔离**。

首次最终日志记录测试期间 122 次范围外读取/元数据查询被拒；`$TMPDIR` 重放日志记录 72 次，basename 及分类见日志，其中包括解释器/依赖探测；两次均记录 urllib3 `connection._has_ipv6` 在 import 时尝试的 1 次 IPv6 bind，审计 hook 在实际 bind 前拒绝。可复现行为可能因此与未受 guard 限制环境有差异，不能将其当作线上网络证据。

### 早期运行的隔离说明

`run-01.log` 初版 guard 把系统 `/dev/urandom` 也拒绝了，导致六项测试均 setup ERROR、exit 1；这不是候选失败，随后只读放行该设备。更早 guard 的拒绝逻辑在拒绝范围外路径前调用 `realpath`，可能对路径祖先/目标进行了 **lstat 元数据查询**；文件内容打开仍由 guard 拒绝，但不能声称早期运行对范围外元数据零触碰。最终 guard 先做词法允许列表检查、解析 symlink 时在 lstat/readlink 前拒绝越界目标；新的 canary 和最终重跑均通过。保留历次日志，不把被修正前的结果混同于最终证据。

## 未覆盖 / 限制

- 没有实际微信、真实消息、账号、凭据、网络服务、外部 DNS、浏览器或模型调用；本报告不代表真实平台环境验证。
- 存储是内存 CAS 假 authority；没有真实数据库重启、跨进程持久性、真实执行宿主或 resident IPC。unknown bridge 的 resident 不可询问是一个进程内注入 seam；没有独立多进程跨宿主实测。
- 故障时序由人工线程门闩构造，只证明示例调度，不穷举；未做长时间压力、所有平台及所有所有者决策竞态。
- 02 的真实 signal 写入后 wake 是假函数；05 的 watchdog `_report` 被替换为捕获函数；并非真实 Watchdog dispatcher、真实用户提醒或 UI 端到端验证。
- 本 watchdog 分支未运行候选自带 pytest 套件或全面回归；其独立 unittest 为 8 项、0 skip。主审计另外运行了限定范围的候选测试，见总报告；旧日志中的 setup error 或其他人报告的 skipped 均不是通过证据。
- 比较了候选与基线对应文件的静态 diff，未在基线运行相同探针，故不对 FAIL 1/2 的引入归属下结论。
