# 按稿复核：模型覆盖、硬件实际使用与仍欠证据（针对 `41e08c13a3` 报告与 ToFu 内部证据）

- 复核对象：ToFu 仓库 `reports/knowledge_manuscript_model_resource_audit_20261225/REPORT.md`
  - 提交：`41e08c13a3ac4ca62d706e831040bfea2e88c819`（`2026-12-25 13:06:47 +0800`，`docs(audit): tighten §10 per f900 independent review`）
  - blob：`225636d107b77b52865dd30ca8b522c5bf427088`；文件 sha256：`a311724044ef64c6e6c30c93a598154251a4818f77f7f6f0654749d6bc01a4d0`；622 行
  - 该报告在本复核工作树合并 `main` 后的 blob 逐字节一致：初始合并 `a900217b78` → `43338b0220` → 补版本对照前再次合并 `main = 9a5269f1b8`（合并提交 `a1386835d7`）→ 独审8c7c 修订保存前再合并 `main = e937326367`（合并提交 `90ed28f43c`）；`git diff 41e08c13a3 HEAD -- reports/knowledge_manuscript_model_resource_audit_20261225/REPORT.md` 为空。
- 复核工作树：`/mnt/rangehow/github-recovery-2026-11/.tofu-worktrees/7fbed8cffe2bf2bb/asgn-dbc868c0f76e`，分支 `worker/asgn-dbc868c0f76e`。报告从 git 对象只读读取并另存 `$TMPDIR` 只读副本（`mktemp -d`）；未写 `knowledge-restored` 或任何其他项目。
- 证据标签（全文据此区分来源与等级）：
  - `[本次实核]`：本次在 **ToFu** 或**本机共享模型目录/主机**只读直接测得（命令见 §7）。
  - `[报告-基线]`：报告对 `knowledge-restored` 基线 `e1b87bb`（`2026-12-23 11:10:03`）的审查陈述；本次**未访问** `knowledge-restored`，不冒充独立复核。
  - `[报告-delta]`：报告 §1.1 记录的 `e46d2b9`（`2026-12-25 09:00:39`）现场推进。
  - `[报告-复核]`：报告 §10 在 `a870700`（`2026-12-25 11:01:26`）的只读复核（含 `41e08c13a3` 收紧）。
  - `[负责人回报]`：Knowledge 负责人通过本次任务转达的稿件/提交状态（`368432c4`、`1d9f226c`）；**不是本次实核**——本次未访问 `knowledge-restored`，未读取这两个提交的 diff/blob，未运行其校验器。
  - `[独审8c7c]`：独立审查 8c7c 转达的观测（`datasets/` 下有 HotpotQA fullwiki 与 SQuAD Arrow 缓存）；本次未复查该目录，不等同本次实核。
  - `[欠]`：报告未给证据，或本次无法/未复核。
- 边界（按任务约束执行）：**未访问 `knowledge-restored` 或其他项目；未外查训练/集群/网页/供应商；未查数据库；未训练、评估、部署、付费或外传；未加载模型权重**（权重仅按目录、`.safetensors` 字节数与 `config.json` 统计；符号链接目标为 HF 内容寻址 blob 名，未重算大文件哈希）。本机共享模型目录只做只读 `stat`/`find`，不属其他项目树。负责人回报的 `368432c4`（B）与 `1d9f226c`（C）未读取、未实核。本次修订只用已有材料核对本文件与 git 净差，未重新探测设备/目录、未访问外部或其他项目、未训练。

> 结论先行：本复核能**独立复现**的只有 ToFu 内报告本身与 ToFu 锁存的 Qwen 模型缓存、以及本机模型目录/主机的只读存在性；三篇稿件的 run 级数据、GPU 逐 run 归属、原集群与 `knowledge-restored` 当前状态均属 `[报告-基线]`/`[报告-复核]` 或 `[欠]`，**不是**本次直接核实。报告正文以 `e1b87bb` 为主、§1.1 补 `e46d2b9`、§10 再补 `a870700`；阅读时不能把这三层时点混成一个“当前”。**Knowledge 负责人回报 `368432c4`（B 改 `244=229+15`、`196=98 resolved cells×2 arms`、`7B primary 12 + extended 12` 另列）与 `1d9f226c`（C fix3 后仍待 fix4）另列 §9，均为未实核的负责人回报；旧 `442` 仅保留为 `41e08c13a3` 历史报告所记的 `e1b87bb` 稿件自述（非已复算事实；见 §10），不得当作现稿。`368432c4` 的 `244=229+15` 中 229/15 模型归属未实核、`196=98 resolved cells×2 arms` 即使成立也是臂级评估记录（非 196 个训练 run；报告 §10.3 记 `scored_pairs.csv` 唯一 7B 路径仅 12 个）、`7B primary 12 + extended 12` 是冻结路径口径（并集 24 路径，非 24 个已核实 run）。**

---

## 1. 证据基线（本次只读核对）

| 项 | 数值/结果 | 证据 |
|---|---|---|
| ToFu 复核基线（本文件提交前） | 初始合并 `a900217b78dddcd87311348529fe45054485c366`（`2026-12-25 13:36:01 +0800`）→ fast-forward `43338b022024466dec00ecee5565d5d41f0d4b7e`（`13:44:15`）→ 补版本对照前再次合并 `main = 9a5269f1b8d94c36d6a0d8d82b383e1a715ce960`（`13:57:04`），合并提交 `a1386835d7ac3a1745c38d9a9a3698f7aab16aa5`（`13:59:35`）→ 独审8c7c 修订保存前再合并 `main = e9373263677ad5dbc6a93c39121a7abcd3534f51`（`14:23:33`），合并提交 `90ed28f43c09d1cf8d7763d5425c05c19789987c`（`14:25:24`）；`REPORT.md` 未变 | `[本次实核]` |
| 报告提交/文件 | `41e08c13a3`；622 行；sha256 `a3117240…` | `[本次实核]` |
| ToFu 跟踪的 `reports/` 文件（基线 `a900217b78`/`9a5269f1b8` 时，新增本文件前） | 仅 `reports/knowledge_manuscript_model_resource_audit_20261225/REPORT.md`；ToFu 跟踪文件中**没有** `gpu_probe` / `gpu_env` / `probe_7b_capacity` 等工件；main 后续新增的 `reports/training_resource_observability_20261225/REPORT.md` 不属本次修改/核对范围 | `[本次实核]` |
| ToFu `data/mcp-cache/huggingface/hub`（非 git 跟踪，ToFu 本地数据） | 5 个 Qwen 快照：仅 `Qwen2.5-1.5B`、`Qwen3-0.6B-Base` 有 `model.safetensors` 权重；`Qwen2.5-3B`、`Qwen2.5-7B`、`Qwen3-0.6B` **只有 `config.json`**（无 tokenizer、无权重） | `[本次实核]`，见 §5 |
| 本机共享模型目录 | `/mnt/rangehow/models`、`/mnt/rangehow/.cache/huggingface/hub` 中与三稿相关模型的权重字节数与报告 §3.2 一致（节选见 §5.2）；`/mnt/dolphinfs` 不存在 | `[本次实核]`，见 §5 |
| 当前主机 GPU | `/proc/driver/nvidia/gpus` 枚举 **7 张 RTX 3090**（BDF 与报告 2026-12-21 探针一致；UUID 含报告示例 `GPU-bf72…`、`GPU-6a36…`）；`nvidia-smi -L` 返回 `Failed to initialize NVML: Unknown Error`（rc=255），驱动模块 580.196.07 | `[本次实核]` |
| 报告所称最新 GPU 探针 | `reports/gpu_probe/20261221T100650Z.{json,log}`（2026-12-21 10:06Z）：`good3090`、7 设备、`cuInit=0`、7/7 matmul PASS，但 7 卡当时均被 python 进程占用的快照（归属未记录） | `[报告-基线]`；工件在 `knowledge-restored`，本次未访问 |

---

## 2. 按稿一：Know-A（`paper/main.tex` + `paper/sections/*.tex`）

稿件身份（`[报告-基线]` §1）：`paper/main.tex` 107 行、`\input` 7 个 section；标题 *Scale-Calibrated Sub-Kilobyte Document Addressing and Claim-Verified Abstention for Compact Retrieval-Augmented Systems*；`e1b87bb` HEAD PDF `bf718060…`，17 页。

### 2.1 模型覆盖

| 角色/用途 | 模型 | 覆盖与计数（报告） | 可用性（本次只读核对） | 实际执行证据 |
|---|---|---|---|---|
| 稠密/学习稀疏编码器 | `Alibaba-NLP/gte-multilingual-base`（768-d CLS；Matryoshka + 8-bit PQ + sparse impact head） | 现行稿附录 + `run_knowa_gen5_scale50k.py:411` / `run_knowa_gen6_addons.py:245` 指向 `/mnt/rangehow/models/gte-multilingual-base`（§2.1） | `/mnt/rangehow/models/gte-multilingual-base`：**610,753,338 B（0.61 GB）**；ToFu mcp-cache 无 | 仅见稿件/脚本引用；无 run 级证据 |
| 编码器（byte-matched / 2×2 / recite eval） | `BAAI/bge-large-en-v1.5`（1,024-d） | 附录；`run_byte_matched_addressing.py:221` 硬编码 HF snapshot `d4aa6901…`（§2.1） | HF hub `models--BAAI--bge-large-en-v1.5`：**1,340,616,616 B（1.34 GB）**；ToFu mcp-cache 无 | 同上 |
| 读者 + 跨族判官 | `Qwen/Qwen2.5-7B-Instruct` ↔ `meta-llama/Meta-Llama-3.1-8B-Instruct` | 本地 vLLM `127.0.0.1:8105/v1`（Qwen）与 `:8106/v1`（Llama）；`τ*=-0.125`/`-1.249`；`n_cal=60`/`n_test=240`；2,400-eval 5×2；300-QA gate；greedy `T=0, seed 42`（§2.1） | `/mnt/rangehow/models/Qwen2.5-7B-Instruct`：**15,231,271,888 B（15.23 GB）**；`Meta-Llama-3.1-8B-Instruct`：**16,060,556,376 B（16.06 GB）**；ToFu mcp-cache 无 | 脚本调用本地端点；**报告称当时未见运行中的 vLLM 服务**（§5） |

