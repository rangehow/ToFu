# 独立只读审计：`aa0f1f1c585b78f2bcaace3c0a7c335b499b2815`

## 0. 结论摘要

这次审计只针对 checkpoint `aa0f1f1c585b78f2bcaace3c0a7c335b499b2815`，没有继承 30a80 / 839662 的审查结论。30a80 仅用于计算 fixture 的单行历史差异；没有把旧审查的 pass 当作本 checkpoint 的证据。

核心结论：

- **29 个向量与 canonical/generated matcher 精确一致：29/29 PASS**。我用精确 Git blob 的临时纯函数副本运行 `blocked_url` 得到该结果，没有执行受审测试文件。
- **视觉 fixture 仍是静态跳过，不能报告绿测**。`isolated_extension` 第一条语句即 `pytest.skip`，早于 `local_fixture` 解析和浏览器启动。
- **直接 `--sandbox-chrome` 的源码分支是无条件拒绝，但新测试只做 AST 解析，没有运行时的退出码/stderr trace**。因此“直接拒绝有 trace”不成立；只有源码形状证据。
- **AST 启动器检查不是完整的安全证明**。我构造的 main 前 `os.system`、main 后 `Assign`/`Try` 内第二 `__main__`、class body、函数调用、动态 import、`exec`、以及 main 前重绑定 `_launcher_arguments` 均可通过该检查。
- **29 向量测试现在用 exact string 而不是 truthiness，truthy indeterminate 问题已修**；但测试仍读工作树文件而非 Git blob，且没有断言恰好 29 行/ID 唯一。
- **控制组 proof helper 不验证真实 UUID**：`test_control_proof...` 使用字面量 `'real-queue-id'`；`_assert_control_proof` 只检查非空和相等。refusal 路径确实没有生产 UUID，fixture attempt ID 与生产 UUID 的区分是正确的，但 visual 控制路径被 skip，未执行。
- **blocked 分支没有晚脚本 barrier**；`page_barrier` 只在 `successful_control` 的允许路径 clear/wait。blocked 的 page subresource 在 queue 层就被拒绝，根本没有加载 `/page`，所以空 wire 证明的是“队列先拒绝”，不是 DNR 阻断晚发子资源。
- **另一个 visual fixture 确实可以未隔离启动浏览器**：`tests/browser/test_browser_skip_domain_chromium.py` 无 skip、`-m visual` 选中、直接 `launch_persistent_context`，没有 Landlock/seccomp/网络命名空间/代理/环境白名单。
- 没有修改任何产品文件、作者或许可证；工作树干净。未运行 pytest、syscall self-test、Chromium、测试服务、网络/socket/DNS，未访问真实数据。

---

## 1. 固定输入与精确哈希

Checkpoint：

- commit：`aa0f1f1c585b78f2bcaace3c0a7c335b499b2815`
- parent：`aa9cbd1e07a7c36fb180984c1d6b08fd206df73f`
- date：`2026-11-27T16:28:55+08:00`
- subject：`Harden browser fixture isolation and audit proofs`

所有哈希均来自 `git show <checkpoint>:<path>` 的 blob，而不是工作树、main 或人类可读渲染。

| 对象 | 精确路径 | Git blob | SHA-256 | 解析 |
|---|---|---|---|---|
| 浏览器测试 | `tests/browser/test_browser_skip_domains_chromium.py` | `f02a384141f3c44c6a4b59f5feac5dcbcb818acd` | `9ee2a2b80f2d711f1d5dcb781cb77ac08938c6d04978a5e9c2cab62ab73ecc14` | `ast.parse` OK，46,069 bytes / 934 行 |
| 向量测试 | `tests/search/test_skip_domains_browser_vectors.py` | `f0b9af769934d85ed214b00942e89d195fa48ab1` | `cd2dbe73bcb6ddd589ae7822acecd1f76b5d8021fbedf31a63e1df94900ef9e4` | `ast.parse` OK，1,993 bytes / 45 行 |
| fixture | `tests/fixtures/skip_domains_browser_vectors.json` | `5c56b786f1ce8bcd5cb1cd48ba31b5cb83a127a7` | `acf8aa8c6a6c4ae18742c08f51d89cf5130c782f0417fb2a735fcf1a3a6547b8` | `json.loads` OK，4,512 bytes / 34 行，29 vectors |
| canonical matcher | `lib/search/url_blocklist.py` | `5a548cf841d2aa9aacadb776f9ae913f690d901d` | `48aeb9d99856715f4c4a8189b0c64d1db66a0ef65334775033ed574cfcead322` | 276 行 |
| generated matcher | `packages/tofu-search/tofu_search/generated_url_blocklist.py` | `76707462cdf3118231520200ee83f551bf244774` | `637aa8a8cb6ccecce7f59cf001c555dea9feca75c1a5e335bc796f1bfdda64fa` | 279 行；仅多 3 行生成头，函数体与 canonical 相同 |
| 安全文档 | `docs/evidence/browser-operator-policy-20261127/README.md` | `75798b15ee70a8c3dd018097885cde1f1264287b` | `05fcc782330ac063b1a28dc1ae4ed3026cd4673864deb24aee515eddc6c6b8af` | 164 行 |
| 历史探针 | `docs/evidence/browser-operator-policy-20261127/probe.py` | `d016d0ffa2f50a074deedfdbc5d3e7cedc301927` | `32f2ab663636c344b8e8ec7581c6a813fc0923f739b71df0785be9893540429c` | 236 行；`main()` 无条件拒绝 |
| 另一个 visual fixture | `tests/browser/test_browser_skip_domain_chromium.py` | `813b139f3402115cab94c40d582b35bee1f20825` | `ddd33d280fcd142622b5059e9c7d4b466fe476979b3f7e355207e9408a2fdcf2` | 5,843 bytes / 119 行 |
| 策略契约 | `docs/contracts/TOOL_EXECUTION_POLICY.md` | `0031e9ea5cf1680a24ba2706c4e417168da51951` | `277ec26d3b59667f24d84065f9b22900ea1aeb18f7790252764e877a3f1b2169` | 1,999 行 |
| 浏览器模块文档 | `docs/modules/browser_automation.md` | `044a26285581b307f4dfe6b530b162db37aa3892` | `eed629880fe892ef5797c63e6f676f3a496b5837a3a835d77574e0c792f48792` | 1,051 行 |

