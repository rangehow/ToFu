# 独立审查：SQL sidecar 的 model-context 合约迁移

> 状态：独立审查已完成，存在明确未验证项和阅读边界偏离；本文件记录所审 Git 对象，不代表已合并、发布或获得完整后端认证。

## 1. 范围、版本和阅读边界

- 候选 commit：`ca3bb2cc0ad516002d6cb08d1cafd8ab35b45368`；唯一父本：`9f88ca2167fcd5dec94e27e1cb4f320a449102f9`。比较基线是干净 `main` 的 `164f69acdda5d5c0c62ae0094561ebc7410bed89`。候选不是该 main 的祖先；父本是 main 的祖先。所有源码行号均指候选对象，而非当前工作树。
- 审查期间 main 前进到 `2445eecfaed02eb23e081938222d22b29eb0f054`，不含候选提交，也未触及候选路径；已在隔离工作树 fast-forward。本文实际运行的 main 基线仍固定为开始时的 `164f69...`，**没有在新 main 上重跑**。新 main 只增加一个证据文档和两个分别 130/188 行的 Python 探针，不改变已扫描的 lib/routes/scripts/frontend 或现有预算；这可支持有限静态推断，不能冒称新 SHA 的实测结果。
- 父本到候选的 delta 仅涉及 `docs/modules/context_engineering.md`、`lib/agent_core/model_context_limits.py`、新 `lib/conversation_sync/model_context_limits.py`、`lib/storage/model_continuation.py`、`lib/storage_authority_sql/operations_pkg/_archives.py`、`lib/tasks_pkg/compaction/_resume_projection.py`、`lib/tasks_pkg/model_replay.py` 和新 `tests/storage/test_model_context_contract_boundary.py`。
- **范围偏离披露：**静态审查子任务报告，一次过宽的 Git 搜索意外返回了被跟踪历史索引的两行；另一次搜索返回计划文件的一行，无法确定后者是否属于禁止读取的作者推理。没有进一步打开或引用这些内容，也没有将它们用于结论。无法证明前者不含真实历史或隐私，故不能声称整个审查满足了“绝未触及真实历史/数据”的要求。这一披露本身不复制返回内容。
- 所有架构运行扫描针对 Git 导出的合成树，不启动产品服务器、不选择真实存储；限定应用导入的其他运行结果见下节。Python 层 guard 不是 OS 沙箱，不能推及未受它约束的 Git/tar/C 代码。native/PG 未经实际资源验证时均为 **unknown**。
- 两个并行子任务未成功返回完整结果；未读取其日志。架构与合约任务由主审重新检查遗留的合成探针并在受控进程自行复现，实际失败和修正过程另见第 3 节。

## 2. 审查发现

### 2.1 直接依赖已纠正，但不能声称真实加载图不含 agent_core

`lib/storage_authority_sql/operations_pkg/_archives.py:12` 将 limits 的直接导入从 `lib.agent_core.model_context_limits` 改为 `lib.conversation_sync.model_context_limits`；新 owner 的源码只直接导入 `json`（`:8`），其值和 `json_within_bytes` 代码与父本一致。`lib/conversation_sync/__init__.py:1-8` 无存储启动逻辑。`lib/tasks_pkg/model_replay.py:16` 改为复用原来相同数值的共享 `MAX_TURN_WITNESSES`，删除本地重复定义。

但真实 `_archives.py:13-14` 还依赖 `lib.storage.errors` 和 `lib.storage.protocol`，它们分别在 `lib/storage/errors.py:8` 与 `lib/storage/protocol.py:17-18` 导入既有的 `agent_core.storage_errors/storage_json`。这些是已有共享合约路径，不能把修掉 **limits 的直接逆向 import** 夸大为整个 SQL 进程从不加载 `agent_core`。候选新增的 fake-lib 测试（`tests/storage/test_model_context_contract_boundary.py:84-164`）替换了这些依赖，只能证明其隔离假设下的直接导入。