- **不再属于现行覆盖的历史数据**（`[报告-基线]` §2.1、§6 P3）：上一代 M8a `3B` news store 的冻结行 `paper/figs/data/m8a_gv_3b_row.json`、表 `paper/figs/tables/app_m8a_gv_3b_tab.tex`、`check_numbers.py` 52 行/55 处 `m8a`、旧 `paper/figs/data/models.csv` 的旧模型轨迹（`Qwen3-0.6B-Base` 195、`Qwen2.5-1.5B-Instruct` 51、`Qwen2.5-1.5B` 45、`qwen3-0.6b` 30、`Qwen2.5-3B` 15、`Qwen2.5-3B-Instruct` 1）。现行 Gen-3 稿不再声称这些 store 训练。
- “可用 vs 实际”：上述 4 个模型权重在本机共享目录可读（本次只读确认大小），但**可用 ≠ 已核实实际运行**；报告没有 Know-A 的 run 目录、日志或逐次调用计数。

### 2.2 硬件实际使用

- 报告可证的只有：读者/判官由**本地 vLLM HTTP 端点** `127.0.0.1:8105`、`:8106` 提供（§2.1）；报告当时“当前未见运行中服务”（§5）。
- **没有**记录 Know-A 使用何种 GPU 型号、几张卡、显存占用、UUID、服务器/容器、运行时间或每次评测的硬件归属 → **`[欠]`**。
- 当前主机只在总线级可见 7×RTX 3090（与报告机器一致），但 `nvidia-smi` 在沙箱中 NVML 初始化失败；不能据此断言 Know-A 当时/现在的 GPU 可用或占用。

### 2.3 仍欠证据（Know-A）

1. `[欠]` 读者/判官服务的 GPU/节点证据与模型身份证据（含 8105/8106 实际服务 `model` 字段日志、起止时间）。
2. `[欠]` 现行表格/数值到 raw run 的执行链：报告记 `paper/figs/check_numbers.py` 因删除 `sections/analysis.tex` 直接 `FileNotFoundError`（rc=1），`review/check_shipped.py` 6 failures（§6 P1）；且未提供 Know-A 的 run 目录级 digest。
3. `[欠]` M8a 3B 旧数据/表/校验器的处置决定（保留为历史、归档或删除），避免与现行覆盖混淆（§6 P3）。
4. `[欠]` 语料可离线重建：百万规模扫描依赖脚本现场 `load_dataset("hotpot_qa","fullwiki")`；原报告 §3.3 只查了 `hub/` 而称“本机 HF hub 无 hotpot_qa/squad 数据集缓存”，但 `hub/` 与 `datasets/` 是不同缓存位置：`[独审8c7c]` 在 `datasets/` 看到 HotpotQA fullwiki 与 SQuAD Arrow 缓存，**不能据 `hub/` 缺失断言无缓存**；但缓存存在也**不证明可离线重建**（脚本调用/config/切分/与原语料一致性未核，`data_rebuild` 版明确不是论文原语料，§3.3）。
5. `[欠]` 权重完整性哈希：本次仅核对字节数与 `config.json`，未重算 15–16 GB 权重 sha256；报告亦未做。

---

## 3. 按稿二：Know-B（`paper/allocation/main.tex`）

稿件身份（`[报告-基线]` §1）：`paper/allocation/main.tex` 579 行、自包含；标题 *When Excess-Loss Mixing Breaks Down: Finite-Corpus Reference-Model Collapse, Rolling-EMA Mirror Descent, and Allocation Trade-Offs in Knowledge Injection*；`e1b87bb` HEAD PDF `f9cd7470…`，14 页。

> **版本提示（详见 §9、§10）**：本节“231 + 15 + 196 = 442”是 `[报告-基线]` 对 `e1b87bb` 的历史事实〔**§10 范围澄清**：此处“历史事实”指原报告对旧稿自述的记录；`231+15+196=442` 及其拆分是 `e1b87bb` 稿件自述/基于论文文字的推断，不是已复算事实，冻结数据无 231/15/442 独立计数〕；按 `[负责人回报]`，`368432c4` 的 B 已改为 `244 = 229 + 15`、`196 = 98 resolved cells × 2 arms`、`7B primary 12 + extended 12` 另列（负责人回报未实核；`196` 即使成立也是臂级评估记录，非 196 个训练 run），**旧 `442` 不得当作现稿**。

### 3.1 模型覆盖

| 模型 | 稿件自述覆盖 | 本地冻结记录/口径（报告 §2.2、§10） | 可用性（本次只读核对） | 实际/缺口 |
|---|---|---|---|---|
| `Qwen3-0.6B-Base` | 231 runs（micro-allocation、3×2 decoupling、DWA、Kendall、K=3 multi-domain、N=1,000 Wiki；`e1b87bb` 历史自述） | `paper/allocation/data/` 中 **244** 个同时含 `DONE` 与 `MANIFEST.json` 的目录（交集=并集=244；`仅 DONE=0`、`仅 MANIFEST=0`）；其中 **84** 个 `model_path=/mnt/rangehow/models/Qwen3-0.6B-Base` | ToFu mcp-cache：**1,192,135,096 B（1.19 GB）**；另有 `/mnt/rangehow/models` 与 HF hub 同模型 | `[报告-基线]` 未把 244 个 manifest 逐项映射到 231 的自述计数；`[负责人回报]` `368432c4` 改为 `244=229+15`，但本次未核 229 的逐目录来源；`149` 个缺 `model_path` 不能推断归属 → `[欠]` 对账 |
| Google `Gemma-2B`（2.51B） | 15 runs（wide-bound DoReMi-Retention 等；`e1b87bb` 历史自述） | 244 交集中 **11** 个 `model_path=/mnt/rangehow/models/gemma-2b`；报告 §2.2 另称“gemma2b 相关 15 个 manifest”；149 个无 `model_path` 键 | `/mnt/rangehow/models/gemma-2b`：**5,012,363,872 B（5.01 GB）**；ToFu mcp-cache 无 | `[报告-基线]` 中 **15 vs 11 两口径未对齐**（相关 manifest vs `model_path` 命中）；`[负责人回报]` `368432c4` 取 15；149 个缺 `model_path` 不能推断为 gemma（目录数 ≠ 模型归属）→ `[欠]` 统一定义 |
| `Qwen2.5-7B` | 自述 `196 cross-scale macro cells`（`e1b87bb` 历史稿件自述；`[负责人回报]` `368432c4` 已改 `196 = 98 resolved cells × 2 arms`，见 §9；未实核，即使成立也是臂级评估记录而非 196 个训练 run） | 本地仅：`predictions_preregistered.csv` 108 行；`scored_pairs.csv` 98 行（94 decisive + 4 tie，全部 `model=Qwen2.5-7B`、`corpus=wiki200`）；`dispositions.csv` 108 行（94 scored + 4 tie + 10 unresolved_budget）；`primary30_dispositions.csv` 108 行（4 scored + 24 missing_pair + 80 unresolved_budget）。**98 行 × 2 臂 = 196 条评估臂**与原文 196 **仅数值吻合**，不是 196 定义/证明（§10.2）；同一 `scored_pairs.csv` 的 `run_dir_mix`/`run_dir_qa` 唯一路径仅 **12** 个（6 pair × 2 臂，报告 §10.3），196 条臂级行不能等同 196 次独立训练 | HF hub `models--Qwen--Qwen2.5-7B`：**15,231,271,888 B（15.23 GB）**；ToFu mcp-cache 仅 `config.json`，0 权重 | 244 个 DONE+MANIFEST 目录无任何 7B 记录；7B×wiki200 仅有冻结 CSV/既有集群结转（原集群未核）；7B×c200 记录为 not run；`[负责人回报]` `368432c4` 将 `7B primary 12 + extended 12` 另列（未实核；冻结路径口径，并集 24 路径，非 24 个已核实 run） |

- **7B 冻结路径（报告 §10.3）**：`primary30_dispositions.csv` 唯一路径 **12** 个（12 primary cells）；`scored_pairs.csv` 唯一路径 **12** 个（6 pair × 2 臂）；交集 **0**、并集 **24**。报告只做了本机 `[ -e ]`：**0/12、0/12 存在**；原集群**未核实**（不可以说“原集群没跑/数据缺失”，也不可把并集 24 当 24 个已核实 run）。`[负责人回报]` `368432c4` 的 `7B primary 12 + extended 12` 另列是稿件口径（未实核），不改变本机可达性/原集群未核实限制。
- **禁止相加**（报告 §10.4）：`244 + 12 + 12 = 268`、`244 + 196 = 440`、`196 + 12 = 208`、`231 + 15 + 196 = 442 runs`、`12 + 12 = 24 runs` 均非可用口径；`231+15=246` 与 `442` 拆分只是基于论文文字的**推断**。

### 3.2 硬件实际使用

- **稿件自述**（`[报告-基线]` §2.2，`main.tex:369`）：全部 442 controlled runs 在**单张 NVIDIA RTX 3090 (24 GiB)** 上执行；`batch 8`（K=2）/`9`（K=3）；BF16 compute + FP32 master + AdamW。（`442` 为 `e1b87bb` 历史报告口径；负责人回报 `368432c4` 已改，旧 `442` 不得当作现稿，见 §9。**§10 范围澄清**：以上为 `e1b87bb` 稿件自述，非已复算事实；`442` 的构成未定；若含 7B 结转，则“单张 3090”与冻结来源文字 `full 8×H200 nodes`（同源根 `h800_elastic`，原集群未核实）不一致）
- **冻结记录中的来源文字**：7B×wiki200 来源写 `full 8×H200 nodes`，队列/根标识 `root.shxs_training_cluster.hadoop-aipnlp.h800_elastic`（`status_report.md:56-57`；报告 §2.2/§10.3）。注意两处名称本身不一致（`8×H200` vs `h800_elastic`），且**原集群未核实**。
- **容量边界**（`[报告-基线]` §3.1）：2×24 GiB 分区不可容 7B（fp32 `min_gpus_at_24Gb_zero3=6`、bf16 `=5`；`arm_state_GiB` fp32 113.48 / bf16 56.74）。
- **结论**：`442` 是否包含 7B 结转/196 macro cells **未定**（报告 §2.2/§10.2 标“待核”；`442` 与 `231+15+196` 拆分均为 `e1b87bb` 稿件自述/论文文字推断，非已复算事实，见 §10）；若包含，“单卡 3090”表述与冻结来源文字 `full 8×H200 nodes` 不一致（同一来源路径写 `h800_elastic`；两者均为未核实的冻结文字，不是原集群硬件已证）；若不含，需给出 442 构成。**逐 run 的 GPU 型号/UUID 归属在报告中不存在 → `[欠]`**。