**关于 launcher**：checkpoint 没有独立的 tracked launcher 文件。被审查的 launcher 是测试 blob 内的 `_launcher_arguments`（第 205–211 行）；运行时还会生成一个 shell fake launcher（第 654–656 行），它调用同一个测试文件并传 `--sandbox-chrome`。`git grep '--sandbox-chrome'` 只命中该测试、运行时字符串和上一轮 review 文档；没有第二个真实 confinement launcher。

当前工作树状态：

- `HEAD` = `2f071840f13a1508ec3ba93e889560f5a2b74bce`
- `git merge-base --is-ancestor aa0f... HEAD` 退出码 `1`，即 checkpoint **不是**当前 HEAD 的祖先。
- 三个精确路径在当前 HEAD 中**不存在**；单数 `tests/browser/test_browser_skip_domain_chromium.py` 存在。
- 因此本报告不是“已合并/已上线”的证明。

---

## 2. 执行边界与已执行命令

没有导入或执行受审测试文件、fixture、launcher、probe 或视觉测试；没有运行 pytest、syscall self-test、Chromium、Playwright 或任何测试服务；没有 socket、DNS、外网或真实数据访问。

唯一的项目代码执行是：把精确的 canonical/generated matcher blob 复制到 `$TMPDIR`，以纯函数方式调用 `blocked_url` 验证 29 个向量。两个模块只 import 标准库和可选 `idna`，不创建 socket、不发起网络请求。该检查不是 pytest 结果，也不是浏览器证据。

`unshare --user --map-root-user --net` 在当前环境失败：

```text
unshare: write failed /proc/self/uid_map: Operation not permitted
```

因此没有建立严格无网络命名空间。任何需要导入受审测试模块或创建 socket 的非 Chromium 测试/syscall self-test 都**没有运行**，状态为 **unknown**。

代表性命令：

```sh
git show -s --format='%H%n%P%n%ad%n%s' --date=iso-strict \
  aa0f1f1c585b78f2bcaace3c0a7c335b499b2815
git ls-tree aa0f1f1c585b78f2bcaace3c0a7c335b499b2815 -- \
  tests/browser/test_browser_skip_domains_chromium.py \
  tests/search/test_skip_domains_browser_vectors.py \
  tests/fixtures/skip_domains_browser_vectors.json
git show aa0f1f1c585b78f2bcaace3c0a7c335b499b2815:<path>
git hash-object --stdin
sha256sum
python3 -c 'ast.parse(...); json.loads(...)'
git grep -n '_commands' aa0f... -- lib/browser/queue routes
git diff --stat 30a80be64ca259eb3aa67de2ca12eec07574b8cf \
  aa0f1f1c585b78f2bcaace3c0a7c335b499b2815 -- \
  tests/fixtures/skip_domains_browser_vectors.json
```

29 向量纯检查的命令形态：

```sh
TMP=$(mktemp -d)
git show aa0f...:lib/search/url_blocklist.py > "$TMP/canonical_url_blocklist.py"
git show aa0f...:packages/tofu-search/tofu_search/generated_url_blocklist.py \
  > "$TMP/generated_url_blocklist.py"
git show aa0f...:tests/fixtures/skip_domains_browser_vectors.json > "$TMP/vectors.json"
TMP="$TMP" python3 - <<'PY'
# sys.path.insert(0, TMP); import canonical/generated; urljoin; blocked_url
# compare exact return string to vector['entry'] if blocked else None
PY
rm -rf "$TMP"
```

