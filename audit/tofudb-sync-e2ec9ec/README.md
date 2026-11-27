# 独立合成审计：同步事件批量迁移校验

**结论：不建议把 `e2ec9ec32da4d1acdf4dc3d078942d7faf1c4c30` 当作已完成的全绿迁移认证。**固定源码上的合成正反控支持批量逐项核对、冲突原子性和所测 checkpoint 恢复语义；但共用 `_query` 的错误来源并不足以证明「只重试契约定义的暂态」，其他域在注入错误时的可见结果也确实改变。性能数字只能复算文档里的统计量，无法从该 Git 树复建原实验。以下未修改或提交候选产品代码。

## 四项验收状态

1. **部分满足，不是端到端认证。**固定源码和独立本地构建有指纹；真实 native 子进程的 public `OfflineMigrationSession`、候选 Rust 测试以及合成源+提取的候选 checkpoint/domain 函数分别有正反控。未验证完整 `import_sqlite_authority` 入口、真实 SQLite 迁移、旧版实际 checkpoint、SIGKILL 或断电。临时错误分类存在下述阻断项。
2. **部分满足。**两轮 128 组时长样本的 p50/p95/吞吐均可独立复算；声明的调用数可做算术核对，但没有实际调用轨迹；fixture/旧二进制原件、每组实际先后顺序以及原 benchmark 源码没有证据，不能独立验证其散列、顺序或重跑原实验。旧版逐行路径没有检查 physical clock，前后校验范围不等，不外推 72 域或真实维护窗口。
3. **部分满足。**本报告保留下方真实命令的成功与失败、退出码、隔离反控和 OS/proc 限制。委托人提供的历史摘要包含 **5 项 Landlock 限制相关失败、1 项 skip**；不计入本次通过数，也不抹去。但未读取历史日志或快照，无法独立核对这 6 项的名称、原始 exit 和各自原因；需要一份仅含测试名、结果、错误类别与 exit 的无敏感数据摘录。线上状态未知。本审计未执行生产迁移或切换存储。
4. **满足文件范围，交付时仍需检查 checkpoint。**只新增本目录内的无隐私合成探针、隔离工具和报告；候选产品代码只从 Git 对象导出到任务 scratch，没有合并进本提交。工作树共享主线后续前进时仅快进到 `ed177b421982569e77d56d66dad260009fe965bc`；它不含候选提交。

## 固定版本与源码证据

候选是合并提交，两个父提交分别为 `3b1f960b4aa0fb5cc539c1e8e873a857d4dccf0e` 和 `032325d74a543bb2047a75e6e37ab4153f4e51c8`。开始审计时工作树 HEAD 恰为第二父。**此次同步迁移的审计 diff 是第二父 → 候选**，不是第一父 → 候选，也不是后来工作树当前内容。以下文件行号均指候选 Git 对象。

| 对象 | 实际 SHA-256（原始文件字节） |
|---|---|
| `packages/tofu-db/src/turn/sync_event_migration.rs` | `8a50cb50715d306161409c3aeea01e83d9d0436e632fd432edf93614db18d961` |
| `packages/tofu-db/src/turn/sync_event_migration_tests.rs` | `8a033a5d3b5087037d1fe719dfcbf6e5b956337ce8359bca376915cf0b9adf62` |
| `packages/tofu-db/src/versioned_document.rs` | `416f9fc33fe225dd8bb98e5b020d9cd62c75e10e84c2594320c5de948cd2bb41` |
| `packages/tofu-db/src/migration_session.rs` | `839c020a88aeaa84837246b0fc88b8b0244ecae47fb3e1eb636be2bd90c8acac` |
| `packages/tofu-db/Cargo.lock` | `79537bdb77355cd4199ba67d994dd4a1aa960e693966490b52234cc0cff26549` |
| `lib/storage_authority_sql/migration/tofudb_migration_import.py` | `9595417913ca3e6b9ab8030da81083d7cf84902c561c83c21176c7b084342926` |
| `lib/storage_authority_sql/migration/tofudb_migration_target.py` | `552e7e6f3101c3832f4c5dce14098000868ca1bc0bd1b4b80e8c68a5b15f3b72` |
| `tofu_db/wire.py` | `489898958e6802f4456a413492a9ec82683ee7afaaf58cb49da311ae559fa951` |
| 本次 debug `tofu-db` 可执行文件 | `67864d1984bb2cb03a5a79b888a2a088b379ac0a7e77e7b4c440021b1c0e2ddd` |
| 本次 Rust 单测二进制 | `b9712aa56a220c589ab3eb2351e5052ec48fca6ce376862b107d809f75c74bd3` |