### 3.3 仍欠证据（Know-B）

1. `[欠]` `442 runs` 的统计边界与来源清单（`e1b87bb` 历史报告口径；`[负责人回报]` `368432c4` 已改为 `244=229+15`、`196=98 resolved cells×2 arms`、`7B primary 12 + extended 12` 另列，但未实核）→ 需按新口径核逐目录清单、模型归属与 `7B primary 12 / extended 12` 的边界。
2. `[欠]` `196` 的 cell 级证据与定义：本地只有 108/98 CSV 行；`[负责人回报]` `368432c4` 写 `196 = 98 resolved cells × 2 arms`，本次未核 `resolved cells` 与本地 98 行的一一对应。
3. `[欠]` 逐 run 硬件 provenance（3090 vs H200/h800_elastic；实际 GPU 型号需由调度记录而非论文文字证明）。
4. `[欠]` 7B 原集群核实：12 primary + 12 extended 冻结路径本机不可达；244 个 DONE+MANIFEST 无 7B；7B×c200 未跑；`/mnt/dolphinfs` 不存在（`[本次实核]`：`ls` 报 `No such file or directory`）；`[负责人回报]` `368432c4` 将 `7B primary 12 + extended 12` 另列，但未实核其与冻结路径定义是否一致；**原集群仍未核实**。
5. `[欠]` 语料原件：`c400`、`s500`、原 `wiki200` 缺失；`data_rebuild/data/wiki200` 明确不是论文原件（§3.3）。
6. `[欠]` Gemma-2B 的 15 vs 11 口径对齐（`[负责人回报]` `368432c4` 取 15；`model_path` 只直接命中 11，149 个缺 `model_path` 不能推断为任何模型）；244 DONE+MANIFEST 之外的 4 个空目录 + 1 个语料目录只是旁证，不能混入 244（§10.1）。
7. `[欠]` Know-B 数值校验链：`paper/allocation/scripts/check_numbers.py` rc=1（`CHECK FAILED ... prereg: main.tex does not state the >= 0.90 bar` 等）；`check_shipped.py` 6 failures（§6 P1）。

---

## 4. 按稿三：Know-C / ULP-Scope（`paper/mechanism/main.tex`）

稿件身份（`[报告-基线]` §1）：`paper/mechanism/main.tex` 637 行、自包含；标题 *ULP-Scope: Diagnosing Silent BF16 Extraction Collapse, Preventing SR Random-Walk Drift, and Self-Healing Knowledge Injection*；`e1b87bb` HEAD PDF `8e34d0a7…`，14 页。

### 4.1 模型覆盖

| 模型 | 稿件角色/种子（报告） | ULP-Scope 方法臂 | 基线/旧证据 | 可用性（本次只读核对） |
|---|---|---|---|---|
| `Qwen3-0.6B-Base`（0.596B） | ships200 3 seeds；natural_wiki 3 seeds；35-run SR-drift 审计 | **有**：ULP-Res online / midrun / ULP-SR | 核心对照 + `ccfa_ext_q06b_ulpscope` 18 cells；`knowc_gen3_sr_drift` 40 DONE/35 cited | ToFu mcp-cache：**1,192,135,096 B（1.19 GB）**，snapshot `da87bfb6…`；`/mnt/rangehow/models` 同大小 |
| `Qwen2.5-1.5B`（1.54B） | ships200 / c200 / natural_wiki 各 3 seeds | **无**（`repl_arms.json` 6 臂：bf16、bf16_fp32opt、fp32、kahan、remat100、sr；33 cells；`natural_docs_15b.json` 3 臂：fp32、bf16、kahan；9 cells；`repl_collapse.json` 12 cells） | 全部为基线/对照臂 | ToFu mcp-cache：**3,087,467,144 B（3.09 GB）**，snapshot `8faed761…`；`/mnt/rangehow/models` 同大小 |
| Google `Gemma-2B`（2.506B） | ships200 2 seeds core；natural_wiki 2 seeds core | **有**：ULP-Res online；midrun（15 ep 剩 10 ep） | `ccfa_ext_gemma2b` 20 dirs 全 DONE（含 natural_wiki 6 cells） | `/mnt/rangehow/models/gemma-2b`：**5,012,363,872 B（5.01 GB）**；ToFu mcp-cache 无 |
| `Qwen2.5-3B`（**未进现行正文**，现行稿 `3B` 提及 0 次） | 无（仅历史旧基线；`evalprec_2x2.md` 1 seed bf16 0.031–0.044 vs fp32 0.887，20 ep） | **无**（无任何 `ulp_scope` 臂） | `cells.json` 25 cells：cuda 3 seeds × bf16/fp32/kahan/lr5x/sr；npu 2 seeds × bf16/fp32/kahan/sr + bf16_fp32opt 2 | HF hub `models--Qwen--Qwen2.5-3B`：**6,171,926,992 B（6.17 GB）**；ToFu mcp-cache 仅 `config.json` |
| `Qwen2.5-7B` | 无结果 | 无 | `sevenB_evidence.json` 2×24 GiB：shard 14.185 GiB/card、free 4.136、needed 47.50、shortfall 43.364、fwd+bwd OOM 23.033 GiB（29 MiB free）、fwd-only 19.129 GiB / 0.832 s；`min_cards_at_this_budget=6`；`probe_7b_capacity` fp32=6/bf16=5；`knowc_gen3_qwen7b/{bf16_lr1e-5_s1,ulp_scope_res_lr1e-5_s1}` 为空目录 | HF hub `models--Qwen--Qwen2.5-7B`：**15,231,271,888 B（15.23 GB）**；ToFu mcp-cache 仅 `config.json` |
| `Meta-Llama-3.1-8B` | 无（跨族 8B 未完成） | 无 | `ccfa_ext_llama8b` 仅 5 个文件：`config.json`（`/mnt/rangehow/models/Meta-Llama-3.1-8B`、`n_params 8,030,261,248`、`epochs 15`、`lr 2e-5`、`batch_size 4`、`cpu_offload true`、`grad_ckpt true`、`total_steps 2400`）+ 4 个 epoch-0 `generations-inject-epoch0-*.json`；**无 metrics/MANIFEST/DONE** | `/mnt/rangehow/models/Meta-Llama-3.1-8B`：**16,060,556,376 B（16.06 GB）**；ToFu mcp-cache 无 |

- **可用但未用候选**（`[报告-基线]` §4.1/§4.2；`[本次实核]` 字节数）：`gemma-2-9b-it` 18,483,466,448 B、`Qwen3-8B` 16,381,516,776 B、`Qwen2.5-0.5B` 988,097,824 B、`Qwen3.5-9B` 19,306,310,880 B、`Olmo-3-7B-Instruct` 14,596,063,712 B。
- **现行文字宣称 vs 实际**：`[报告-基线]` §2.3 记 `main.tex:86` 写 “`3` model scales (`0.6B`–`2.5B`), `2` architecture families”；`[报告-delta]` §1.1 记 `e46d2b9` 的 `d750ee7` 已改为 “3 model settings … Qwen2.5-1.5B is baseline-only with no ULP-Scope arm”，Table 1 caption 与 Limitations 也加了限定。**方法（ULP-Scope）实际只有 2 个模型带臂：Qwen3-0.6B + Gemma-2B**。
- **同族放大 / 同规模跨代**：均无方法证据。`Qwen2.5-3B` 只有旧基线（非方法）；7B 容量失败/空目录；`gemma-2-9b-it`、`Qwen3-8B` 权重可读但无 run；无同规模跨代对（§4）。
- **冻结链时间点**（不要混读，详见 §6.3）：
  - `[报告-基线]` `e1b87bb`：`paper/mechanism/data/ccfa_ext.json` 原快照为 **14 cells**（gemma2b 6 + q06b 8），`excluded` 两 cell（`gemma2b_ships200_selective_attn_kahan_s1`、`q06b_ships200_remat10_s1`）；`paper/mechanism/data/*.json` 无 `ulp_scope` 命中；`freeze_ccfa_ext.py` 的 `SRC` 不含 `q06b_ulpscope`/`llama8b`。
  - `[报告-复核]` `a870700`（`9763afe` 之后）：`ccfa_ext.json` 有 **48 complete**（gemma2b 20 + q06b 10 + q06b_ulpscope 18）+ 1 excluded（`q06b_ships200_remat50_s1`，`no MANIFEST.json`）；48/48 `manifest_sha256` 与本地一致、**仅 18/48** 有 `config_sha256`；**未重算 48 cell 的 metrics/generations**（§10.6）。
  - `knowc_gen3_sr_drift`：41 目录 / 40 DONE（缺 `ulp_scope_res_lr2e-5_s2/DONE`）；论文引用 35 runs；6 个未引用目录（5 个 s2 high-LR + 1 个 `fp32_lr2e-5_s3`）；**无 frozen JSON**（§2.3.2）。

### 4.2 硬件实际使用

- **历史旧 3B 基线**：`cells.json` 明确分 **cuda**（3 seeds × 5 臂=15）与 **npu**（2 seeds × 4 臂 + bf16_fp32opt 2=10）；有 `summary_cuda.json` / `summary_npu.json`；源 `/mnt/dolphinfs` 已不可读，无 per-file 哈希（§2.3.2）。→ 历史证据显示用过 CUDA 与 NPU 两种硬件类别；**具体 NPU 型号/卡数/集群报告未记 → `[欠]`**。
- **现行 shipped 方法臂的硬件**：报告未给出 `ccfa_ext_q06b_ulpscope` / `ccfa_ext_gemma2b` 等逐 run 的 GPU/UUID/卡数；只给容量与场地事实 → `[欠]`。
- **7B 容量**：2×24 GiB 实测不可容（`sevenB_evidence`）；要跑需 fp32 **6** 卡 / bf16 **5** 卡（24 GiB 卡、ZeRO-3）；这是容量计算，不是当前 6/5 张空闲卡的证明；报告建议若要真跑需 6 张空闲 3090（§7.3）。
- **1.5B 补跑成本与 2 卡容量估算**：报告称 `repl_config` 的 1.5B 2-card、30 ep 约 **0.81 h/9 cells** 是“历史实测”；这是当时配置/成本估算，**既不是当前有 2 张空闲卡的证明，也不能推导当前 7 张 3090 的可用性**（容量/成本估算 ≠ 可用性；§4.3、§7）。
- **本机场地（报告）**：2026-12-13 快照 `8 on bus / 7 driver-bound / 6 NVML`（`a1:00.0` dead）→ 2026-12-20/21 恢复为 7 设备全 PASS（§3.4）；2026-12-21 10:06Z 探针 7 卡均被 python 进程占用（显存 used 19140/2766/7094/8758/21344/14794/15586 MiB；无 argv/cwd/user，归属未记录）。→ 不能从该快照推断当前空闲。
- **当前主机（本次）**：7×RTX 3090 仍枚举在 `/proc/driver/nvidia/gpus`（BDF 22/41/61/81/a1/c1/e1）；`nvidia-smi` 在沙箱 `NVML Unknown Error`；**当前空闲/占用仍未测**。