`git status --short` 与 `git diff --stat` 均为空；没有写产品文件。

---

## 3. 29 向量与 canonical：PASS（纯检查 29/29）

checkpoint 的 fixture 正好 29 个 vector。与 30a80 相比，fixture 的唯一差异是：

- `case_and_trailing_dot`：`blocked: true -> false`，并新增说明。

其余 28 行不变。相对更早的 06e0 基线：

- `missing_port` 仍为 `false -> true`；
- `encoded_slash_conservative` 仍为 `false -> true`，并且 id 已改名；
- `case_and_trailing_dot` 由 `true` 改为 `false`。

我用精确 canonical/generated blob 对 29 行逐一执行，期望值为 `vector['entry']`（blocked true）或 `None`（blocked false），结果：

```text
01 exact_host PASS
02 label_subdomain PASS
03 suffix_without_label PASS
04 host_is_not_a_suffix PASS
05 case_and_trailing_dot PASS
06 path_prefix_not_segment PASS
07 path_prefix_negative PASS
08 one_segment PASS
09 one_segment_not_zero PASS
10 one_segment_not_two PASS
11 globstar_zero_segments PASS
12 globstar_many_segments PASS
13 star_within_segment PASS
14 star_does_not_cross_slash PASS
15 regex_punctuation_is_literal PASS
16 wildcard_host PASS
17 bare_wildcard_ignored PASS
18 entry_scheme_is_ignored PASS
19 credential_in_url PASS
20 explicit_port_matches PASS
21 wrong_port PASS
22 missing_port PASS
23 unicode_literal PASS
24 idna_and_percent_encoded_literal PASS
25 encoded_slash_conservative PASS
26 non_http_scheme PASS
27 relative_redirect_cross_host PASS
28 relative_redirect_same_host PASS
29 relative_redirect_allowed_host PASS
TOTAL 29 EXACT_MATCH 29
```

canonical 与 generated 每一行的返回值相同；generated 只多 3 行生成头，且头部的 `Source SHA256` 等于 canonical 的 SHA-256 `48aeb9d9...`。

### 3.1 变化行的语义

- `case_and_trailing_dot`：entry `EXAMPLE.TEST/private/`，URL `https://Example.Test./PRIVATE-more?q=1#fragment`。当前 canonical 的 `_entry_parts` 用 `lstrip('/')` 保留尾斜杠（第 157–159 行），`_path_matches` 对 terminal slash 要求匹配段后的 separator（第 224–238 行）。URL path 是 `/private-more`，不是 `/private/...`，因此返回 `None`；新的 `false` 与 canonical 一致。旧的 `true` 是错误的。
- `missing_port`：canonical 在 `_parts` 中为无显式端口的 HTTPS 取默认 443（第 143–145 行），entry `example.test:443` 匹配；保持不变。
- `encoded_slash_conservative`：canonical 在 `_paths` 中生成 percent-decoded path variants（第 91–111 行），`%2F` 被解码为 `/` 后匹配 `/private/path`；这是 matcher 的保守解释，不等于所有服务器都会把 `%2F` 当 `/`。说明文字是准确的。

### 3.2 测试强度

新的 `_assert_expected_decisions` 使用 `host == expected` / `package == expected` 的 exact string 比较，而不是旧的 `bool(...)`，因此 **truthy indeterminate 不再能伪装成 blocked true**。专门的 `test_vector_parity_does_not_confuse_indeterminate_with_a_match` 也覆盖了 host/package 一侧返回 indeterminate 的情况。

但仍有覆盖缺口：

- `VECTORS_PATH.read_text()` 读取的是工作树 fixture，不是 Git blob；dirty checkout 可以改变输入。
- 没有 `assert len(VECTORS) == 29`，也没有断言 ID 唯一；删除一行不会让测试失败，只会减少参数化 case。
- 29 个例子不是 exhaustive Unicode/IDNA、browser URL、DNR 或实际请求证明；测试 docstring 自己也这样声明。

---

## 4. 浏览器 fixture 与 launcher

### 4.1 三个视觉场景：静态 skipped，PASS（fail-closed）

`tests/browser/test_browser_skip_domains_chromium.py`：

- 第 3–7 行声明视觉场景在外部网络/IPC 边界可验证前跳过。
- `isolated_extension` 第 618 行第一条执行语句是 `pytest.skip(...)`；`request.getfixturevalue('local_fixture')` 在第 620 行，之后才可能创建 loopback server。
- 三个 parametrized case 在第 843–849 行，全部请求 `isolated_extension`，因此静态上全部 skipped：`navigation redirect`、`file classification redirect`、`page subresource`。
- 这不等于“pytest 实际报告 skipped”；我没有运行 pytest。它是源码级 fail-closed。

注意：`local_fixture`（第 474–610 行）本身不是 fail-closed；如果未来有测试直接请求它，会先 bind 两个 loopback server。当前唯一调用者在 skip 之后，所以当前路径安全；这是未来维护风险。