此外，真实限定名的导入首先执行 `lib/__init__.py:35-49,148-157,202-215`，可读取配置并发现插件；这个包初始化在父本也存在。只看新 owner 的文件体无法证明整个导入无副作用。探针使用合成配置，不能证明生产配置下所有启动效果。

### 2.2 跨进程合约未登记到现有架构闭包检查

现有 `scripts/check_architecture.py:118-143,224-251` 的 `_SIDECAR_SHARED_MODULES`/`_SIDECAR_SHARED_PATHS` 没有新 `lib.conversation_sync.model_context_limits`。实际定向探针打印 `owner-in-shared-allowlist=False` 和 `owner-path-in-closure-check=False`：因此该架构规则不会把新 owner 当作受同一 shared-closure 检查的模块。候选自带的 `tests/storage/test_model_context_contract_boundary.py:34-45` 对直接静态 import 列表施加了更窄的约束，所以这不是当前发现了新增重依赖，而是现有架构门和运行该测试与否之间的防回归缺口。建议后续作者评估登记及负例测试；本审查没有修改产品代码或白名单。

### 2.3 旧路径兼容的边界

候选 `lib/agent_core/model_context_limits.py:8-21` 显式 re-export 五个常量、函数和 `json`；在普通导入意义上新旧路径复用同一对象。父本的公开 `import *` 符号集合保持一致。函数的 `__module__`/全局命名空间现指向新 owner；整体重绑定 `legacy.json` 不再重绑定函数实际查找的 `json`，而修改两个路径共享的同一个 `json` 对象仍共享。`_resume_projection.py:145,489` 的函数内导入现在指向新 owner，因此对旧模块常量的重绑定也不再影响后续导入。仓内未发现依赖上述重绑定或函数 pickle 路径的消费者，但仓外动态使用不可排除。旧路径承诺应表述为 **导入与共享对象兼容**，而不是无条件模块别名兼容。

### 2.4 owner 和消费者的适用范围

Python continuation 实现 owner 是 `lib/conversation_sync/model_context_limits.py:8-34`。显式生产消费者是 `lib/storage/model_continuation.py:20-22`、`lib/storage_authority_sql/operations_pkg/_archives.py:12`、`lib/tasks_pkg/compaction/_resume_projection.py:20-22,145,489` 和 `lib/tasks_pkg/model_replay.py:16`；旧路径仍被 `tests/storage/test_continue_selection.py:8`、`tests/storage/test_model_context_long_history.py:17` 消费。间接复用还包括 `lib/conversation_sync/resume_request_plan.py:161-164`、`lib/goal_runs/context_recovery.py:17-18`、`lib/storage_authority_sql/operations_pkg/_model_continuation.py:17`、`lib/tasks_pkg/orchestrator/_resume_state.py:482`。文本和 AST 搜索不证明没有仓外消费者或通过字符串拼接构造的动态导入。

唯一 owner 结论只覆盖 Python continuation 合约。既有 Rust 镜像如 `packages/tofu-db/src/model_continuation.rs:38-45`、`packages/tofu-sql-authority/src/ops/archives/continuation.rs:18-21`、`packages/tofu-core-rs/src/engine/checkpoint.rs:47-53` 仍分别定义界限；其是否跨实现永久一致不由这次 Python 移动保证。`lib/storage/model_replay_cache.py:19` 的同值 8 MiB 约束是带封装缓存条目，不因数值相同即是重复 projection owner。

父本 diff 没有更改 `_archives.py:33-57` 的 user/conversation owner 校验，或其他权限和 backend 选择实现；仅凭静态 diff 不能证明所有配置和后端的运行时行为无差异。

## 3. 隔离执行结果与门禁比较

### 3.1 架构对照