### 4.3 仍欠证据（Know-C）

1. `[欠]` `Qwen2.5-1.5B` 上的 ULP-Scope 方法臂（目前只有 6 个基线/对照臂；报告列为最低成本可补项）。
2. `[欠]` 同族放大方法证据：3B 仅旧基线（现行正文已撤回）、7B 无结果（容量失败 + 空目录）、`gemma-2-9b-it`/`Qwen3-8B` 权重可用但无 run；若要方法意义需新跑。
3. `[欠]` 同规模跨代对照（如 `Qwen2.5-0.5B` vs `Qwen3-0.6B`、`Qwen2.5-7B` vs `Qwen3-8B`/`Qwen3.5-9B`）：均无 run。
4. `[欠]` 跨族 8B：`ccfa_ext_llama8b` 只有 epoch-0 生成文件；缺 `metrics.jsonl`/`MANIFEST.json`/`DONE`；不应写作 8B 结果。
5. `[欠]` 冻结链与派生快照：`ulp_scope` 数据未进 `paper/mechanism/data/*.json` 的 digest/重算机制；`sr_drift` 无 frozen JSON 且缺 1 个 DONE；`ccfa_ext.json` 的 48 cell 仅 manifest 摘要核对（18/48 config 摘要，未重算 metrics）；旧快照 14 cells 的 `excluded`/遗漏 16 cells 属 `e1b87bb` 历史状态。
6. `[欠]` 硬件 provenance：现行 ULP-Scope run 的 GPU 型号/卡数/占用；旧 3B 的 NPU 型号/集群；7B 需 6/5 卡的真实可用性（需空闲 3090，当前未测）。
7. `[欠]` 数值校验器：`check_numbers.py` 456 problems、`check_artifacts.py` 488 problems、`check_7b_evidence.py` 10 FAIL（均 `e1b87bb` 基线，rc=1）；`check_shipped.py` 6 failures（报告称 `e46d2b9` 仍 rc=1）；`7B` 容量限制未写回 Limitations 是 `check_7b_evidence` 失败项之一。
8. `[欠]` `e46d2b9` 之后的当前正文/PDF 最新状态：本次未访问 `knowledge-restored`，只能引用报告最后时点 `a870700`。

---

## 5. 本次只读实测（ToFu / 本机资源 / 主机）

### 5.1 ToFu `data/mcp-cache/huggingface/hub`（`[本次实核]`）

| 模型 | snapshot | 快照内文件（顶层） | `.safetensors` 字节 | `config.json` 关键字段 |
|---|---|---|---:|---|
| `Qwen2.5-1.5B` | `8faed761d45a263340a0528343f099c05c9a4323` | config、generation_config、merges、tokenizer×2、vocab、`model.safetensors`（→ blob `a961db72…`） | **3,087,467,144** | `qwen2`，hidden 1536，layers 28，vocab 151936，tie=true |
| `Qwen2.5-3B` | `3aab1f1954e9cc14eb9509a215f9e5ca08227a9b` | **仅 `config.json`** | **0** | `qwen2`，hidden 2048，layers 36，vocab 151936 |
| `Qwen2.5-7B` | `d149729398750b98c0af14eb82c78cfe92750796` | **仅 `config.json`** | **0** | `qwen2`，hidden 3584，layers 28，vocab 152064，tie=false |
| `Qwen3-0.6B` | `c1899de289a04d12100db370d81485cdf75e47ca` | **仅 `config.json`** | **0** | `qwen3`，hidden 1024，layers 28，vocab 151936 |
| `Qwen3-0.6B-Base` | `da87bfb608c14b7cf20ba1ce41287e8de496c0cd` | config、generation_config、merges、tokenizer×2、vocab、`model.safetensors`（→ blob `cd2a5120…`） | **1,192,135,096** | `qwen3`，hidden 1024，layers 28，vocab 151936 |

- **修正**：报告 §3.2 写 `Qwen2.5-3B`、`Qwen2.5-7B`、`Qwen3-0.6B` 为“0 GB（仅 **config/tokenizer**，无权重）”；本次实测这三个 snapshot **只有 `config.json`，没有 tokenizer 文件**。其余权重规模与报告一致。
- 两个带权重的 `model.safetensors` 为符号链接，目标为 HF blob 内容寻址名（预期 sha256 即 `a961db72…` / `cd2a5120…`）；本次未重算 4.3 GB 文件 sha256（sha256sum 180s 超时，已终止，不重复）。

### 5.2 本机共享模型目录（`[本次实核]`；只读 `find` 字节数）

| 目录 | 模型 | `.safetensors` 字节 |
|---|---|---:|
| `/mnt/rangehow/models` | `Qwen2.5-1.5B` | 3,087,467,144 |
| | `Qwen3-0.6B-Base` | 1,192,135,096 |
| | `gemma-2b` | 5,012,363,872 |
| | `Qwen2.5-7B-Instruct` | 15,231,271,888 |
| | `Meta-Llama-3.1-8B` / `Meta-Llama-3.1-8B-Instruct` | 16,060,556,376（各） |
| | `gemma-2-9b-it` | 18,483,466,448 |
| | `Qwen3.5-9B` | 19,306,310,880 |
| | `Olmo-3-7B-Instruct` | 14,596,063,712 |
| | `gte-multilingual-base` | 610,753,338 |
| `/mnt/rangehow/.cache/huggingface/hub` | `Qwen2.5-3B` | 6,171,926,992 |
| | `Qwen2.5-7B` | 15,231,271,888 |
| | `Qwen2.5-0.5B` | 988,097,824 |
| | `Qwen3-8B` | 16,381,516,776 |
| | `Qwen2.5-7B-Instruct` | 15,231,271,888 |
| | `Qwen3-0.6B-Base` | 1,192,135,096 |
| | `BAAI/bge-large-en-v1.5` | 1,340,616,616 |
| | `Alibaba-NLP/gte-large-en-v1.5` | 1,736,585,680 |

上表是与三篇稿件相关/候选模型的节选，字节数与报告 §3.2 的 GB 取整一致；报告 §3.2 全表另含 `Qwen2.5-72B-Instruct`（145.41 GB）、`Qwen2-7B-Instruct`（15.23 GB）、`gte-Qwen2-7B-instruct`（30.45 GB）、`Qwen2.5-3B-Instruct`（6.17 GB）、`google/gemma-4-E4B-it`（15.99 GB）等未逐一复测项。“可用”只表示权重文件在盘可读，不等于“已在某稿件实际使用”。

### 5.3 当前主机（`[本次实核]`，2026-12-25 13:46:33 +0800）

```text
$ nvidia-smi -L
Failed to initialize NVML: Unknown Error          # rc=255

$ cat /proc/driver/nvidia/version
NVRM version: NVIDIA UNIX x86_64 Kernel Module  580.196.07  Wed Oct  7 19:57:28 UTC 2026

$ ls /proc/driver/nvidia/gpus
0000:22:00.0  0000:41:00.0  0000:61:00.0  0000:81:00.0  0000:a1:00.0  0000:c1:00.0  0000:e1:00.0
# 每卡 information: Model: NVIDIA GeForce RTX 3090；UUID 依次为
#   GPU-bf720f91-… / GPU-6a36c78e-… / GPU-c824564c-… / GPU-5fbfa6ba-… / GPU-fde9de1e-… / GPU-56643ebb-… / GPU-5da42aba-…
$ ls /mnt/dolphinfs
ls: cannot access '/mnt/dolphinfs': No such file or directory
```

- 7 张 3090 与报告 2026-12-21 探针的 BDF 一致；`GPU-bf72…`、`GPU-6a36…` 也对应报告 §3.1 的 UUID 示例。这证明当前主机与报告所述机器同一硬件布局，**不证明任何稿件当时在这些卡上运行**，也不证明当前空闲。
- 报告 §3.4 记 2026-12-21 探针时 7 卡均被 python 进程占用（无 argv/cwd/user）；本次 NVML 失败，**无法更新当前空闲/占用**。

---

## 6. 横向对照：可用 vs 实际、历史 vs 当前

### 6.1 可用 vs 实际（按稿）

| 稿件 | 权重可用（本次只读） | 稿件自述/现行覆盖 | 已核实到哪一步（证据等级） | 主要缺口 `[欠]` |
|---|---|---|---|---|
| Know-A | 4 个模型在本机共享目录有完整权重（gte-multilingual-base、bge-large-en-v1.5、Qwen2.5-7B-Instruct、Meta-Llama-3.1-8B-Instruct）；ToFu mcp-cache 无 | 2 编码器 + 2 读者/跨族判官（§2.1） | 仅 `[报告-基线]` 的稿件/脚本引用；无 run 级；报告时 vLLM 端点未见运行 | 实际 GPU/节点与模型身份日志、数值校验链（checker 崩/`check_shipped` 6 failures）、M8a 3B 处置、离线语料（`hub/` vs `datasets/` 见 §2.3/§9.3；缓存存在不证明可离线重建）、权重哈希 |
| Know-B | Qwen3-0.6B-Base（ToFu mcp-cache 有）、Gemma-2B（/mnt/rangehow/models）、Qwen2.5-7B（HF hub；ToFu mcp-cache 仅 config） | `e1b87bb` 自述 231 + 15 + 196 = 442（历史）；`[负责人回报]` `368432c4` 已改 `244=229+15`、`196=98 resolved cells×2 arms`、`7B primary 12 + extended 12` 另列（未实核，见 §9；`196` 为臂级评估口径，非 196 个训练 run；`12+12` 为冻结路径口径，并集 24 路径，非 24 个已核实 run）；**旧 442 不得当作现稿** | `[报告-复核]`：244 个 DONE+MANIFEST 交集；108/98 CSV；primary 12 + extended 12 冻结路径（本机 0 存在、原集群未核）；负责人回报口径本次未核 | 按 `368432c4` 新口径核目录清单/229 vs 15 模型归属（149 缺 `model_path` 不能推断）、196 的 98 resolved cells×2 arms 定义、`7B primary 12 / extended 12` 口径（未实核）、7B×c200、H200/h800 原集群核实、逐 run GPU provenance、原语料、checker |
| Know-C | Qwen3-0.6B-Base、Qwen2.5-1.5B（ToFu mcp-cache 有）；Gemma-2B、Qwen2.5-3B、Qwen2.5-7B、Meta-Llama-3.1-8B（/mnt/rangehow/models 或 HF hub） | “3 scales, 2 families” → e46d2b9 改为 “3 model settings”；方法仅 q06b + gemma-2b（§4.1） | `[报告-基线]`/`[报告-复核]`：per-seed raw 目录存在于 repo，Table 1 数值可由 raw 复算（报告抽验）；`ccfa_ext.json` 在 a870700 为 48 complete + 1 excluded（仅 manifest 摘要核对） | 1.5B 方法臂、3B 方法/7B 结果/8B 未完成、同规模跨代、sr_drift 冻结与缺 DONE、48 cell metrics 重算、硬件 provenance、旧 3B NPU 型号、checkers 全红 |