### 4.2 直接 `--sandbox-chrome`：源码 fail-closed，运行时 trace 缺失

`_launcher_arguments` 第 205–211 行：

```python
if argv[1] == '--sandbox-syscalls-selftest':
    return _sandbox_syscalls_entry()
if argv[1] == '--sandbox-chrome':
    raise SystemExit(_LAUNCHER_REFUSAL)
raise SystemExit('This file is a pytest test, not a standalone application')
```

源码上 `--sandbox-chrome` 无条件 `SystemExit`，不调用 Chrome/Playwright/filter。实际 blob 只有一个 `if __name__ == '__main__'`（第 215 行）；probe.py 也只有一个（第 235 行），其 `main()` 无条件拒绝。

但 `test_chrome_launcher_refuses_unverified_isolation`（第 333–336 行）只做：

```python
_static_launcher_refusal(Path(__file__).read_text(encoding='utf-8'))
```

它**没有**用 subprocess 执行 `--sandbox-chrome`，不检查退出码或 stderr。因此：

- **源码分支**：PASS（静态）。
- **直接拒绝 trace**：FAIL/UNKNOWN。没有运行时证明；上一轮“直接拒绝缺 trace”的问题在本 checkpoint 仍然存在。
- 该测试还读工作树 `Path(__file__)`，不是 Git blob；dirty file 可被检查而不是 checkpoint。

fake launcher 第 654–656 行只是：

```sh
exec <python> <this test file> --sandbox-chrome <proxy_port> <chrome> "$@"
```

它没有应用 `_confine_browser` 后 exec 真实 Chrome 的路径。如果移除视觉 skip，Playwright 拿到的也是一个立刻退出的 launcher；positive control 无法运行。因此三个视觉场景不是“已实现但被跳过”，而是**没有可执行的 filter-to-Chrome 路径**。

### 4.3 syscall self-test

`test_sandbox_abi_filter_without_network_syscalls`（第 240–250 行）会 `subprocess.run` 本文件 `--sandbox-syscalls-selftest`；self-test 会创建/关闭未连接的 AF_INET/AF_UNIX socket，不 connect/send。由于我未运行它，且当前环境无法建立严格无网络命名空间，状态为 **unknown**。静态上它仍只证明 socket admission 的一小部分，不证明 AF_UNIX connect/send、继承 FD、已有 io_uring ring 或有效 compat socketcall。

---

## 5. AST 启动器检查的攻击结果

我复制了 `_static_launcher_refusal` 的 AST 逻辑到独立脚本（不导入受审文件），用合成内存源码测试。实际 blob 通过该检查；以下 mutant 也全部通过：

| 合成 mutant | 结果 | 说明 |
|---|---|---|
| main 之前 `os.system('echo ...')` | **PASSES_AST_GATE** | `after_main` 之前完全不扫描 |
| main 之后 `x = os.system(...)` | **PASSES_AST_GATE** | 只拒绝顶层 `Expr(Call)`，不拒绝 `Assign(Call)` |
| main 之后 `try:` 内第二个 `if __name__ == '__main__': os.system(...)` | **PASSES_AST_GATE** | `main` 列表只数顶层 `If`；Try 内的第二入口不被发现 |
| main 之后 `class X: os.system(...)` | **PASSES_AST_GATE** | class body 在定义时执行，检查不扫描 ClassDef body |
| main 之后定义函数 `synthetic()` 再 `x = synthetic()` | **PASSES_AST_GATE** | 只扫描 `_launcher_arguments`，不扫描其他函数/调用 |
| `x = __import__('os').system(...)` | **PASSES_AST_GATE** | 顶层 Assign；未限制 `__import__` |
| `x = exec('pass')` | **PASSES_AST_GATE** | 顶层 Assign；`exec` 限制只在 launcher 内 |
| main 前 `_launcher_arguments = lambda argv: os.system(...)` | **PASSES_AST_GATE** | 不跟踪名称重绑定；main 仍看到合法 FunctionDef |

根因：

- 只扫描 `main` **之后**的顶层节点；main 之前的任意调用不检查。
- main 之后只拒绝顶层 `Expr(Call)` 和顶层 `If`；`Assign`、`Try`、`ClassDef`、`FunctionDef`、`With`、`For` 等都可携带执行。
- 第二 `__main__` 如果嵌在 `Try`/class body 中，不计入 `main` 列表。
- 只在 `_launcher_arguments` 内部限制 `eval`/`exec`/`getattr`/process 名称；不限制 main 前/后的绑定和调用。
- 不跟踪 `_launcher_arguments` 是否在 main 前被重新赋值。

因此：