本机 `rustc 1.100.0 (0ef1bc386 2026-11-09)`，`--build-info` 报 `source_sha256=acef57768f0396bba9d44f57e622934a2138b7565eb51307d744a46db8ec82fc`、`embedded_allocator=system`。这是离线 debug 构建与其自报的源码指纹；不是 release、embedded-mimalloc、部署认证或 `docs/RUST_BUILDS.md` 所述仍待恢复的 source-bound post-build oracle。

## 发现 A：错误码不足以证明暂态，其他域的错误结果有变化

- 候选 `lib/storage_authority_sql/migration/tofudb_migration_import.py:1243–1275` 的 `_query` 对 `status == 9 && code == database_unavailable` 最多再尝试两次；`_command` 则调用一次，不进入该重试循环。
- 但 native 离线包装器 `packages/tofu-db/src/migration_session.rs:833–850` 除明确处理 `InvalidInput`、`PermissionDenied`、`WouldBlock`、`TimedOut`、`InvalidData` 等外，把其余 `io::ErrorKind` 一概映射为 `database_unavailable`，并没有在这里证明底层错误可暂态恢复。Python 离线响应 `tofudb_migration_target.py:27–37` 对错误构造的 `StorageV2Error.retryable` 为 `False`；候选 `_query` 不检查这个字段。因此**仅检查 code 不能证明符合「只重试契约定义的暂态错误」**。这不证明每个真实 I/O 故障都会发生，也未对真实数据库注入错误。
- `retry_and_reply_probe.py` 从固定源码 AST 提取真实 `_query`、`_command`、`_Response` 和 `StorageV2Error`，仅使用合成响应。`database_unavailable` 即使由实际 `_Response` 标成 `retryable=False`，先失败两次再成功时两版均请求 3 次，sleep 为 `[1.0, 2.0]`；持续失败请求 3 次并保留最后异常。这个宽泛的 unavailable 风险**不是本提交独有的新增回归**，但候选没有满足本次更严格的审计要求。
- 相同注入的其他域 `migration.record.get`：首个响应为 `database_integrity_error`、第二个为成功时，第二父重试后返回成功（2 次）；候选立即抛出原错误（1 次）。候选更 fail-closed、不再掩盖这个校验错误，但严格的「故障场景下其他域可见结果完全不变」不成立。`database_protocol_error`、`database_integrity_error`、`database_conflict` 和 `deadline_elapsed` 在候选注入中都只调用 1 次并保留异常；`_command` 的不可用错误只调用 1 次。该 AST/假响应探针不是所有调用点或所有域的证明。
- 建议单独审定 native 离线错误契约：让真正可重试的原因有不与永久故障混同的明确证据，按该契约处理，并对其他域的故障语义作有意识的兼容性决策；本任务未修改产品实现。

## 合成正确性与提交点

候选 native `sync_event_migration.rs:134–159,194–219,340–429` 读取目标字节、文档版本和物理更新时间；新 batch verifier 逐项返回带身份的 `matches`。Python `tofudb_migration_import.py:5959–6016` 旧单行比较只核对身份与事件字节，新批量比较要求每项身份按顺序返回且 `matches` 为真正的 `bool`。新检查更强，不能称两版验证范围完全等价。该脚本 `:5433–5630` 中批次已恢复后先验证整个提交批次，再按行记录 checkpoint；保留旧 plan digest 的设计见 `:241–250`，其安全性仍依赖恢复时重验。

本次测试均只使用任务自己创建的目标、进程和随机 UUID：

