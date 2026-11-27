# Paper 3：ToFu checkout、运行接口与隔离边界（2026-11-27）

## 范围与证据等级

这是供同 owner 的 `parallel-restored` 负责人核对的技术盘点，不是实验结果、资源授权或 release 承诺。**源码/静态合同**以下述 Git 快照为准；**本机观测**仅指明确列出的只读 Git、`command -v`、客户端版本和 Python 发行包元数据输出；**转述**仅指委托中关于 registry 的说法。没有运行模型、服务、实验、benchmark、容器、VM 或真实不可信代码，没有访问密钥或对方项目。未修改生产源码或对方文件；本报告和其 checkpoint 是本任务允许的持久写入。

## 1. 版本与归属：观测值，不是发布声明

2026-11-27 **06:38:57 UTC** 的 Git 元数据观测：

| 对象 | 结果及边界 |
|---|---|
| 平台登记的 canonical root（同时用 `git rev-parse --show-toplevel` 核对 Git 顶层） | `/mnt/rangehow/github-recovery-2026-11/ToFu` |
| canonical checkout 分支 / HEAD | `main` / `8d52330cda1614a0ffd715941f26769d3e4c3ef4` |
| 本地 `refs/heads/main` | 同一时点为 `8d52330cda1614a0ffd715941f26769d3e4c3ef4`；这是可变引用，不是永久版本 |
| 本任务隔离 worktree | 初始为 detached `725f96af2d3701166d9d8cc30f5d83df688a18e6`；为阅读当前主线，在本 worktree 快进到上面的 `8d52330…`。下文路径和行号锚定该树，非 canonical 工作树中的未提交内容 |
| canonical 未提交状态 | `git diff --quiet --ignore-submodules --` 退出 **1**，有 tracked working-tree 差异；`git diff --cached --quiet --ignore-submodules --` 退出 **0**。未检查差异内容，未检查 untracked 文件；因此 canonical 实际工作文件不能被说成完全等于 HEAD |
| tag / 远端跟踪引用 | 当时没有本地 tag 指向 `8d52330…`；本地可见 `v0.19.2`、`v0.19.3`，不代表已查询远端或证明任何构建。`refs/remotes/origin/main` 本地缓存为 `f4b7c80597552d42986bfccacb29196937515eb1`，未 fetch，不能代表此刻远端 |
| 仓库版本文本 / 环境中的发行包元数据 | `VERSION:1` 为 `0.19.4`；本任务 `python3` 的 `importlib.metadata` 读到 `tofu-agent=0.19.3`，元数据位于 canonical `.venv/lib/python3.12/site-packages`。`tofu-agent` 命令**不在本次 PATH**。这只是版本标识与安装元数据，并非 Git SHA、release 发布凭证，也不证明实际执行导入同一源码（项目 `AGENTS.md:59-70` 另提示 `PYTHONPATH`/venv 桥接风险） |
| 正在线上运行的服务或已部署镜像版本 | **未知**：没有连接或查询任何服务，checkout 和已安装元数据都不能证明服务当前版本或已重启 |

主线在盘点中从 06:07:07 UTC 的 `9d7687896917306446133ab0c0bfd5d6a3703351`、06:35:59 UTC 的 `e18d05c55ebdf7c83875ed088b1873dd735ae4bc` 前进到上表 SHA；后一次快进涉及浏览器源码/文档及其测试和 `tests/storage/test_native_task_terminal.py`，不影响本文引用的已核对接口。本文不声称后续 `main` 没有变化。

## 2. Paper 3 可考虑的实际接口（静态源码/合同；下述调用均**未执行**）