- **“pure AST 不执行源码”**：PASS（checker 只 `ast.parse`，没有 exec/eval）。
- **“AST 证明 only constant refusal”**：FAIL。它是一个可绕过的结构检查，不是完整的安全证明。
- **实际文件的当前安全性**：实际 blob 只有一个 `__main__`，main 前只有 import/def/常量，launcher 本身是常量拒绝；没有发现实际的 `os.system`/fork/exec/动态 import。当前文件静态上是安全的，但检查方法不能证明“只有这一条路径”。
- `test_chrome_launcher_static_probe_rejects_swallowed_exec_paths`（第 339–347 行）只覆盖三个 mutant：main 后顶层 `os.system`、main 后顶层 `subprocess.run`、第二个顶层 `__main__`。它没有覆盖 main 前、Assign/Try/Class/函数调用/重绑定，所以无法发现上述绕过。

---

## 6. 队列别名、fixture ID、UUID 与 proof helper

### 6.1 队列别名：静态已知集合 PASS，执行 UNKNOWN

checkpoint 中直接持有 `_commands` 的队列模块只有：

- `lib/browser/queue/_state.py:22`
- `lib/browser/queue/_dispatch.py:22,106`
- `lib/browser/queue/_registry.py:14,408`
- `lib/browser/queue/__init__.py:27,66`

新 fixture 在第 632–640 行逐一 monkeypatch：

```python
for owner in (_dispatch, queue_registry, package_queue, queue_state):
    monkeypatch.setattr(owner, '_commands', tracked)
assert all(owner._commands is tracked for owner in ...)
```

`routes/api_v1/browser.py` 的 `_commands` 是函数内 import（第 65–68、343–347 行），执行时会取到被替换的 `lib.browser.queue._commands`；没有发现模块级外部别名。队列代码使用 `get/items/values/pop/len/in/setitem`，没有发现 `_commands.copy()`、`dict(_commands)` 或 `dict.__setitem__` 绕过；`_TrackingCommands` 的 `MutableMapping` 覆盖 `setitem/update/setdefault/__ior__`，单元测试也覆盖错误 device/owner 和删除后仍记录插入。

所以：

- **已知队列别名的静态 identity**：PASS。
- **“所有别名 identity”作为已执行断言**：UNKNOWN。`pytest.skip` 在第 618 行，alias patch/assert 在第 632–640 行；当前永远不执行。
- 可运行的 `test_tracking_records_misrouted_and_alternate_insertions_even_after_removal`（第 443–463 行）只测试 wrapper，不测试四个模块的 identity。静态搜索未发现其他别名，但不能证明不存在动态/隐藏别名。

### 6.2 生产 UUID 与 fixture attempt ID：区分正确，控制 proof 不验证 UUID

生产路径 `_dispatch.send_browser_command`：

- 第 72–74 行先 `browser_command_policy_refusal`，非空 ban 直接 `(None, refusal)`；
- `uuid.uuid4()` 在第 87 行，位于 refusal 之后。

因此 refusal 路径**没有生产 queue UUID**，这是正确的。fixture：

- `_FixtureBridge.next_attempt_id()` 第 365–367 行返回 `fixture-attempt-N`，注释明确“NOT a product queue command ID”；
- `send()` 第 369–380 行先 append attempt，再调用真实 `send_browser_command`；
- 第 916 行在 exercise 之前取 `expected_attempt = bridge.next_attempt_id()`，第 921–924 行用它做 refusal proof。

所以 fixture attempt ID 与生产 UUID 的分离是 **PASS（源码）**，但实际 refusal 场景被 skip，运行时为 **UNKNOWN**。

控制侧：

- 真实控制如果运行，`send_browser_command` 会在第 87 行铸造 `uuid.uuid4()`；但 visual 控制被 skip，未观察到真实 UUID。
- `test_control_proof_requires_real_queue_id_receipt_and_expected_requests` 第 823–824 行使用字面量 `'real-queue-id'`；`_assert_control_proof` 第 776–777 行只检查 `command_id` 非空且等于 delivered id，**没有 UUID 格式检查**。
- 我用合成数据复现：`id='real-queue-id'` 可以通过；`attempt` 与 `queued` 的 client/owner 都错误但彼此相等时也可以通过，因为 helper 没有“预期 client/owner”参数。

因此：

- **“真实 queue ID/UUID” proof helper**：FAIL。它证明的是非空 ID 和 receipt 一致性，不是 UUID，也不是正确 owner/device。
- **生产 UUID 源码路径**：PASS（静态）；**实际 UUID 观察**：UNKNOWN（skip）。
- **fixture attempt ID**：正确标注为 fixture-only；不应当作生产 UUID。

### 6.3 refusal proof 的 false positive

`_assert_refusal_proof` 第 749–764 行：

- `destination` 参数接收但**未使用**；
- wire 只拒绝 `row[2] == source` 或 host 为 `localhost` 的行；
- 空的 `observed` 也通过；
- `proxy_requests` 没有传入该 helper；
- 第 929 行只检查 `all(row[-1] for row in observed)`（fixture proxy token）。

合成复现：

```text
refusal with destination via 127.0.0.1: PASS
refusal with empty wire: PASS
```