- 本地 `cargo test --locked --offline --lib turn::sync_event_migration::tests -- --test-threads=1`：**11 passed、0 failed、0 ignored、2747 filtered、exit 0**。这些是源码现有测试，使用 deterministic VFS；包含已有/缺失/错误字节、错误物理 clock、不同真实文档版本、损坏文档、重复插入、scope、批中冲突回滚、scan 页及 reopen。构建 test target 时有四个与选中测试无关的 `include_str!` 文件以 `{}` 合成占位；因此不得对未运行的其他单测作任何推断。
- `public_session_probe.py`：实际调用候选的 `OfflineMigrationSession.request` 和本次 native binary。3 行逐项 `get` 与 batch 验证均匹配；请求重排及重复按请求顺序回显；字节、物理 clock、缺失行的反控均 `matches=false`；空 batch、坏 hex、异 owner 被拒；将有效新行放在已存在行的错误 clock 冲突前时整个恢复批次失败且新行不可见；关闭并重新开启**自己创建的** child 后提交行仍可验证、回滚行仍不存在。exit 0。这里的有意重复是请求语义；异常重复/重排**回复**由 Python 回复反控拒绝。
- `retry_and_reply_probe.py`：合成的有效回复通过；缺失、异常重复、重排、foreign、`matches=false`、整数冒充 bool 和多余结果均拒绝；空输入不发送请求。exit 0。该测试提取候选函数，不是 public session 的完整回复劫持测试。
- `checkpoint_probe.py`：使用实际 native session，加从候选源码 AST 提取的 `_import_document_domain`、batch verifier、`MigrationCheckpoint` 与持久写入函数，源为内存中的 5 条合成行。启用仅在该进程中的历史 skip-row-verify 设置后，5 行已提交但注入错 clock 导致校验失败，checkpoint 尚无该域；随后正常校验并在发布前缀 2 后注入异常，此时目标已有 5 行、checkpoint 为 2；关闭/重开自己的 session 和 checkpoint，重验前缀、幂等重放其余行，最终 complete=5。exit 0。这是函数级组合测试，不是完整 `import_sqlite_authority`、旧 checkpoint 文件、SIGKILL 或电源故障的证明。

## 独立复算：仅允许读取的合成区间

只选取候选 `docs/evidence/tofudb-sync-batch-20261127/README.md:144–175` 的合成部分，原始数组在第 160、175 行。`recalculate.py` 逐数组独立排序：每臂 32 组，最近秩 p50 为第 16 项、p95 为第 31 项；吞吐 `4096 × 60000 / sum(ms)`。组时长不是单行时延。

| 轮次 | 路径 | sum ms | p50 ms/128 行 | p95 ms/128 行 | 行/分 | 文档记录的调用数 |
|---|---|---:|---:|---:|---:|---:|
| 1 | before | 1256.966975 | 39.082479 | 44.831072 | 195518.263318 | `get` 4096 |
| 1 | after | 336.259311 | 10.591020 | 12.500592 | 730864.520210 | `verify_batch` 36 |
| 2 | before | 1281.577508 | 39.340422 | 47.707963 | 191763.665066 | `get` 4096 |
| 2 | after | 352.630094 | 10.949970 | 12.637024 | 696934.278105 | `verify_batch` 36 |

每臂 `2048 × 2 = 4096` 行可与记录的 before 调用数作算术核对，但两个 after 的 36 次及大事件拆分没有调用轨迹可独立验证。文档称交错进行，但没有每组的首臂、时间戳或完整事件顺序；数组下标不能证明实际配对或顺序。两个后续 after binary 声明 SHA 不同。以下只是文档声明，**不是本次从原件算出的散列**：fixture `33ad778d0c6ce245be36ca33beada9a0e306ddeb55bd99516d9dbd1bc724fcc4`；before `c30db4793e9c6b511a647577d294e7c44b9c5ce53d73cae3deced61ca7a03714`；after-1 `3f804863311ef748ce817aeb8d13b80b1c9339ade0de2518e1f211ce673e6efe`；after-2 `caef0e204451c93eb2ef341572b0fa84b5a01c0d39ad978d27aef564821773d7`。