1. **已有论文写作 pipeline，不是新实验沙箱。** 在授权的 ToFu 快照内，`scripts/document_pipeline.py:307-350` 提供 `run <paper_dir> [--draft main.tex] [--workdir DIR] [--writer-model M] [--endpoint URL] ...`；`docs/DOCUMENT_PIPELINE.md:37-75,854-885,942-967` 定义 brief/dossier、十一阶段、门禁、产物和跨项目使用。纸面上用独立、获授权的 paper/work/output 目录及自己的 `document_brief.json`、`dossier.json` 和草稿即可接入；默认 workdir 是 `<paper_dir>/.pipeline`，成功输出 PDF、`source/`、`manifest.json` 等，退出 0/2/1 分别对应交付、门禁或部分已测失败、设置/基础设施失败。`lib/longform/documents/pipeline.py:2370-2400` 是真实 workflow 入口。**会写文件**，包括 preflight 的 mkdir/写入/fsync/rename/unlink（`lib/production/deliverable_launch.py:371-395`），交付会删除并重建输出中的既有 `source/`（`lib/longform/documents/pipeline.py:2157-2194`）。模板新鲜度、文献/引用检查及模型调用会使用网络；应先核对目标目录与成本，不能对既有论文工作区盲跑。
2. **模型路由的认证缺口需由对方先核实。** 论文 CLI 默认 endpoint 是本机 `/v1/chat/completions`（`scripts/document_pipeline.py:312-319`）；`scripts/document_pipeline.py:73-75,252-280` 使用的桥在 `evaluations/slides_bench/llm_bridge.py:48-60` 只显式发送 Content-Type，没有 Bearer 头注入参数。受认证保护的服务不能假定能直接调用；`--owner-user-id` 也不是 bearer 凭据。实际服务策略未知，不建议降级或绕过认证。
3. **Agent 单次调用 / 嵌入。** `README.md:237-267`、`tofu_agent/cli.py:132-196` 提供 `tofu-agent run`，接收任务文本/文件、`--cwd`、model-routing、工具选择、timeout、trajectory 和输出路径，返回包含 `ok`、状态、内容、usage、错误及可选轨迹的 JSON；退出 0/2/3/4/5/6 的含义见同一 README。示意结构是 `tofu-agent run --task-file <owned-task-file> --cwd <owned-workspace> --model-routing-file <authorized-config> --timeout-s <seconds> --trajectory tofu-native --output <owned-result.json>`；它会调用模型及可能使用工具，此处只是说明，不是本次命令。默认 `--tools '*'` 包含项目文件和 shell，**无人值守写工具可无需人工确认地运行**；`--cwd` 不是安全沙箱。`docs/DEVELOPER_RUNTIME.md:73-107,189-199,372-382` 另提供 `AgentRuntime.local(...)` 的同步/异步嵌入以及 local 与 remote principal 的差别；`--tools none` 只能按源码理解为关闭可选工具标签，不能单凭名称证明隔离。
4. **HTTP API（两种不同部署）。** 独立 sidecar 源码声明 `POST /api/v1/agent/run`，输入 `messages` 等，可同步、SSE 或 async 返回 task ID；设置 token 时需要 Bearer，tokenless 自动模式限 loopback；任务与幂等记录是进程内、重启不持久（`docs/DEVELOPER_RUNTIME.md:247-319,333-340`；路由和认证实现 `tofu_agent/server.py:414-445,634-707`）。完整应用则使用 `POST /api/v4/agent/run`，程序化调用按实际部署需要合适身份与 `agents:run` scope，结构化 model identity、messages、config、预算等见 `docs/contracts/HEADLESS_API.md:54-82,85-143,762-805`、`routes/api_v1/agent_run.py:270-287`。真实 HTTP 调用会提交任务并可能付费、用网络/工具；先由对方在自己的 scope 核实部署、scope、项目权限与预算。源码合同不是连接性或授权证明。
5. **静态兼容性风险，未经运行验证。** 当前 Python SDK agent 资源使用 `/api/v1/agent/run`，transport 无条件改成 `/api/v4/`（`clients/python/tofu_sdk/_agents.py:31-47`、`clients/python/tofu_sdk/_protocol.py:73-76`、`clients/python/tofu_sdk/_sync_transport.py:37-40`）；TypeScript 也有改写（`clients/typescript/src/transport.ts:60-67`）；sidecar 源码原生路由是 `/api/v1/agent/run`（`tofu_agent/server.py:634-635`）。故该快照 SDK 直连未做路径适配的 sidecar **可能不匹配**，不要仅据 README 假设兼容。另 `README.md:173-185` 的请求内 `provider` 示例与 `tofu_agent/server.py:581-586` 拒绝 `provider` 的代码不同；以双方固定版本的真实契约和获授权的隔离验证为准。
6. **质量检查与离线比较。** `docs/PAPER_QUALITY.md:3-8,21-46,72-85` 的 `paper_check`、`paper_review`、`paper_scaffold` 是逻辑只读工具：review 是确定性 dossier，不是独立模型审稿；PDF 检查可能制作有界临时副本并调用 poppler。`benchmarks/research_quality_compare.py:91-145` 可消费独立审核的配对 JSON 及可选 manifest，计算描述性质量/成本/人工投入；不调用模型或执行实验，但 `--output` 会写报告。`docs/RESEARCH_EVALUATION.md:29-55,56-107` 要求匹配任务、语料、模型和预算，保留失败，明确该程序不能认证外部证据或证明论文优越。
7. **benchmark 与版本固定。** `evaluations/swebench/README.md:1-40` 和 `evaluations/benchmark_catalog.json:1-32` 有 Harbor 适配器、SWE-bench Verified 与 Terminal-Bench 2.1 的数据集摘要、任务锁和次数；`evaluations/swebench/constants.py:12-24` 固定 Harbor 源码 commit 与 SWE-bench 包版本。这些是静态定义而非已运行成绩。即使 `--dry-run`，`evaluations/swebench/harbor_runner.py:555-605,751-779` 仍创建运行目录并写 manifest；未在本次执行。按同等任务、输入、模型/provider、harness/SHA、镜像摘要、种子、次数、预算、资源、失败轨迹和指标设计配对；registry 存在本身不等于 Paper 3 的现有实验可以原样复用。
8. **项目工具链是声明而非资源分配。** `docs/PROJECT_TOOLCHAINS.md:26-104`：每个项目自己在根目录声明 `tofu.toolchains.json`，Worker/项目命令注入 PATH；缺失安装会跳过，malformed 声明会拒绝，安装是有副作用的显式操作。项目负责人可在其 scope 只读核对 `python3 -m lib.project_mod.toolchains --project <own-project-root> status`；本文未访问对方配置，也不假设 TeX、GPU 或任何远程目录可用。