也就是：如果 blocked 目标通过 `127.0.0.1`（而不是 `localhost`）被请求，或者通过 proxy 发出一个被 proxy 拒绝的 CONNECT/外部 URL，`requests` 仍为空，`_assert_refusal_proof` 会通过。该 helper 的“never contacts blocked loopback”只覆盖了 source path 和 localhost host 两种形状，不覆盖 destination path 本身、127.0.0.1 目标或 proxy 侧尝试。

### 6.4 控制 proof 的 HTTP 计数/状态 false positive

`_assert_control_proof` 第 767–788 行：

- 只用 `any(...)` 检查 source/destination 是否存在，不检查数量；
- `wire` 行来自 `Peer.record` 第 498–503 行：`(method, Host, path, Sec-Fetch-Dest, proxy_token)`，**没有 HTTP status**；
- `reply()` 第 484–496 行发送 status，但不记录；
- 第 786–788 行只要求存在 source/destination 且所有行有 proxy token。

合成数据中重复的 source/destination 行可以通过；例如两个 `/redirect`、两个 `/blocked` 仍 PASS。也就是说“错误 HTTP 计数”没有防护：重复、额外请求或错误 status 不会被该 helper 发现；它只证明路径出现过，不证明恰好一次或状态正确。

### 6.5 晚脚本 barrier：控制路径 PASS，blocked 路径 FAIL

`page_barrier` 只出现在：

- 第 362 行初始化；
- 第 536 行 `/page-barrier` 设置；
- 第 869 行 `successful_control` clear；
- 第 872 行 `successful_control` wait。

blocked/refusal 分支第 917–929 行没有 clear/wait。对于 `page subresource`，blocked 分支：

- URL 是 `http://127.0.0.1:port/page`，不在 `localhost` ban 上；
- `_navigation` 进入 `_handle_navigate`，最终 `bridge.send` 调真实 queue；
- 因为 `SKIP_DOMAINS={'localhost'}` 非空，`browser_command_policy_refusal` 在 `uuid.uuid4()` 前拒绝；
- 页面根本没有加载，`/page` 的晚发 script 根本不会请求；
- `observed` 为空；`_assert_refusal_proof` 通过。

所以：

- **允许路径的晚脚本 barrier**：源码存在，PASS（静态）。
- **blocked 路径的晚脚本 barrier**：FAIL。空 wire 证明的是 queue-wide refusal，不是“晚发子资源被浏览器策略阻断”。
- README 第 70 行自己也写明：nonempty ban 的零请求来自“no command being delivered”，不是 selective per-hop interception。

### 6.6 缺失通知与一次 batch 错路由

- `_FixtureBridge.poll` 第 387–402 行直接调用 `get_pending_commands`，没有调用 `wait_for_commands`/`wait_for_commands_async`，也没有检查 `_notify`。因此新视觉 fixture 不会发现 `send_browser_command` 中 `_notify.set()`（第 107 行）缺失；它只会在 extension 自己下一次 poll 时取到命令。
- 现有 `tests/browser/test_browser_async_poll.py:113` 的 `test_enqueue_wakes_awaiter_cross_thread` 覆盖 `_wake_async_waiters` 的跨线程唤醒；但这是另一个测试，不是新视觉 fixture。
- `_TrackingCommands` 记录所有插入，`_assert_control_proof` 要求 `len(enqueued)==1` 且 queued client/owner 等于 attempt；如果 batch 中插入了第二条错误命令，会因长度或 identity 失败。现有 `test_browser_poll_admission.py:334` 覆盖 batch 不丢剩余命令，`test_browser_skip_domain_dispatch.py:129` 覆盖错误 owner/并发 owner；但新视觉路径本身被 skip，实际执行仍 UNKNOWN。
- 结果 batch 的错路由：`bridge.poll` 第 393–398 行逐个 `resolve_command`；错误 owner 的 result 会被 `resolve_command` 拒绝，但测试没有断言它被拒绝/计数；它只关心正确 receipt。新 fixture 没有专门的 batch 错路由 trace。

---

## 7. 另一个 visual fixture：可以未隔离启动浏览器

确认路径：`tests/browser/test_browser_skip_domain_chromium.py`（单数，blob `813b139...`，SHA-256 `ddd33d...`）。

- 第 18 行：`pytestmark = pytest.mark.visual`。
- 第 22 行：`test_blocked_policy_never_dispatches_chromium_and_empty_policy_recovers`。
- **没有 `pytest.skip`**。
- 第 66 行：`ensure_chromium_env()`（使用真实环境，没有 child env 白名单）。
- 第 67–72 行：

```python
with sync_playwright() as playwright:
    browser = playwright.chromium.launch_persistent_context(
        str(tmp_path / 'profile'), channel='chromium', headless=False,
        executable_path=headed_chromium_executable() or None,
        args=['--headless=new', f'--disable-extensions-except={extension}',
              f'--load-extension={extension}'])
```

这条路径没有：