文档称生成器位于 `benchmarks/tofudb_sync_verify.py`，但候选、两个父提交对该路径的 `git cat-file -e` 均 exit 128；不能证明其他提交或磁盘中不存在。缺少生成器、原始 fixture 字节、历史 binary 及 source-bound 构建证据，不能复算这些声明的 SHA，也不能重建原先的两臂交错实验。即使后续能重建，这也是**受控验证组件比较**：排除 source scan、restore、catalog walk、checkpoint 和全 authority verify，旧单行路径不检查 physical clock，不用于推算生产切换窗口。

## 隔离、实际命令和结果

本次 scratch 为任务自己创建的临时目录，下文简写 `$S`；拒绝访问的 canary 是任务自己创建、位于 `$S` 外的合成文件。Rust toolchain 简写 `$T`，已安装的 Cargo registry 缓存简写 `$R`；路径本身不包含在报告中。测试/探针进程使用 `env -i`，`HOME`、`TMPDIR`、XDG 三个目录、`TOFU_DATA_DIR`、`TOFU_PROJECT_PATH`、Cargo target/home 指向 `$S`；没有设定后端切换变量。Cargo home 中 registry 的三个依赖缓存是到本机缓存的只读 Landlock 规则，target 是 `$S/target`。合成 `server_config.json`、`features.json` 均为 `{}`。

典型实际 Rust 命令（在 `$S/source/packages/tofu-db`，环境与本次相同）：

```sh
env -i PATH="$T/bin:/usr/bin:/bin" HOME="$S/home" TMPDIR="$S/tmp" \
  XDG_CONFIG_HOME="$S/home/config" XDG_CACHE_HOME="$S/home/cache" XDG_DATA_HOME="$S/home/data" \
  TOFU_DATA_DIR="$S/data" TOFU_PROJECT_PATH="$S/source" CARGO_HOME="$S/cargo-home" \
  CARGO_TARGET_DIR="$S/target" CARGO_NET_OFFLINE=true RUSTC="$T/bin/rustc" RUSTDOC="$T/bin/rustdoc" \
  AUDIT_RUST_TOOLCHAIN="$T" AUDIT_CARGO_REGISTRY="$R" "$S/landlock_exec_v2" "$S" "$T/bin/cargo" test --locked --offline --lib \
  turn::sync_event_migration::tests -- --test-threads=1
```

同环境以 `cargo build --locked --offline --bin tofu-db` 构建实际 debug binary。Python 使用 `/usr/bin/python3`（3.12.3，标准库探针），不是项目 `.venv` pytest 环境；**不将其说成项目 pytest 门禁**。实际 Python 命令的共同环境与调用：

```sh
env -i PATH=/usr/bin:/bin HOME="$S/home" TMPDIR="$S/tmp" \
  XDG_CONFIG_HOME="$S/home/config" XDG_CACHE_HOME="$S/home/cache" XDG_DATA_HOME="$S/home/data" \
  TOFU_DATA_DIR="$S/data" TOFU_PROJECT_PATH="$S/source" AUDIT_SANDBOX="$S" \
  AUDIT_CANARY="$CANARY" PYTHONPATH="$S/guard:$S/source" \
  AUDIT_RUST_TOOLCHAIN="$T" AUDIT_CARGO_REGISTRY="$R" "$S/landlock_exec_v2" "$S" /usr/bin/python3 "$S/guard/public_session_probe.py"
# 同样运行 retry_and_reply_probe.py、checkpoint_probe.py；
# recalculate.py 的唯一输入是 git show 固定候选证据 README 的第 160、175 行。
```

`sitecustomize.py` 在任何产品库 import 前加载；合成 config open 成功，外部 canary 的 Python open/stat 均被拒，DNS 被拒；public probe 确认 `lib.__file__` 在候选 scratch 且读取了合成 server config。OS 反控：native canary open 拒绝，`/proc/self/status` open 拒绝；Landlock **不拦截 stat**（canary stat 实际成功），也不隔离 PID、chmod、ioctl 或 kill。seccomp 测得 AF_INET/AF_INET6 socket 及 connect/bind 被拒，UNIX socketpair 可用；它不证明所有网络家族或继承 FD 均被封锁。`bwrap --unshare-all …` 的独立命名空间探测 exit 1（`loopback: Failed RTM_NEWADDR: Operation not permitted`），所以没有宣称私有 PID/proc 命名空间或完整 OS 沙箱。native 内部和其他进程状态不能靠 Python guard 证明。