### 6.2 历史 vs 当前（按报告三层时点 + 本次）

| 项 | `[报告-基线]` `e1b87bb`（12-23 11:10） | `[报告-delta]` `e46d2b9`（12-25 09:00） | `[报告-复核]` `a870700`（12-25 11:01） | 本次当前（ToFu/主机，12-25 13:46） |
|---|---|---|---|---|
| 稿件文字 | Know-C 写 “3 scales, 2 families”（§2.3） | `d750ee7` 改为 “3 model settings … 1.5B baseline-only”；Table 1 caption/Limitations 限定；`\nm{` 仍 0 | 报告未记更多稿件改动 | **未访问 `knowledge-restored`，当前文字未知**（不假定等同 a870700） |
| `ccfa_ext.json` | 原快照 **14 cells**（gemma 6 + q06b 8）+ 2 个当时 excluded；遗漏 16 个已完成 cell；无 `q06b_ulpscope` | 仍为 14 cells + 2 陈旧 excluded（§1.1） | `9763afe` 刷新为 **48 complete + 1 excluded**；48/48 manifest 摘要、18/48 config 摘要；未重算 metrics | ToFu 仓库无此文件；不得把 14 或 48 当作本次独立复核 |
| 三篇 PDF 哈希/页数 | A `bf718060…` 17pp；B `f9cd7470…` 14pp；C `8e34d0a7…` 14pp（HEAD）；Dec-24 工作树 `2fb88d13…/4a6ab3d7…/d7920cf8…` 历史观测（已不存在） | A `6de900c0…` 17pp；B `41a965a4…` 14pp；C `57e8febd…` 15pp | 报告未更新 PDF 哈希 | 未验证 |
| `knowledge-restored` 工作树 dirty | 会话初期 58 条（28 M + 30 ??，历史观测） | 12 条 untracked | 复核前后 12 条 untracked、无 tracked 改动 | 未访问 |
| 本机 GPU 状态 | 2026-12-13 快照：8 on bus / 7 driver-bound / 6 NVML（a1 dead） | 报告 §3.4 引 2026-12-21 10:06Z 探针：7 设备全 PASS、7/7 matmul 过，但 7 卡都被 python 进程占用（归属未记） | 同 §3.4 | 7×RTX 3090 仍在总线枚举（BDF 一致）；`nvidia-smi` NVML 失败；**空闲/占用未测** |
| 7B 状态 | 容量探针：fp32 6 卡 / bf16 5 卡（2×24 GiB 不可容）；7B×c200 not run；7B×wiki200 冻结路径 primary 12 + extended 12 | 同左（报告未记 7B 新结果） | 报告未记 7B 新结果 | 权重 15.23 GB 可用；原集群/无新 run 证据 |
| 校验器 | `check_numbers` 456 problems、`check_artifacts` 488、`check_7b_evidence` 10 FAIL、`check_shipped` 6 failures（均 rc=1） | `check_shipped` 仍 rc=1（6 failures）；`\nm{}`=0；`3B` 提及仍 0 | 报告未复跑 | 未运行（目标在 `knowledge-restored`） |
| ToFu mcp-cache 权重 | 报告 §3.2 记 1.5B/0.6B-Base 有，其余 3 个 0 GB | — | — | `[本次实核]` 一致；但其余 3 个**只有 config.json（无 tokenizer）** |
| Knowledge 负责人回报（未实核） | — | — | — | `[负责人回报]`：B `368432c4` 已改 `244=229+15`、`196=98 resolved cells×2 arms`、`7B primary 12 + extended 12` 另列；C `1d9f226c` 为 fix3 后仍待 fix4；旧 `442` 不得当作现稿（§9） |

### 6.3 对 `41e08c13a3` 报告的限定/修正

1. **ToFu mcp-cache 的“仅 config/tokenizer”**：报告 §3.2 对 `Qwen2.5-3B`/`Qwen2.5-7B`/`Qwen3-0.6B` 写“仅 config/tokenizer，无权重”；实测只有 `config.json`，无 tokenizer。
2. **`ccfa_ext.json` 不是单一状态**：`e1b87bb` 是 14 cells + 2 excluded；`a870700`（`9763afe`）是 48 complete + 1 excluded；后者也只是摘要（manifest 48/48，config 18/48）不是 metrics 重算。不要把 §0/§2.3.1 的 14-cell 描述当“当前”，也不要把 §10.6 的 48-cell 当“48 个结果已被本次复核”。
3. **Gemma-2B 的 15 与 11**：论文 15 runs、报告 §2.2 的“gemma2b 相关 15 个 manifest”、§10.1 的 `model_path=/mnt/rangehow/models/gemma-2b` 只有 11 个，三者不可混写；需给出一致的 manifest 定义。
4. **“当前”只是报告最后观测点**：本复核未访问 `knowledge-restored`；报告最后观测是 `a870700`（`2026-12-25 11:01:26`），报告提交在 `13:06:47`，不能据此断言更晚现场。
5. **H200/h800 命名不一致**：7B×wiki200 冻结文字写 `full 8×H200 nodes`，同一来源路径是 `root.shxs_training_cluster.hadoop-aipnlp.h800_elastic`（报告 §2.2/§10.3）；原集群未核，不能把任一名称当作已验证的实际 GPU 型号。
6. **“1.5B 2×3090 足够”是历史配置成本**：报告 §4.3/§7 引用 `repl_config` 30ep ≈ 0.81 h/9 cells 的历史实测；当前主机 NVML 失败、2026-12-21 探针 7 卡被占，**不能**据此声称现在有 2 张空闲卡。
7. **单位与集合不混加**：244（DONE∩MANIFEST 目录，并集亦 244）、12+12（7B 冻结路径，交集 0/并集 24）、0/12+0/12 本机存在性、98×2=196 评估臂、108 预注册行/108 dispositions、4/108 vs 98/108 均为各自口径；`231+15+196=442` 与 `246` 是 `e1b87bb` 论文文字推断，不是已复算事实（§3.1、报告 §10.4）。
8. **负责人回报不是本次实核**：`[负责人回报]` Knowledge 负责人转达 `368432c4`（B 已改 `244=229+15`、`196=98 resolved cells×2 arms`、`7B primary 12 + extended 12` 另列）与 `1d9f226c`（C fix3 后仍待 fix4）；旧 `442` 仅属 `41e08c13a3` 历史报告所记的 `e1b87bb` 稿件自述（非已复算事实；`196` 即使按回报口径也是臂级评估记录，非 196 个训练 run，见 §10），不得当作现稿。本复核未访问 `knowledge-restored`、未读两提交，详见 §9。
9. **`2 卡` 容量/成本估算不能推导 `7 卡` 可用性**：`1.5B 2-card × 30 ep ≈ 0.81 h/9 cells` 是历史配置/成本估算，7B 需 fp32 6 / bf16 5 卡是容量探针结论；两者均不等于当前有 2/6/7 张空闲或可分配的 3090（当前主机 NVML 失败，空闲未测）。
10. **`442` / `196` / `单张 3090` 的逐处核对与来源分层见 §10**：旧 `442` 与论文 `196 macro cells` 为 `e1b87bb` 稿件自述（非已复算事实）；本地可复算口径只有 244 DONE+MANIFEST 目录、98×2=196 条臂级评估记录（同一 `scored_pairs.csv` 唯一 7B 路径仅 12 个）、108/98 CSV 行与 12+12 冻结路径（并集 24 路径）；臂级记录不得等同独立训练，单卡 3090 亦为未经核实的稿件自述。

---

## 7. 可复核命令与预期输出（POSIX/coreutils + jq；无 Python）