`audit/ca3bb2-architecture-probe.py` 将固定对象 `git archive` 到独立 scratch，初始化 scratch Git index（否则根文件与函数 ratchet 会跳过或不能运行），以清空后的进程环境和 `python3 -S` 先加载 `sitecustomize` guard，再调用架构检查器。合成 canary 的 `open` 和 `stat`、以及 Python socket 创建均被拒。此 guard 限制 Python 的常见 open、stat/lstat/access、listdir/scandir、socket 和 subprocess；Git 只允许执行检查器所需的 `ls-files`。没有 Linux namespace、seccomp、容器或 OS 防火墙约束。Python/C 级别的其他调用及 Git/tar 进程不受 Python hook 保护。

| 检查 | 候选 | 干净 main | 解释 |
|---|---|---|---|
| `_archives.py` limits 直接 import，父本 vs 候选 | 父本报 `lib.agent_core.model_context_limits` 逆向依赖；候选无此 violation | main 同父本报该项 | 定向检查合并进一个断言进程，`target-and-guard-exit=0`；不是把整个门标绿。 |
| `scripts/check_architecture.py` | **exit 1**：根文件 `110 -> 111` | **exit 1**：同一根文件失败，另有父本的直接逆向 import | 两边都未通过；没有修改根文件预算。 |
| `scripts/check_function_sizes.py` | **exit 1**：`_perform_web_search_impl` 661/650；`_fetch_page_with_budget` 613，无预算且 ≥600 | **exit 1**：同前者 661/650；后者 **600**，无预算且 ≥600 | 不是完全相同的行数；上述文件与检查器在候选和其父本间均无 diff，前者是继承失败，后者 main 后续已从 613 缩至 600 仍不合格。 |

#### SQL driver 与 core 静态测试函数

`audit/ca3bb2-static-gates-probe.py` 在固定对象导出的 `lib/routes/scripts/server.py` 中实际调用原测试文件的五个无参数测试函数，加载原始 core manifest；仅把 `pytest` 的 marker/`fail` 和 `lib` 包根替换为合成替身，**不是 pytest 执行，也不代表整份测试套件通过**。进程开启同一类 Python guard，不导入实际 `lib/__init__.py`。两个对象各自的函数进程 exit 1，顶层比较程序 exit 0：

| 原始测试函数 | 候选 | 干净 main |
|---|---|---|
| `test_client_and_business_routes_cannot_import_database_drivers` | PASS | PASS |
| `test_only_offline_tools_import_drivers_outside_sidecar` | FAIL：`scripts/cost_latency_spine.py`、`scripts/measure_board_wiring.py`、`scripts/tofudb_settle_source.py` | 相同 FAIL |
| `test_core_modules_resolve_to_files` | PASS | PASS |
| `test_core_does_not_import_concrete_plugins` | PASS | PASS |
| `test_core_does_not_import_host_persistence` | FAIL：`lib.swarm.agent:602` 和 `lib.tasks_pkg.compaction._archive:55` 引入 `lib.storage.errors`，各列出模块与符号 | 相同 FAIL |

架构探针顶层 `exit 0` 表示比较程序完成，并非内层失败的门通过。首轮运行未显式设置 `GIT_NO_LAZY_FETCH`；没有观察到拉取行为，但 Python hook 不覆盖 Git，不能借此证明 OS 层无网络。最终版探针显式设置该变量并已重新运行，顶层 exit 0；内层门及目标检查结果与表中一致。

### 3.2 行为探针

`audit/ca3bb2-contract-runner.py` 导出候选 `lib` 和其依赖 `runtime_path_policy.py`，准备一次性 synthetic HOME/TMPDIR/XDG/TOFU_DATA_DIR、两份合成配置和独立于 scratch 的合成 canary；`env -i` 与 `python -S` 后手动加载 `sitecustomize`，再 import 被测代码。最终执行 **exit 0，7 pass / 0 fail / 0 skip**（这是合成探针，不是 pytest）：