真实执行记录（失败不抹去）：

| 步骤 | 实际结果 |
|---|---|
| 首次 Rust test | exit 101，导出闭包漏了 workspace root；补齐固定源码 `Cargo.toml` 和成员后重试 |
| 第二次 Rust test | exit 101，5 个编译位置引用了 4 个未导出的其他测试 fixture；为未选择的测试提供 4 个合成 `{}` 占位后再试 |
| 第三次 Rust test | exit 0，11 passed；详见上文的 fixture 边界 |
| debug `cargo build --locked --offline --bin tofu-db` | exit 0；`--build-info` exit 0；`--help` exit 2（该 CLI 输出 usage，而非认可 `--help`） |
| 首次 public probe | exit 1，scratch 缺 `runtime_path_policy.py`；从固定 Git 对象补齐 |
| 第二次 public probe | exit 1，guard 过度拒绝 child 的 `/dev/null`；仅放行该特定设备后重试 |
| 第三次 public probe | exit 0，实际正反控如上 |
| 完整 importer 导入可行性探测 | exit 1：隔离的系统 Python 缺 `orjson`；没有假称完整入口或 pytest 已运行 |
| 首次 checkpoint probe | exit 1：AST 提取漏了 `fsync_directory`；补齐该候选函数后 exit 0；加入合成 skip-mode 条件后再次 exit 0 |
| 合成统计重算、AST retry/reply、网络反控 | 各 exit 0；native canary open exit 1（预期拒绝），native canary stat exit 0（Landlock 的明确限制），proc-self open exit 1（预期拒绝） |
| 历史结果 | 委托人提供的 5 Landlock 限制相关失败和 1 skip 保留为历史未核实项；其原始 exit 未知，**不合并成全绿** |

审计分支有两名并行工作人员在工具提示校验阶段中断，没有可用最终结果；其 scratch/工具执行细节未由本报告验证，也未打开其日志。第三名统计工作人员报告首次限定 Git 读取未用 `env -i`，后续统计使用 `env -i` 且未调用 Python/迁移；本报告的独立 Python 重算再次在 guard 下执行。本协调者还曾在非 `env -i` 的元数据探测中运行 Python `-V`，未导入产品库。因此不能声称每一个元数据命令都满足 `env -i`，只能对上表实际测试/探针作所述隔离断言。未有意访问真实数据库、备份、日志、应用配置或凭据；未检查上述失败 worker 的执行日志，故不把这一意图夸大成可证明的全进程系统调用审计。

## 复核材料与下一步

本目录脚本均只服务合成数据。`landlock_exec.c` 面向 x86-64，显式接受 Rust 工具链和 registry 路径，并不是通用安全沙箱；必须核实这两个只读路径属于本机工具链，不能扩大为允许实际数据目录。首次测试使用了语义相同的本机路径常量版本；参数化版本另行复验反控、Rust 单测和四个 Python 探针。可在新建的私有 `$S` 中由固定 Git 对象只导出 `packages/tofu-db`、`packages/tofu-runtime`、`packages/vendor/reqwest`、`packages/tofu-manager`、`contracts`、`VERSION`、根 `Cargo.toml`、`lib`、`tofu_db` 和 `runtime_path_policy.py`；另从第二父导出 importer 给 retry 对照。将本目录脚本复制到 `$S/guard`，以表中环境重跑。复算输入只从固定候选 README 行 160、175 抽取；不要打开旧的真实快照。

需要补齐：明确可重试暂态的原生契约并重新验证各域故障；提供可公开的原 benchmark 脚本、生成 fixture 的字节和历史 binary/build provenance、完整交错调用轨迹；提供不含隐私的 5 失败/1 skip 原始 exit 元数据；在同等隔离下补跑完整 public importer、旧 checkpoint 和已授权的崩溃/故障边界。上述均不能通过读取生产数据或切换后端替代。