```sh
# --- 报告身份与只读基线 ---
git show -s --format='%H %ci %s' 41e08c13a3
# 41e08c13a3ac4ca62d706e831040bfea2e88c819 2026-12-25 13:06:47 +0800 docs(audit): tighten §10 per f900 independent review
git rev-parse 41e08c13a3:reports/knowledge_manuscript_model_resource_audit_20261225/REPORT.md
# 225636d107b77b52865dd30ca8b522c5bf427088
sha256sum reports/knowledge_manuscript_model_resource_audit_20261225/REPORT.md
# a311724044ef64c6e6c30c93a598154251a4818f77f7f6f0654749d6bc01a4d0
wc -l reports/knowledge_manuscript_model_resource_audit_20261225/REPORT.md   # 622
git diff --stat 41e08c13a3 a900217b78 -- reports/knowledge_manuscript_model_resource_audit_20261225/REPORT.md   # 空
git ls-tree -r --name-only a900217b78 -- reports/
# reports/knowledge_manuscript_model_resource_audit_20261225/REPORT.md   （本文件落盘前的基线）
# 提交后相对 main 的净差：仅新增本文件，REPORT.md 无变化
git diff --stat main HEAD -- reports/
git ls-files | grep -i -E 'gpu_probe|gpu_env|gpu_capacity|probe_7b'          # 空

# --- ToFu mcp-cache 实测 ---
hub=/mnt/rangehow/github-recovery-2026-11/ToFu/data/mcp-cache/huggingface/hub
for m in Qwen2.5-1.5B Qwen2.5-3B Qwen2.5-7B Qwen3-0.6B Qwen3-0.6B-Base; do
  d=$(find "$hub/models--Qwen--$m/snapshots" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | head -1)
  b=$(find -L "$hub/models--Qwen--$m/snapshots" -name '*.safetensors' -printf '%s\n' 2>/dev/null | awk '{s+=$1} END{print s+0}')
  echo "$m snap=$(basename "$d") safetensors_bytes=$b files=$(find "$d" -maxdepth 1 -mindepth 1 -printf '%f ' | sort)"
done
# 期望（依次）：
# Qwen2.5-1.5B  snap=8faed761... safetensors_bytes=3087467144 files=config.json generation_config.json merges.txt model.safetensors tokenizer_config.json tokenizer.json vocab.json
# Qwen2.5-3B    snap=3aab1f19... safetensors_bytes=0 files=config.json
# Qwen2.5-7B    snap=d1497293... safetensors_bytes=0 files=config.json
# Qwen3-0.6B    snap=c1899de2... safetensors_bytes=0 files=config.json
# Qwen3-0.6B-Base snap=da87bfb6... safetensors_bytes=1192135096 files=config.json generation_config.json merges.txt model.safetensors tokenizer_config.json tokenizer.json vocab.json
# 注意：`find` 对符号链接需用 `find -L`；对 3B/7B/Qwen3-0.6B 只有一个 config.json 符号链接（无 tokenizer、无权重）。

# --- 本机共享模型目录（只读 stat；非项目树）---
# /mnt/rangehow/models/<name> 与 /mnt/rangehow/.cache/huggingface/hub/models--*：按 §5.2 表逐目录执行
for d in /mnt/rangehow/models/gte-multilingual-base /mnt/rangehow/models/gemma-2b \
         /mnt/rangehow/models/Qwen2.5-7B-Instruct /mnt/rangehow/models/Meta-Llama-3.1-8B-Instruct; do
  find -L "$d" -maxdepth 3 -name '*.safetensors' -printf '%s\n' | awk -v d="$(basename "$d")" '{s+=$1} END{print d, s+0}'
done
# gte-multilingual-base 610753338; gemma-2b 5012363872; Qwen2.5-7B-Instruct 15231271888; Meta-Llama-3.1-8B-Instruct 16060556376
# HF hub：models--Qwen--Qwen2.5-3B 6171926992; models--Qwen--Qwen3-8B 16381516776;
# models--BAAI--bge-large-en-v1.5 1340616616; models--Alibaba-NLP--gte-large-en-v1.5 1736585680

# --- 主机当前观测（只读）---
nvidia-smi -L; echo "rc=$?"                         # Failed to initialize NVML: Unknown Error; rc=255
head -1 /proc/driver/nvidia/version                # NVRM version: NVIDIA UNIX x86_64 Kernel Module  580.196.07  ...
ls /proc/driver/nvidia/gpus                         # 0000:22:00.0 ... 0000:e1:00.0 (7 个)
for g in /proc/driver/nvidia/gpus/*; do head -3 "$g/information"; done   # 7 × NVIDIA GeForce RTX 3090；UUID 前缀与报告示例一致
ls -ld /mnt/dolphinfs 2>&1                          # No such file or directory
```

## 8. 本次未做 / 边界

- 未访问 `/mnt/rangehow/github-recovery-2026-11/knowledge-restored` 或其他项目；所有涉及该树的事实均标为 `[报告-基线]/[报告-复核]`，引用其 §节与行号；本次新增的版本对照中 `368432c4` 与 `1d9f226c` 仅标为 `[负责人回报]`，未读取、未实核；`[独审8c7c]` 关于 `datasets/` 的观测仅转达，本次未复查、未重新探测设备/目录、未访问外部或其他项目、未训练。
- 未联网、未外查训练/原集群、未读取数据库、未训练/评估/部署、未付费/外传、未加载任何权重；对权重只做 `stat`/`find -L` 与 `config.json` 读取，未重算 sha256。
- 未修改 `REPORT.md`；本文件为增量补充，落盘于隔离工作树 `worker/asgn-dbc868c0f76e`（合并 `main` 至 `a900217b78` → `43338b0220` → 补版本对照前合并 `9a5269f1b8`，合并提交 `a1386835d7` → 独审8c7c 修订保存前再合并 `e937326367`，合并提交 `90ed28f43c`）。报告行号均以 622 行 blob `225636d1…`（sha256 `a3117240…`）为准。
- 主机 GPU 结论仅限「总线可见 7 张 RTX 3090、NVML 沙箱不可用、当前空闲/占用未测」；`2026-12-21T10:06:50Z` 的 7/7 占用与 `2026-12-13` 的 8/7/6 均为报告记录的历史时点；`2 卡` 容量/成本估算不推导 `7 卡` 可用性。
- 未试图通过知识检索/网络补足 `442`、`196`、7B raw run、旧 3B NPU 集群或外部语料；这些仍按 §2.3/§3.3/§4.3 的欠证据处理；`442` 仅作为 `41e08c13a3` 历史报告所记的 `e1b87bb` 稿件自述（非已复算事实；见 §10）保留，不得当作现稿。
- 本次逐处核对（§10）仅依据本工作树 git 跟踪的两份报告（`REPORT.md` 与 `PER_MANUSCRIPT_MODEL_HARDWARE_EVIDENCE.md`）做文档内对照：未访问 `knowledge-restored`、其他项目、共享路径、符号链接、原集群或外部服务；未重新探测设备/目录、未重跑 CSV/digest 复算、未训练。文中“已复算事实”均指 `REPORT.md` §10 所记录的本地冻结核对结果（本次转述，不冒充重跑）。

---

## 9. 版本对照：原报告历史事实 vs Knowledge 负责人回报（保留历史，不把回报当实核）

> **§10 提示**：本节标题/表头中的“原报告历史事实”指 `41e08c13a3` 所记录的 `[报告-基线]`/`[报告-复核]` 材料，不等于已复算事实；其中 `442` / `196` / `单张 3090` 属于 `e1b87bb` 稿件自述或论文文字推断，逐处范围澄清见 §10。

> 来源分级：本节“原报告历史事实”为 `[报告-基线]`/`[报告-复核]`（保留原报告所核 `e1b87bb`/`e46d2b9`/`a870700` 的旧事实，不修改原报告）；“Knowledge 负责人回报”为 `[负责人回报]`（本次任务转达，**不是本次实核**：未访问 `knowledge-restored`，未读取 `368432c4` 或 `1d9f226c` 的 commit/diff/blob，未运行任何校验器或训练）。

### 9.1 逐项对照

| 项目 | 原报告历史事实（`41e08c13a3`；`e1b87bb`/`e46d2b9`/`a870700`） | Knowledge 负责人回报（`[负责人回报]`，未实核） |
|---|---|---|
| Know-B 稿件计数 | `e1b87bb` 正文：`442 controlled runs = 231 Qwen3-0.6B-Base + 15 Gemma-2B + 196 cross-scale macro cells`；报告 §10.2 明确 `231+15=246` 与 `442` 拆分只是论文文字推断，冻结数据无 231/15/442 独立计数；`442` 范围待核 | `368432c4`：B 已改 `244 = 229 + 15`；`196 = 98 resolved cells × 2 arms`；`7B primary 12 + extended 12` 另列。**旧 `442` 仅属 `41e08c13a3` 历史报告，不得当作现稿** |
| 目录数 vs 模型归属（Know-B） | 本地冻结目录：`paper/allocation/data/` 中同时含 `DONE` 与 `MANIFEST.json` 的目录交集 `244`（并集亦 244）；`model_path` 显式字段：`84` 个 `Qwen3-0.6B-Base`、`11` 个 `gemma-2b`、`149` 个缺该键 | `244=229+15` 为负责人回报的现稿口径；**本次未核** 229/15 的逐目录来源；`149` 个缺 `model_path` **不能推断**为 Qwen3-0.6B-Base、Gemma-2B 或任何模型（缺失 ≠ 归属）。`244` 是目录数，不是模型归属计数；`84+11+149=244` 与 `229+15=244` 是两套口径，不可互换或据此把 149 拆分 |
| Know-B `196` | 原报告：本地 `scored_pairs.csv` 98 行 × 2 臂 = 196 条评估臂记录；原文 196 的定义/cell 级证据未在冻结数据记录，`98×2=196` 与原文 196 **仅数值吻合** | 负责人在 `368432c4` 将 B 写成 `196 = 98 resolved cells × 2 arms`；本次未核 `resolved cells` 定义与本地 98 行的一一对应；即使成立也不是 196 个训练 run |
| Know-B `7B primary 12 / extended 12` | 原报告：7B 冻结路径 `primary 12 + extended 12`（交集 0、并集 24），本机 0/12、0/12 可达，原集群未核；`244` 个 DONE+MANIFEST 目录无 7B 的 `model_path`/运行记录 | `368432c4`：`7B primary 12` 与 `extended 12` 另列（不再与 244 混写，未实核）；本次未核其与冻结路径定义是否一致，**原集群仍未核**，本机可达性限制不变 |
| Know-C 稿件状态 | `41e08c13a3` 核 `e1b87bb`：`main.tex:86` 写 “3 scales, 2 families”；`[报告-delta]` 记 `e46d2b9` 的 `d750ee7` 已改为 “3 model settings … 1.5B baseline-only”；`a870700` 复核 `ccfa_ext.json` 48 complete + 1 excluded（仅 manifest 摘要核对）等 | `1d9f226c`：C 为 `fix3` 后状态，**仍待 `fix4`**（本次未核 fix3 内容、未核 fix4 范围或是否已完成） |
| 权威来源分层 | 原报告事实与历史观测保留在 `41e08c13a3` 的 `REPORT.md`（622 行，sha256 `a3117240…`）及本文件 §2–§6 | `[负责人回报]` 状态仅作版本对照；未替代 `REPORT.md`、未替代本文件 `[本次实核]`，不得表述为“已核实” |

### 9.2 边界复述（避免误读）

1. **旧 `442` 不是现稿**：`231 + 15 + 196 = 442` 仅保留为 `e1b87bb` 稿件自述/基于论文文字的推断（`41e08c13a3` 记录；非已复算事实，见 §10）；按负责人回报 `368432c4`，现稿 B 采用 `244=229+15`、`196=98 resolved cells×2 arms`、`7B primary 12 + extended 12` 另列（均未实核，原集群限制不变；`196` 即使成立也是臂级评估记录，非 196 个训练 run；`12+12` 为冻结路径并集 24 路径，非 24 个已核实 run）。
2. **目录数 ≠ 模型归属**：`244` 是同时含 `DONE` 与 `MANIFEST.json` 的目录数（本地报告 §10.1 事实）；`model_path` 仅显式标注 84 + 11，`149` 个缺 `model_path` 不能推断为任何模型。负责人回报的 `244=229+15` 是稿件口径，本次未用 `149` 做任何归类推断。
3. **2 卡估算不能推导 7 卡可用性**：`1.5B 2-card × 30 ep ≈ 0.81 h/9 cells` 是历史配置/成本估算；`7B` 需 fp32 6 卡 / bf16 5 卡是 2×24 GiB 容量探针结论。两者都不能推导当前 `7 张` RTX 3090 的可用性/空闲状态；当前主机仅总线可见 7 张 3090、`nvidia-smi` NVML 失败，空闲/占用未测。
4. **`[负责人回报]` 未实核**：本次未访问 `knowledge-restored`，未查看 `368432c4` 或 `1d9f226c` 的 diff、blob、校验器输出或 PDF；如后续获得授权访问，需另行复核。