| 测试 | 实际执行和边界 |
|---|---|
| guard、合成配置 | 确认 `lib.__file__` 属于 Git 导出，合成 `server_config.json`、`features.json` 被读；canary 的 Python `open/stat/access` 和 symlink 被拒，DNS 被拒。Linux Landlock ABI 4 阻止对 canary 的 libc 直接 open，seccomp 阻止 libc IPv4/IPv6 socket 和直接 connect。 |
| 唯一 owner、旧路径 | 五个常量、函数及 `json` 两路径对象身份相同；实际验证函数全局命名空间为新 owner、共享对象属性 patch 生效而重绑定 legacy.json 不生效。对仓内 Python 定义和四个直接消费者做 AST 检查。 |
| JSON 边界和恶意输入 | ASCII 与多字节紧凑 UTF-8 恰好 8 MiB 接受、超界拒绝；NaN/±inf、object/set/bytes、孤立 surrogate、循环、过深嵌套均拒绝，输入未被修改。 |
| projection 与权限/CAS | 实际调用导出的 Python `encode_projection` 和 SQL continuation 操作函数：8 MiB 精确边界与异常输入；合成 Session 覆盖首次/幂等、等版本冲突、stale/newer、CAS 竞争失败、错误 witness/未 settled、跨 user/conversation/lane、仅 owner 删除。Session、分页及 `orjson` 等依赖有替身，**不是 SQLite 数据库事务或并发 race 实测**。 |
| 故障传播 | 合成 Session 的损坏值对 selection 为 indeterminate，普通读取报错；注入 `OSError` 在 selection 和普通路径都向上传播。不是 sidecar 进程端到端测试。 |

guard 在 import 产品代码之前启用；子进程仅允许 scratch 与解释器 stdlib 的读取、仅 scratch 写入，Linux x86-64 下使用 Landlock 和 seccomp 并通过合成 canary 验证。此措施不是完整容器：文件元数据部分由 Python hook 管理、已继承文件描述符不能撤销，也不约束父级 Git/tar。未使用 namespace 或主机防火墙，不应把该控制外推到全部审查过程。初次运行因仅归档 `lib`、漏掉 `runtime_path_policy.py` 而 **exit 1，1 pass / 6 fail / 0 skip**；补齐候选对象中的依赖后得到上述结果，初次失败是探针准备问题而非产品回归。

#### 父本与候选的合成 SQLite / Continue / compaction 对照

`audit/ca3bb2-runtime-probe.py` 在独立 scratch 裸 Git 仓库中分别导出父本和候选，使用两份独立的合成配置和 SQLite 文件。最终复验：**candidate worker exit 0、5 pass / 0 fail / 0 test-skip；parent worker exit 0、5 pass / 0 fail / 0 test-skip；launcher exit 0**。以下是覆盖范围而非完整端到端认证：

| 场景 | 实际覆盖 |
|---|---|
| SQLite sidecar 事件 | 使用真实进程内 `SQLiteBackend` writer、语义 handler 和合成 DB：批量追加、重复事件去重；中途冲突产生 `database_conflict` 且批次回滚。StorageClient 的 `_call` 被替换为进程内 adapter，未验证 network RPC。 |
| Continue 计划和 CAS | 真实 SQLite/lifecycle：未结算来源不可用、结算来源可 pinned、revision 过期与错误 owner 被拒；过期 revision 的 Continue 创建失败。**正向 CAS 用 regenerate，不是成功创建 Continue。** |
| compaction archive / Continue 恢复 | 合成 SQLite 存取真实 archive 后，匹配 witness 可恢复；模型/策略、历史或 owner 不匹配均拒绝。未运行完整 compaction 模型管线。 |
| SQL 失败传播 | 真正的 SQL handler 后、commit 前注入 retryable `StorageError`；异常传播，存储 archive 无变化。 |
| compaction 失败事件 | 验证非 retryable 的原异常及错误信息保留，失败事件到 mock sink；**未证明失败事件由 sidecar 持久化**。 |