- Landlock/seccomp/网络命名空间；
- `--proxy-server` / `--proxy-bypass-list`；
- `--host-resolver-rules`；
- `--disable-background-networking` / `--disable-quic` / WebRTC 限制；
- child environment 白名单；
- OS 级 AF_UNIX/FD/io_uring 隔离。

选择条件：`Makefile:287` 运行 `$(PYTEST) $(PYTEST_BASE) -m visual`；`playwright` 是 test/dev 依赖（`pyproject.toml:143-144`、`210-211`）。`tests/conftest.py` 没有全局 visual skip；第 1529 行的 `pytest_collection_modifyitems` 只给无 marker 的测试自动加 `unit`，不会跳过 visual。只要 Playwright 和 Chromium/Chrome 可用，`-m visual` 就会选择并启动它。它是当前 HEAD 存在的文件；checkpoint 只改了复数目标文件，没有修这个单数 fixture。

它只用 `requests == []` 观察本地 peer（第 104 行），没有观察 external egress；`proxy_requests` 也不存在。因此即使 blocked policy 的目标请求为零，也不能证明浏览器没有外部网络访问。

另外，`tests/conftest.py:2128-2159` 的通用 `browser` fixture 也会 `launcher.launch(headless=True, args=['--no-sandbox', '--disable-gpu'])`；它是所有 visual 测试可用的第二条未隔离浏览器路径。它会在 Playwright/浏览器不可用时 skip，但不会建立网络/IPC 隔离。

---

## 8. 残余风险：false-positive / false-negative 与 OS/IPC 前提

### 8.1 False-positive（测试通过但不足以证明安全）

1. `_assert_refusal_proof` 忽略 `destination`；`127.0.0.1` 上的 blocked destination 请求、空 wire、proxy 拒绝的 CONNECT/外部请求都可能通过。
2. `_assert_control_proof` 用 `any` 而非精确计数；重复/额外请求、错误 status 不影响通过；`Peer.record` 根本不记录 HTTP status。
3. 控制 proof 用字面量 `'real-queue-id'`，不验证 UUID；错误但彼此相等的 client/owner 也可通过 helper。
4. blocked 的 page subresource 在 queue 层被拒绝，空 wire 被当作“never contacts”，实际没有触发晚发子资源；`page_barrier` 只在允许控制中 wait。
5. AST 启动器检查可被 main 前执行、Assign/Try/Class/函数调用、动态 import、`exec`、名称重绑定绕过。
6. 直接 `--sandbox-chrome` 只有 AST 检查，没有运行时退出码/stderr trace。
7. 单数 visual fixture 只观察 loopback peer，没有观察 external egress；通用 conftest `browser` fixture 直接 `--no-sandbox` 启动 Chromium。
8. 视觉 fixture 的 alias identity 断言和 refusal/control 路径在 skip 之后，执行上的“pass”不能从当前 checkpoint 得到。
9. 29 向量测试没有 `len(VECTORS)==29`、ID 唯一性检查，且读工作树文件；删行/改工作树可静默改变覆盖。

### 8.2 False-negative（实际可能安全/未验证但测试失败或无法观察）

1. 实际 launcher 的 `--sandbox-chrome` 分支是常量拒绝；实际 blob 只有一个 `__main__`，没有 `os.system`/fork/exec/动态 import。当前文件静态上是安全的，但没有运行时 trace。
2. 生产 refusal 路径在 `uuid.uuid4()` 前返回，确实没有 queue UUID；fixture attempt ID 是独立的，不应被误判为生产 ID。
3. canonical/generated matcher 的 29 个返回值精确一致；实际 visual control 若运行会使用生产 `uuid.uuid4()`，但 helper 的字面量没有利用它。
4. 现有 async 通知测试 `test_enqueue_wakes_awaiter_cross_thread` 覆盖 `_wake_async_waiters`；新 fixture 不覆盖 `_notify`，这是覆盖缺口，不必然是产品缺陷。
5. 当前环境 `unshare` 失败，严格 no-network pytest/syscall self-test 是 UNKNOWN；不能据此推断产品失败。

### 8.3 需要的 OS/IPC 前提

在允许任何真实 Chromium 运行前，至少需要：

- **网络**：destination-IP allowlist，而不是 Landlock 的 port-only；或空网络命名空间/无路由；阻止 DNS、preconnect、QUIC、WebRTC、代理绕过。仅 loopback proxy + Chrome flags 不是 OS 级隔离。
- **IPC/FD**：关闭或拒绝 AF_UNIX connect/send、`SCM_RIGHTS`、继承/传入 FD；处理已在运行的 io_uring ring；验证 seccomp native/x32/i386 ABI；进程/命名空间/cgroup 隔离。
- **浏览器启动**：真实的 filter-to-Chrome wrapper（应用 Landlock/seccomp 后再 exec Chrome），而不是当前会 `SystemExit` 的 fake launcher；child env 白名单；新鲜 profile；不含真实凭据。
- **浏览器策略**：真正的 before-wire fence，覆盖 initial classifier、redirect、subresource、service/shared worker、WebSocket/WebTransport、已有 worker、browser restore/crash；每个请求绑定 command/owner/client/policy generation；策略更新和取消可撤销。
- **证据**：真实 UUID/receipt、精确 HTTP 计数/status、blocked 路径的晚资源 barrier、两个并发 owner、错误 owner 的 result batch 拒绝、notification/wakeup trace，以及外部隔离 verifier 的独立通过记录。