### 9.3 语料缓存位置（`hub/` vs `datasets/`；`[独审8c7c]`）

- 原报告 §3.3 的“本机 HF hub 无 `hotpot_qa`/`squad` 数据集缓存”只检查了 `hub/`，**不能外推为整个缓存不存在**：`hub/` 与 `datasets/` 是不同缓存位置。
- `[独审8c7c]`：在 `datasets/` 看到 HotpotQA `fullwiki` 与 SQuAD Arrow 缓存（本次未复查该目录，仅为独审转达，**不是本次实核**）。
- 结论：**不能据 `hub/` 缺失断言无缓存**；但 **Arrow 缓存存在也不证明可离线重建**（脚本 `load_dataset` 调用、config、切分、与原语料一致性未核，`data_rebuild` 版明确不是论文原语料）。Know-A 的“语料可离线重建”仍为 `[欠]`。

---

## 10. 逐处核对：`442 controlled runs` / `196 macro cells` / `单张 3090`（仅文档内核对）

> 本节只核对本工作树 git 跟踪的两份报告文本：`REPORT.md`（`41e08c13a3`，622 行，blob `225636d1…`，sha256 `a3117240…`，本次未修改）与本文件。**未访问** `knowledge-restored`、其他项目、共享路径、符号链接、原集群或任何外部服务；**未重跑** `REPORT.md` §10 的 CSV/digest 复算，未重新探测主机/模型目录。本节把 `REPORT.md` §10 已记录的本地复算结果标为 `[报告-复核]`（转述），本节自身的判断标为 `[文档核对]`；`[本次实核]` 仍只限本文件 §5 的 ToFu 缓存/主机只读观测，不扩展到 Know-B 的 run 数据。
> 行号以未修改的 `REPORT.md`（622 行，sha256 `a3117240…`）为准；本文件自身用节号定位，避免本次插入后行号漂移。

### 10.1 三层来源先分清

| 来源层 | 内容 | 出处 | 可作为什么 | 不可当作什么 |
|---|---|---|---|---|
| 旧稿自述（`e1b87bb`；`[报告-基线]`，`[文档核对]`） | `All $442$ controlled runs … execute … on single NVIDIA RTX 3090 (24 GiB) GPUs`；同句分解 `442 = 231 Qwen3-0.6B-Base + 15 Gemma-2B + 196 cross-scale macro cells`；`196 cross-scale macro cells` | `REPORT.md:16,78,80,81,83,84,252,290-292`；`paper/allocation/main.tex:369`（`a870700` 为 `:367`，报告 §10.2） | `e1b87bb` 稿件文字，属于论文自述 | 已复算事实；已核实的 442 个训练 run；已核实的硬件归属；现稿口径（按 `[负责人回报]` 已改，未实核） |
| 本地冻结复算（`[报告-复核]`，`a870700` 只读；本节转述） | 244 个同时含 `DONE` 与 `MANIFEST.json` 的目录（交集=并集=244；`仅 DONE=0`、`仅 MANIFEST=0`）；`model_path` 84 Qwen3-0.6B-Base + 11 gemma-2b + 149 缺键；244 目录无 7B；`scored_pairs.csv` 98 行（94 decisive + 4 tie）= 98×2=196 条**臂级评估记录**，同表唯一 7B `run_dir_*` 路径 **12** 个（6 pair × 2 臂）；`predictions_preregistered.csv` 108 行；`dispositions.csv` 108 行（94 scored + 4 tie + 10 unresolved_budget）；`primary30_dispositions.csv` 108 行（4 scored + 24 missing_pair + 80 unresolved_budget）；primary 唯一路径 12、extended 唯一路径 12、交集 0、并集 24 个路径字符串；本机存在性 0/12、0/12；原集群未核实 | `REPORT.md` §10.1–§10.4（`:496-536`）；§10.2 `:509-513`；§10.3 `:518-524` | 本地冻结记录可复核的计数、单位与边界 | 442 的构成；原集群是否运行/有数据；196 次独立训练；24 个已核实 run；`229+15` 的模型归属 |
| 负责人回报（`[负责人回报]`，未实核） | `368432c4` 称 Know-B 已改 `244 = 229 + 15`、`196 = 98 resolved cells × 2 arms`、`7B primary 12 + extended 12` 另列；`1d9f226c` 称 Know-C fix3 后仍待 fix4 | 本文件 §9；`REPORT.md` 未含（转达） | 版本对照线索，标注“未实核” | 已核实事实；`229` 与 `15` 的逐目录来源；196 个训练 run；24 个已核实 run；fix4 已完成 |

**三条硬边界（`[文档核对]`）**：
1. `442 controlled runs`、`196 macro cells`、`单张 3090` 均为 `e1b87bb` **旧稿自述**（`[报告-基线]`），本文件未把它复算成事实；`442` 的统计边界与构成在冻结数据中**没有独立计数**，`231+15=246` 与“246 runs + 196”只是基于论文文字的**推断**（报告 §10.2 `:512`）。
2. **臂级记录 ≠ 独立训练**：`scored_pairs.csv` 98 行 × 2 臂 = 196 条臂级评估记录与原文 196 **仅数值吻合**，不是 196 定义/证明（报告 §10.2 `:510`）；同表唯一 7B 路径只有 12 个（6 pair × 2 臂，报告 §10.3 `:519`），故这 196 条臂级行更**不能**当作 196 次独立训练或 196 个独立 run。
3. **未定与未知**：442 是否包含 7B 结转或 196 macro cells、原稿 196 的定义/来源、229/15 的模型归属、原集群硬件与运行状态、逐 run GPU 型号/UUID、`368432c4`/`1d9f226c` 的实际内容均**未知**（见 §10.5）；凡报告未记或本次未核，不补写。

### 10.2 `442 controlled runs` 逐处核对

| 文件 / 位置 | 原文表述（节录） | 来源层与性质 | 是否误导 → 范围澄清 |
|---|---|---|---|
| `REPORT.md:16`（§0.2 摘要） | “`196 未证`…；7B×wiki200 来自既有 `8×H200` 运行，**442 runs 口径待核**” | 旧报告摘要：442 为稿件自述并已标待核；“来自既有 `8×H200` 运行”应只按冻结来源文字读（报告 §10.3 `:523`） | 不误导为已证；补充：`8×H200` 仅冻结文字，原集群未核；`442` 不得当作现稿（§9） |
| `REPORT.md:78`（§2.2 表） | “`442 runs 分解 = 231 Qwen3-0.6B-Base + 15 Gemma-2B + 196 cross-scale macro cells`” | 旧报告对论文句的拆分；报告 §10.2 `:512` 明示该拆分属**推断**，冻结数据无 231/15/442 独立计数。“244 个 MANIFEST.json”按 §10.1 精确为 DONE+MANIFEST 交集目录 | 单读该行会误以为已复算 → 必须按本文件 §10.1 与报告 §10.2 读作旧稿自述/推断 |
| `REPORT.md:81`（§2.2 硬件行） | “正文称全部运行在单张 RTX 3090…；**442 口径待核**（7B×wiki200 来源为 `8×H200`）” | 明确“正文称”；442 已标待核 | 不误导；仍须注明 `8×H200` 为未核实冻结文字 |
| `REPORT.md:83`（§2.2 段） | 引 “All `$442$` controlled runs … single NVIDIA RTX 3090…”；“若 442 含这些 7B 结转运行，则‘单卡 3090’表述不成立；…故标为**待核**，不当作已证矛盾” | 稿件引文 + 条件判断；`full 8×H200 nodes` 为冻结来源文字，原集群未核 | 条件句不是已证矛盾；不得写成“原集群证实 3090 表述错误”或“原集群没跑”（报告 §10.3 `:522-524`） |
| `REPORT.md:290-291`（§6 P2） | “442 runs 口径待核与 196 cells 未证”；“与同篇 7B×wiki200 的 `full 8×H200 nodes` 口径不一致；442 的范围…待核” | 待核；不一致指稿件文字 vs 冻结来源文字（两者均非本次硬件核实） | 不构成已核硬件冲突；原集群/逐 run GPU 归属仍 `[欠]`（本文件 §3.2–§3.3） |
| `REPORT.md:494`（§10 引言） | “244 仅按 DONE+MANIFEST 交集定义；246/442 来源拆分属推断” | 正确限定（`[报告-复核]`） | 无 |
| `REPORT.md:507,512`（§10.2） | “98×2=196 … 仅数值吻合；不是 196 runs；246/442 拆分属推断”；“不能当作 442 个训练 run 的已证事实” | 已复算（98×2 臂级）与推断边界分开 | 无 |
| `REPORT.md:535`（§10.4） | 禁止 `231 + 15 + 196 = 442 runs`、`244+196=440`、`196+12=208` 等 | 单位/口径不可混加 | 无 |
| 本文件 §0 结论先行、§3 版本提示、§3.1 禁止相加、§3.2 稿件自述/结论、§3.3 第 1 项、§6.1 Know-B 行、§6.2 负责人回报行、§6.3 第 7/8/10 项、§8、§9.1 Know-B 行、§9.2 第 1 项 | 旧 442 与 246 的表述 | 本次逐处核对后：旧 `442` 统一标为 `e1b87bb` 稿件自述/论文文字推断（非已复算事实）；`368432c4` 口径标未实核；`196` 标臂级、非训练 run；`12+12` 标冻结路径、非 24 个已核实 run | 已澄清：保留历史表述，未把旧 442 当现稿或已复算事实 |

核查结论：两份报告没有任何一处把 `442 controlled runs` 写成已复算的 442 个训练 run；`REPORT.md` 的 `:78` 行因把拆分直接列在“覆盖与数量”列，单读有误导风险，已在本表与 §10.1 附来源限定（`REPORT.md` 历史原文保持不改，其 §10.2 已有同义限定）。