此探针的 worker 在项目 import 前安装 Python 层 open/stat、socket/DNS、sqlite connect 和 subprocess guard；Python 自检拒绝外部路径、外部 SQLite 与网络。每个 worker 在自检外还拒绝 **68 次**访问尝试（包括 `/proc`、`/sys`、路径元数据及一次 socket 创建）；这些拒绝可能触发可选路径降级。探针有意将 search projection 禁用、替换生产 preflight/VFS，且仅在合成 worker 中设置 fastpath off；这是隔离测试配置，未切换实际存储。输出中的搜索降级和注入的 precommit 错误是刻意构造的情形。此 worker **没有 Landlock/seccomp**；C 扩展、动态加载器、Git 和原生系统调用不受其完整约束，不能从另一个 contract 探针的 OS 控制推及这里。

运行输出将 native TofuDB、PostgreSQL、网络 RPC 和生产 preflight/VFS/fastpath 列为覆盖排除（非 pytest skip）；完整成功 Continue 创建、真实失败事件持久化和完整 compaction 管线也未覆盖。所有这些为 **unknown**，不能推导生产环境通过。

## 4. 复验方法

在对象可用且不允许 lazy fetch 的仓库内运行，`TMPDIR` 必须是一次性任务 scratch：

```sh
BASE=$(mktemp -d "${TMPDIR:-/tmp}/ca3bb2-audit-arch-XXXXXXXX")
mkdir "$BASE/home"
env -i PATH=/usr/bin:/bin HOME="$BASE/home" TMPDIR="$BASE" \
  LC_ALL=C.UTF-8 GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
  GIT_ATTR_NOSYSTEM=1 GIT_NO_LAZY_FETCH=1 PYTHONDONTWRITEBYTECODE=1 \
  /usr/bin/python3 -S -B audit/ca3bb2-architecture-probe.py

# 同一个 env -i 前缀与独立 BASE，分别运行：
# /usr/bin/python3 -S -B audit/ca3bb2-static-gates-probe.py
# /usr/bin/python3 -S -B audit/ca3bb2-contract-runner.py
```

SQLite 对照需项目 Python 依赖（尤其是 `orjson`），并使用另一独立 scratch：

```sh
PY=$(readlink -f .venv/bin/python3)
S=$(mktemp -d "${TMPDIR:-/tmp}/ca3bb2-runtime-run-XXXXXXXX")
env -i PATH=/usr/bin:/bin HOME="$S" TMPDIR="$S" \
  XDG_CONFIG_HOME="$S" XDG_CACHE_HOME="$S" XDG_DATA_HOME="$S" \
  XDG_STATE_HOME="$S" TOFU_DATA_DIR="$S" \
  "$PY" -S -B audit/ca3bb2-runtime-probe.py "$PWD" "$S"
```

探针输出每个内层门的真实退出码；scratch 本身不作为可提交证据。没有修改、放宽任何已有预算或白名单。完整 backend 或 OS 沙箱验证需要另有明确授权及受控资源，不能以本报告替代。

## 5. 验收状态

1. **部分核实：**固定对象、显式消费者及静态权限/backend delta 已核实；仓外/拼接动态消费者、native/PG 的行为未穷举。
2. **部分核实：**专项红绿、合成 JSON/旧路径/owner-CAS、SQLite 事件、部分 Continue/compaction 正反例和上述基线对照已复现；成功 Continue 创建、事件经 RPC 的端到端持久化及完整 compaction 未测，静态测试函数替身运行也不是完整 pytest。
3. **未完全满足：**native/PG、OS 级隔离 unknown；并且静态子任务报告误触历史索引/计划文件，不能声称全过程绝未触及禁读范围。各门的非零 exit 没有被当成通过。
4. **交付范围：**最终提交前检查，除本报告和六个新增 `audit/ca3bb2-*.py` 合成探针外无本任务生产代码修改；候选生产源码未合入。提交与 checkpoint 的具体标识以交付记录为准。