## 3. 隔离与资源：有源码候选，未证实可用替代

- **普通 worktree ≠ OS sandbox。** `docs/contracts/TOOL_EXECUTION_POLICY.md:1346-1360` 明说命令仍以服务器用户的文件权限运行，动态路径/脚本不受文字检查的完整约束；同文 `:173-178` 明说 shell URL 检查不是网络沙箱。`lib/project_mod/portable_sandbox.py:228-274` 的可选 bwrap 包装只读绑定主机根并 `--share-net`，失败/无可用后端时可能原样返回命令；不能当成机密或网络隔离证明。`docs/ENVIRONMENT_PROVIDERS.md:282-289,316-318` 也说通用 POSIX job runner 不是不可信代码沙箱，实验 smoke/pilot 仍受准入约束。
- **实验 VM 的静态实现：** `docs/ROOTLESS_VM_SANDBOX.md:1-60,65-82,180-218,219-244` 描述 rootless QEMU TCG、私有 qcow2 overlay、user/net/PID namespaces、chroot、零能力、`no_new_privs`、seccomp、默认网络约束和 Harbor 适配；`rootless_vm/session.py:144-171,191-213,689-732` 是实现证据。它是分层防护而非 QEMU 漏洞免疫；具体低层 spec 可显式关闭部分要求，而且显式 loopback 转发可以产生受限 NIC，不能把所有配置笼统称为无网络。`rootless_vm/project_command.py:1-6,121-144` 与 `docs/ROOTLESS_VM_SANDBOX.md:97-107` 的私有 jail 命令端口不是已准入的模型工具；每进程限额也不是进程树总资源保证。
- **本次本机只读探测：** Python `3.12.2`，Git `2.43.0`，Node `v22.6.0`；Docker **client** `27.2.0`，`bwrap 0.9.0`，`unshare` util-linux `2.39.3` 在 PATH；`qemu-system-x86_64`、`qemu-img`、`harbor`、`tofu-agent` 不在本次 PATH，Podman、firejail、nsjail、apptainer、singularity 亦不在 PATH。PATH 未命中不证明其他位置不存在；Docker 客户端和 bwrap 版本也不证明 daemon、内核 namespace、镜像、磁盘、网络策略、权限或隔离可用。本次不运行 `docker`/bwrap 容器、QEMU、Harbor 或模型；`rootless_vm` 的 `doctor` 本身会创建临时目录并真实启动 QEMU（`rootless_vm/qemu.py:350-413`），不符合本次只读边界。
- **结论：** 有 rootless VM 源码级候选，**没有已验证、可立即用于 Paper 3 的本地 disposable/sandbox 替代**；也不假定 GPU、远程路径、账目或旧 Sandbox857 可用。
- **registry 的证据等级：** 委托方转述其在 2026-11-27 通过 R13 实时读取共享 registry 得到 “No resources recorded yet”；本任务未独立读取该 registry。R13 对跨项目消息和资源注册的边界见 `docs/ROUTER.md:2654-2676,2686-2712`。**未在 registry 登记 ≠ 资源不存在，也 ≠ 对任何资源已有授权。** 同 owner 的 agent 消息是非人类上下文，不授予权限。