### 10.3 `196 macro cells` / `98×2=196` 逐处核对

- **`REPORT.md` 出现点**（共 22 行，均逐行核过）：
  - 历史表述区：`:16`（§0.2）、`:78`（§2.2 表）、`:80`（§2.2 表）、`:83`（§2.2 段）、`:84`（§2.2 段）、`:252`（§5 表）、`:290-292`（§6 P2）——均把 196 写成“论文自述/未证/无 cell 级证据”；未把 196 写成独立训练 run。
  - 勘误与禁止混加区：`:8`（顶部勘误引言）、`:494`（§10 引言）、`:507`、`:509`、`:510`、`:511`、`:512`、`:513`（§10.2）、`:533`（§10.4 表）、`:535`、`:536`（§10.4）、`:572`、`:573`（§10.5 命令）——明确写出 `98×2=196` 是本地**臂级评估记录**、与原文 196 **仅数值吻合**、不是 196 runs、不等同原文 196 定义；`108` 预注册行 ≠ `98` scored/tie 行 ≠ `98×2=196` 臂级记录。
  - 精确化提示：历史区的“本机无 cell 级证据 / 196 未证”应读作报告 §10.2 `:510,513` 的精确说法——“原文 196 的定义/来源未在冻结数据记录；本地仅可计得 98 行 × 2 臂 = 196 条臂级评估记录（仅数值吻合）”，不是“196 完全没有本地记录”。
- **与计数无关的 `196`**：本文件 §1、§5.3、§7 的 NVIDIA 驱动版本 `580.196.07` 含子串 `196`，与计数无关；`REPORT.md` 无该驱动版本串，其 22 处均属上列与计数相关的行。
- **本文件出现点**：§0、§3 版本提示、§3.1 `Qwen2.5-7B` 行与禁止相加、§3.2 结论、§3.3 第 1/2 项、§6.1、§6.2、§6.3 第 7/8 项、§8、§9.1 两行、§9.2 第 1 项——本次均附“旧稿自述/未证/臂级评估记录、非 196 个训练 run”限定；§9.1 已写“即使成立也不是 196 个训练 run”。
- **关键补强（`[报告-复核]`，报告 §10.3 `:519`）**：`scored_pairs.csv` 的 `run_dir_mix`/`run_dir_qa` 唯一路径只有 **12** 个（6 pair × 2 臂）。因此即使按“98 行 × 2 臂”计得 196 条臂级评估记录，它们也不是 196 个独立 run 目录、更不是 196 次独立训练；`196` 对应多少个不同 run 在本机冻结记录中**未知**。
- 核查结论：无一处把 196 写成 196 个训练 run；唯一可能被误读为“本地已有 196 个 cell 证据”的是把 98 行 ×2 臂直接称为 cell，已由 §10.1 第 2 条与报告 §10.2/§10.3 限定。

### 10.4 `单张 NVIDIA RTX 3090 (24 GiB)` 表述逐处核对

| 文件 / 位置 | 原文表述（节录） | 语境 | 是否误导 → 范围澄清 |
|---|---|---|---|
| `REPORT.md:81` | “正文称全部运行在单张 RTX 3090 (24 GiB)…；442 口径待核” | 稿件自述（`paper/allocation/main.tex:369`） | 已属性化为“正文称”，不误导；仍须注明 442 构成未定 |
| `REPORT.md:83` | “All `$442$` controlled runs … single NVIDIA RTX 3090 (24 GiB) GPUs”，后接“若含 7B 结转…不成立…待核” | 稿件引文 + 条件判断 | 条件句不是已证事实；`full 8×H200 nodes`/`h800_elastic` 仅为未核实冻结文字 |
| `REPORT.md:291` | “All 442 controlled runs … single NVIDIA RTX 3090 (24 GiB)” 与 `full 8×H200 nodes` 口径不一致 | P2 问题清单 | 同上；只把“口径不一致（稿件文字 vs 冻结文字）”列为待核，不当作原集群硬件结论 |
| 本文件 §3.2 稿件自述、§3.2 结论 | “全部 442 controlled runs 在单张 NVIDIA RTX 3090…执行”；“若包含，单卡 3090 表述与冻结文字不一致” | 稿件自述与结论 | 本次已加 §10 范围澄清：均为 `e1b87bb` 稿件自述，非已复算事实；原集群未核，逐 run GPU 归属 `[欠]` |
| 非该稿件自述的 `3090` 语境 | `REPORT.md:24`（探针 7 张 3090）、`:154`（7B 单卡 24GB 不可容）、`:204-206`（探针 7 卡占用）、`:241,312`（1.5B 补跑 2×3090 成本估算）、`:315`（7B 需 6 张空闲 3090）、`:470`（hostname `good3090`）；本文件 §1、§2.2、§3.2（上两行以外的容量/主机语境）、§3.3、§4.2、§4.3、§5.3、§6.2、§6.3、§7、§8、§9.2 的同类语境 | 主机/容量/成本/补跑估算 | 不证明也不反驳稿件“全部 442 controlled runs 单卡 3090”：`7×RTX 3090` 只是当前主机总线枚举、NVML 失败、空闲/占用未测；7B 需 fp32 6 / bf16 5 卡是容量探针；1.5B 2-card ≈ 0.81h/9 cells 是历史配置/成本估算 |

核查结论：两份报告没有把 `单张 3090` 当作已核实事实；它只是 `e1b87bb` 稿件自述，逐 run GPU 型号/卡数/UUID 均无报告级证据（`[欠]`）。若 442 含 7B 结转，则与冻结来源文字 `full 8×H200 nodes`（同源根 `h800_elastic`）不一致；这两种冻结文字本身都未在本次或报告中得到原集群核实。

### 10.5 明确未知（`[欠]`；证据不足不补写）

1. `442 controlled runs` 的构成/统计边界：是否含 7B 结转、是否含 196 macro cells、`231`/`15`/`196` 各自如何计数、`controlled runs` 单位是否与评估臂混用——**未知**（报告 §10.2 `:512`：拆分属推断；冻结数据无独立计数）。
2. 原稿 `196 cross-scale macro cells` 的定义/生成式、是否等同 `98×2=196` 条臂级记录、乃至 98×2 记录由多少独立 run 产生（唯一路径仅 12 个）——**未知**（报告 §10.2 `:510`、§10.3 `:519`）。
3. `368432c4` 的 `244=229+15` 中 229/15 的逐目录模型归属（本地 `model_path` 仅 84/11，149 个缺键不可推断）、`196=98 resolved cells×2 arms` 的 `resolved cells` 定义、`7B primary 12 + extended 12` 与冻结路径是否同义——**未知/未实核**（本文件 §9.1）。
4. 7B 的 12+12 冻结路径在原集群是否存在目录/metrics/generations/DONE、`7B×c200` 原集群状态、`full 8×H200 nodes` 与 `h800_elastic` 何者为真实硬件——**未知**（报告 §10.3 `:521-524`）。
5. Know-B 逐 run 的 GPU 型号/卡数/UUID/占用归属、运行时间与节点——报告中**不存在**；当前主机仅总线可见 7×RTX 3090 且 NVML 失败，空闲/占用未测（本文件 §3.2、§3.3、§5.3）。
6. `knowledge-restored` 在 `a870700` 之后的当前状态、`368432c4` 与 `1d9f226c` 的实际 commit/diff/校验器输出/PDF——**未访问、未实核**（本文件 §9.2 第 4 条）。
7. 任何把旧 `442`、`196` 或单 3090 表述升级为“已核实”的结论——证据不足，**未知**，不得补写。

### 10.6 文档一致性、diff 与复核命令

- `REPORT.md` **未改**：仍为 `41e08c13a3` 的 622 行，blob `225636d107b77b52865dd30ca8b522c5bf427088`，文件 sha256 `a311724044ef64c6e6c30c93a598154251a4818f77f7f6f0654749d6bc01a4d0`；`git diff 41e08c13a3 HEAD -- …/REPORT.md` 为空。所有历史原文保留，范围澄清以本文件（§3.2、§6.3、§9、§10）追加。
- 本文件仅作限定性澄清：**未修改任何数值**（244 / 84 / 11 / 149 / 108 / 98 / 94+4 / 12+12 / 0/12 / 24 路径 / 98×2=196 臂级均与 `REPORT.md` §10 一致）；补入的来源限定包括：旧 `442`/`196` 为稿件自述而非已复算事实、`196` 为臂级评估记录而非训练 run（且唯一路径 12）、`12+12` 为冻结路径而非 24 个已核实 run、`8×H200` 仅为未核实冻结文字、负责人回报未实核。
- 一致性复核要点（命令在 ToFu 工作树根只读执行）：
  - `wc -l …/REPORT.md` → `622`；`sha256sum …/REPORT.md` → `a3117240…`（与上文一致）
  - `git rev-parse 41e08c13a3:…/REPORT.md` → `225636d107b77b52865dd30ca8b522c5bf427088`
  - `git diff 41e08c13a3 HEAD -- …/REPORT.md` → 空
  - `git diff --stat` → 仅本文件（`PER_MANUSCRIPT_MODEL_HARDWARE_EVIDENCE.md`）修改
  - `grep -n '442' …/REPORT.md` → `16,78,81,83,290,291,494,507,512,535`（逐行见 §10.2）
  - `grep -n '196' …/REPORT.md` → `8,16,78,80,83,84,252,290,291,292,494,507,509,510,511,512,513,533,535,536,572,573`（逐行见 §10.3）
  - `grep -nE '196 ?个?训练 ?run' …/PER_MANUSCRIPT_MODEL_HARDWARE_EVIDENCE.md` → 多处匹配（§0、§3 版本提示、§3.1、§6.1/§6.2、§6.3、§9.1、§9.2、§10 等）；逐条核上下文均为“非/不是/不能等同 196 个训练 run”或“不可当作”列，无一处肯定把 196 记为 196 个训练 run
  - `grep -nE '24 个已核实 ?run|24 runs' …` → 仅出现在否定、“不可当作”列或“禁止相加”语境（§0、§3.1、§3.2、§6.1、§6.3、§9.2、§10 与 `REPORT.md` §10.4 `:535`）
- 结论：两份报告在 442 / 196 / 单 3090 三项上无新的数值冲突；本次把“旧稿自述 vs 已复算事实 vs 未实核负责人回报”逐处标清，并保持 `REPORT.md` 历史原文与 blob 不变；所有未核事项明确标为未知/`[欠]`。