---

## 9. Claim 对照表

| 候选主张 / 检查项 | 判定 | 证据 |
|---|---|---|
| 精确 Git blob 与哈希 | **PASS** | 上表；`git hash-object` 等于 `ls-tree` |
| 三份目标文件语法 | **PASS（静态）** | 两个 `ast.parse` OK；fixture `json.loads` OK |
| 29 向量 exact canonical | **PASS（纯检查 29/29）** | 临时 canonical/generated 副本；无 test import |
| 视觉三场景 fail-closed | **PASS（静态 skip）** | `isolated_extension:618` 早于 `local_fixture:620` |
| 直接 `--sandbox-chrome` 源码拒绝 | **PASS（静态）** | `_launcher_arguments:209-210` 无条件 `SystemExit` |
| 直接拒绝运行时 trace | **FAIL / UNKNOWN** | 只 `Path(__file__).read_text` + AST；无 subprocess |
| AST 纯解析、不执行源码 | **PASS** | `ast.parse`，无 exec/eval |
| AST 检查能证明 only constant refusal | **FAIL** | 8 个合成 mutant 通过；main 前/Assign/Try/Class/重绑定 |
| 实际文件只有一个 `__main__` | **PASS（静态）** | AST 扫描：第 215 行一个；probe 第 235 行一个 |
| 所有队列别名 identity | **PASS（静态已知四个）/ UNKNOWN（执行）** | 四个模块已 patch；assert 在 skip 后 |
| fixture attempt ID 先于 queue 且独立 | **PASS（源码）/ UNKNOWN（执行）** | `next_attempt_id:365-367`、`send:369-380`、`expected:916` |
| 生产 UUID 与 fixture ID 区分 | **PASS（源码）** | `_dispatch:87` 在 refusal 后；refusal 无 UUID |
| control proof 的“real queue id”是 UUID | **FAIL** | 字面量 `'real-queue-id'`；无格式检查 |
| 三重 trace | **PARTIAL（源码）** | attempts/enqueued/claimed/wire/settled 存在；visual skip |
| blocked 晚脚本 barrier | **FAIL** | barrier 只在 `successful_control:869-872` |
| 缺失通知覆盖 | **FAIL / UNKNOWN** | fake poll 直接 `get_pending_commands`；无 `_notify` 断言 |
| 一次 batch 错路由覆盖 | **PARTIAL** | wrapper 记录插入；现有 batch/owner 测试；visual 未执行 |
| truthy indeterminate | **PASS** | exact string `_assert_expected_decisions`；29/29 |
| 错误 HTTP 计数/status | **FAIL** | `any`、重复行通过；`Peer.record` 无 status |
| 另一个 visual fixture 未隔离启动 | **FAIL（已确认路径）** | 单数文件无 skip；`:66-72` launch |
| 安全文档不声称浏览器隔离 | **PASS（文档诚实）** | README 第 5–12、49–66、121–154 行；probe main 拒绝 |
| 当前产品已合并/已上线 | **FAIL** | HEAD `2f0718`；checkpoint 非祖先；三个路径不在 HEAD |
| pytest/syscall/Chromium 运行 | **UNKNOWN** | 未运行；`unshare` 失败 |

---

## 10. 最终判断

`aa0f1f1c585b78f2bcaace3c0a7c335b499b2815` 是一个**静态加固候选**，不是可报告的真实浏览器绿测：

- 29 个向量确实精确匹配 canonical/generated，truthy indeterminate 已被 exact-string 断言修复；
- 视觉 fixture 静态 fail-closed，直接 `--sandbox-chrome` 源码分支常量拒绝；
- 但 AST 启动器检查可被多种合成 mutant 绕过，直接拒绝没有运行时 trace；
- 队列 alias 的 identity 断言和 fixture attempt ID 都在 skip 之后，执行上未验证；
- 控制 proof 不验证 UUID，也不验证精确 HTTP 计数/status；
- blocked 分支没有晚脚本 barrier，空 wire 只是 queue-wide refusal；
- 单数 `tests/browser/test_browser_skip_domain_chromium.py` 可以在 `-m visual` 下未隔离启动真实 Chromium。

因此本报告不能用于声称：已上线、浏览器测试通过、全网隔离、所有 skip_domains 语义已在浏览器中验证，或未来新 blob 也安全。需要新的精确 checkpoint、真实 filter-to-Chrome wrapper、外部 OS/IPC verifier 和实际受控运行，才能改变这些 **UNKNOWN**。

没有修改任何产品文件、作者或许可证；`git status --short` 为空。