## 4. 可复现的只读核验与下一步

以下是本次实际采用的只读检查形状；结果会随时间和 PATH 变化。无需读取任何密钥：

```sh
# canonical checkout、动态 main、隔离工作树及本地 tag
C=/mnt/rangehow/github-recovery-2026-11/ToFu
date -u +%Y-%m-%dT%H:%M:%SZ
git -C "$C" rev-parse --show-toplevel
git -C "$C" symbolic-ref --quiet --short HEAD
git -C "$C" rev-parse HEAD refs/heads/main
git rev-parse HEAD
git tag --points-at 8d52330cda1614a0ffd715941f26769d3e4c3ef4
git for-each-ref --format='%(refname:short) %(objectname)' refs/tags
git rev-parse refs/remotes/origin/main
git -C "$C" diff --quiet --ignore-submodules --; printf 'tracked-diff-exit=%s\n' "$?"
git -C "$C" diff --cached --quiet --ignore-submodules --; printf 'index-diff-exit=%s\n' "$?"
# 发行包元数据和工具存在性；不是功能或隔离测试
PYTHONDONTWRITEBYTECODE=1 python3 -c 'import importlib.metadata as m; print(m.version("tofu-agent"))'
for x in docker bwrap unshare qemu-system-x86_64 qemu-img harbor tofu-agent; do command -v "$x" || echo "$x: not on PATH"; done
python3 --version; git --version
for x in node bwrap unshare docker; do if command -v "$x" >/dev/null 2>&1; then "$x" --version; fi; done
# 源码行号随固定 SHA 查看，不执行代码
git show 8d52330cda1614a0ffd715941f26769d3e4c3ef4:scripts/document_pipeline.py | nl -ba | sed -n '307,350p'
git show 8d52330cda1614a0ffd715941f26769d3e4c3ef4:rootless_vm/project_command.py | nl -ba | sed -n '1,8p;121,144p'
```

本次输出分别为 canonical root/`main`/`8d52330…`，隔离 HEAD `8d52330…`，无指向 HEAD 的本地 tag，tracked diff exit 1、index diff exit 0；Python 元数据 `0.19.3`；工具结果及版本见上一节。`git show` 读取的是固定 Git 对象，不证明运行态。

**交接后最小步骤（由对方在自己的 scope 完成）：**

1. 在不动原论文及旧环境的前提下核实自己的 canonical root、固定 ToFu commit/镜像摘要、实际安装来源及构建/线上版本；独立评估本报告列出的 SDK/sidecar 和论文 CLI 认证差异，切勿仅凭包号或 `main` 认定兼容。
2. 先以对方权限只读确认 paper 输入、现有 pipeline、输出路径与 `tofu.toolchains.json`、授权和预算；保留原数据与失败结果，不迁移/删除 Sandbox857 数据作为默认动作。任何服务、模型、下载、付费或新资源先取得覆盖该具体操作的授权。
3. 明确实验威胁模型、资源/网络和 secret 不进入 guest 的要求；在独立授权、可废弃的目标环境中，先验证 QEMU 镜像摘要、目录权限、namespace/seccomp、资源上限、网络与清理，再考虑运行 opt-in preflight/单个无真实不可信输入的试验。若无法证明隔离或成本边界，停止；不把 worktree、Docker CLI、bwrap 存在或空 registry 当作替代证明。
4. 冻结双方任务、环境、输入、模型/工具版本及预算，独立复核参考、指标和证据真实性；只有随后真正运行并留存 receipts 才能报告可用性和成绩。
