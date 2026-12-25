# 只读审查：三篇独立稿件的模型覆盖、训练资源发现机制与"可用 / 在用 / 缺数据"证据

- 审查对象：`/mnt/rangehow/github-recovery-2026-11/knowledge-restored`（现场只读）
- 审查基线：`HEAD = e1b87bb`（`2026-12-23 11:10:03 +0800`，`polish(know-c)`）；**当时现场观测**：工作树有 58 条未提交变更（28 M + 30 ??；含三份 `main.pdf` 于 `2026-12-24 02:18–02:23` 被再次生成）——该 58 条历史计数与 Dec-24 工作树 PDF 哈希现已不可从当前树复原（当前仅 12 条 untracked）。**会话期间现场另由其他 Worker 推进到 `e46d2b9`（2026-12-25 09:00:39 +0800）；delta 与影响见 §1.1。**
- 本报告落盘：ToFu 独立树 `worker/asgn-e4c8365461f2`（已先合并 `main = b0e9a00ff0`），不改动 knowledge-restored、ToFu 数据库、部署或任何其他工作区。
- 只读约束执行情况：未启动任何实例/训练/渲染/部署；未查询任何数据库；未访问外网或付费接口；未重放历史操作；模型文件只读取目录与 `.safetensors` 字节大小，不加载权重、不下载。
- 现场沙箱内直接运行 `nvidia-smi --query-gpu=...` 返回 `Failed to initialize NVML: Unknown Error`，因此"在用"GPU 证据取自已落盘的最新探针 `reports/gpu_probe/20261221T100650Z.*`，不是本次实时测量（见 §3.4）。
- **勘误（2026-12-25，只读复核；按 f900 独立复核收紧口径）**：Know-B 的 244（DONE+MANIFEST 交集）、98×2 与原文 196 仅数值吻合、12+12 个 7B 冻结路径（本机不可见、原集群未核）、48 摘要与历史时点限定见文末 §10；该节为增量追加，保留上文历史原文。

---

## 0. 结论摘要（先看这六条）

1. **三篇独立稿件的实际模型覆盖远小于仓库里存在的证据**：
   - Know-A（`paper/main.tex`）：2 个编码器（`gte-multilingual-base`、`BAAI/bge-large-en-v1.5`）+ 2 个读者/跨族判官（`Qwen/Qwen2.5-7B-Instruct` ↔ `meta-llama/Meta-Llama-3.1-8B-Instruct`）。
   - Know-B（`paper/allocation/main.tex`）：`Qwen3-0.6B-Base`（231 runs）+ Google `Gemma-2B`（2.51B，15 runs）+ `Qwen2.5-7B`（**196 未证**：论文自述 196 个 cross-scale macro cells，本机只有 108 行预注册/98 行 scored pairs，无 cell 级证据；7B×wiki200 来自既有 `8×H200` 运行，**442 runs 口径待核**——哪些 run 计入、是否含这些 7B 结转与 196 macro cells 尚无法从本机数据核对；7B×c200 未跑）。
   - Know-C / ULP-Scope（`paper/mechanism/main.tex`）：`Qwen3-0.6B-Base`、`Qwen2.5-1.5B`、Google `Gemma-2B`（2.506B）；方法本身（ULP-Scope online/midrun/SR）只在 `Qwen3-0.6B` 与 `Gemma-2B` 上测过；`Qwen2.5-1.5B` 只有基线/对照臂（bf16、bf16_fp32opt、fp32、kahan、remat100、sr，6 支；均无 `ulp_scope*` 臂）。
2. **ULP-Scope 的"同族放大"与"跨代对照"都是缺口，而不是已覆盖的轴**：
   - 论文摘要/贡献声称 "`3` model scales (`0.6B`–`2.5B`), `2` architecture families (`Qwen` and `Gemma`)"，但这三个模型把**规模、代际、家族**三者绑在一起：`Qwen3-0.6B`（Qwen3 代）vs `Qwen2.5-1.5B`（Qwen2.5 代）既跨代又不同规模；`Gemma-2B` 又换家族且规模再变。不存在同族等条件放大序列，也不存在同规模跨代对照。
   - **同族放大**：`Qwen2.5-3B` 的**旧基线（机制基线）证据**已冻结在 `paper/mechanism/data/cells.json`（25 个 q3b cell：cuda 3 seeds × bf16/fp32/kahan/lr5x/sr；npu 2 seeds × bf16/fp32/kahan/sr + bf16_fp32opt 2）和 `paper/mechanism/data/evalprec_2x2.md`（1 seed：bf16 0.044 vs fp32 0.887）——**这些是旧基线臂，不是 ULP-Scope 方法证据（无任何 `ulp_scope` 臂）**；且**现行 shipped 的 `paper/mechanism/main.tex` 对 "3B" 的提及为 0 次**——Gen-3 重写把这条同族 rung 从正文删掉了（生成表 `tab_em3b.tex`/`tab_arms.tex`/`tab_evalprec.tex` 和校验器仍在）。`Qwen2.5-7B` 只有 2×24GiB 上的容量失败记录（`sevenB_evidence.json`）和两个**空目录** `experiments/results/knowc_gen3_qwen7b/{bf16_lr1e-5_s1,ulp_scope_res_lr1e-5_s1}`；同族 7B 没有结果。
   - **跨代/跨族对照**：`Meta-Llama-3.1-8B` 的 `ccfa_ext_llama8b` run 只有 **epoch-0 基线生成文件**（4 个 generations JSON + config；无 `metrics.jsonl`、无 `MANIFEST.json`、无 `DONE`），不是结果；`Qwen2.5-7B` 同样无结果。
   - **可用但未用的候选**（文件系统上有完整权重，只读统计）：同族放大 `Qwen2.5-3B`（6.17 GB，HF hub）、`Qwen2.5-7B`（15.23 GB，HF hub）、`gemma-2-9b-it`（18.48 GB）、`Qwen3-8B`（16.38 GB）；跨代/对照 `Qwen2.5-0.5B`（0.99 GB）、`Qwen3.5-9B`（19.31 GB，12-23 新增）、`Olmo-3-7B-Instruct`（14.60 GB，12-23 新增）、`Meta-Llama-3.1-8B`（16.06 GB）。
3. **训练资源发现机制存在且可审计**，分两层：GPU 场地发现（`reports/gpu_env.sh` → `systemd-run --user` 瞬时 unit；`reports/gpu_probe/gpu_probe.py`；`experiments/launch.py` 的 `nvidia-smi --query-gpu=index,memory.free` + `pick_gpus` + `--min-free-mb`；`results/posthoc_a/paperA_cells_runner.py` 的 `--allow-uuids --min-free-mib`）与模型/语料发现（`experiments/configs/*.json` 硬编码 HF snapshot 路径；`reports/bc_experiment_plan_20261213/verify.py` 扫描两个 HF hub 的 `*.safetensors`；`directions/*/code/cells.py` 仍指向已不存在的 `/mnt/dolphinfs`）。
4. **7B 的"不可行"只在 2 卡分区成立，不是整机结论**：`results/paper_c_evidence/probe_7b_capacity.json` 给出 fp32 `min_gpus_at_24Gb_zero3 = 6`、bf16 `= 5`；最新探针 `20261221T100650Z` 显示本机 `7` 张 3090 全部 `cuInit=0`、7/7 matmul 通过（12-13 的 `8 on bus / 7 bound / 6 NVML` 已恢复），但**同一快照里 7 张卡均被 python 进程占用（探针只记 PID/进程名/显存，未记 argv/cwd，归属未记录）**（19.1/2.8/7.1/8.8/21.3/14.8/15.6 GiB used）——只能说明探针时卡非空闲，不能断言占用方是谁。
5. **Gen-3/Gen-6 重写后，三篇论文的数值校验链全部失效，且 live gate 记录与 shipped PDF 不一致**（与"缺数据证据/数值对照"直接相关，属于跨条目发现）：
   - 三篇 `main.tex`/sections 的 `\nm{` 宏计数均为 **0**（全部改成硬编码数字）。
   - `paper/mechanism`: `check_numbers.py` rc=1（456 problems；"0 macros used in main.tex"）；`check_artifacts.py` rc=1（488 problems）；`check_7b_evidence.py` rc=1（10 FAIL）。
   - `paper/figs/check_numbers.py`（Know-A）直接崩溃：`FileNotFoundError: .../paper/sections/analysis.tex`（Gen-3 重写删除了 `analysis.tex`，但校验器仍读它）。
   - `paper/allocation/scripts/check_numbers.py`（Know-B）rc=1（"CHECK FAILED ... main.tex does not state ..."）。
   - `review/check_shipped.py` rc=1：`6 failure(s): 3 shipped PDF(s) not named by a live record, 3 orphan pin(s)`；live record（`gate_20261220T203151Z...`）仍钉 `A=33bb3457… / B=fc83746b… / C=7d4841f7…`，而 e1b87bb HEAD PDF 为 `A=bf718060… / B=f9cd7470… / C=8e34d0a7…`（17/14/14 页），当时工作树（Dec 24 重生成）又分别是 `A=2fb88d13… / B=4a6ab3d7… / C=d7920cf8…`（历史观测，现已不存在）。
6. **冻结链复核（只读）与 `ccfa_ext.json` 原快照/新版区别**：`ccfa_ext.json`（原快照 20:41:25）的 14 个 frozen cell 摘要全部 match，但其 `excluded` 两 cell 均已于 20:49/20:57 完成（`no MANIFEST.json` 已为假），且遗漏 16 个已完成 cell（gemma +14、q06b +2）+ 未覆盖 18-cell `ccfa_ext_q06b_ulpscope`；当前重跑 freeze 会得 30 complete / 1 excluded（`q06b_ships200_remat50_s1`）。其余冻结链（`natural_docs*`、`repl_collapse`、`sevenB_evidence`、`repl_*`、`repl_arms`、`repl_cluster_ci`）digest 复核均 match；`cells.json`/`summary_{cuda,npu}.json` 无 per-file 哈希、源 `/mnt/dolphinfs` 不可读。详见 §2.3.1–§2.3.2。

---

## 1. 独立稿件清单与身份

`paper/.tofu_paper_meta.json`、`paper/allocation/.tofu_paper_meta.json`、`paper/mechanism/.tofu_paper_meta.json` 均声明 `venue: ICML 2027`、`stage: submission`、`paper_type: long`、`entry_tex: main.tex`。当前独立稿件恰为 3 篇：

| 代号 | 入口 | 标题（HEAD 源） | HEAD PDF | 页数 |
|---|---|---|---|---:|
| Know-A | `paper/main.tex`（107 行，`\input` 7 个 `paper/sections/*.tex`） | *Scale-Calibrated Sub-Kilobyte Document Addressing and Claim-Verified Abstention for Compact Retrieval-Augmented Systems* | `bf718060e84f7bd0…`（e1b87bb HEAD；当时工作树 Dec-24 再生 `2fb88d13…`，现已不存在） | 17 |
| Know-B | `paper/allocation/main.tex`（579 行，自包含） | *When Excess-Loss Mixing Breaks Down: Finite-Corpus Reference-Model Collapse, Rolling-EMA Mirror Descent, and Allocation Trade-Offs in Knowledge Injection* | `f9cd7470549027bd…`（e1b87bb HEAD；当时工作树 `4a6ab3d7…`，现已不存在） | 14 |
| Know-C | `paper/mechanism/main.tex`（637 行，自包含） | *ULP-Scope: Diagnosing Silent BF16 Extraction Collapse, Preventing SR Random-Walk Drift, and Self-Healing Knowledge Injection* | `8e34d0a7c1c7886d…`（e1b87bb HEAD；当时工作树 `d7920cf8…`，现已不存在） | 14 |

其他非当前稿件：`paper/framings/{A_synthetic_data,B_amortized_hypernetwork,C_selective_training}.tex`（旧立意片段）；`submissions/acl2027_knowledge/{A,C}`（ACL 2027 旧投稿存档）；`supplementary/out/analysis/{allocation,mechanism}/main.tex`（旧补充包副本）。`paper/.tofu/paper_generations/gen_1/mechanism/` 保存着 Gen-3 重写前的 mechanism 全套（`main.tex`/scripts/tables，见 §6）。

### 1.1 现场基线变化（live delta：e1b87bb → e46d2b9，2026-12-25）

- 审查开始时现场 `HEAD = e1b87bb`（2026-12-23 11:10:03 +0800）；**当时观察**工作树 58 条 dirty（28 M + 30 ??）——属历史观测，当前树已无法复原该计数（现仅余 12 条 untracked）。
- 本次会话期间（非本 Worker 行为）另一个提交序列把 `main` 推进到 `e46d2b9`（`Merge 'worker/asgn-6bad8f9cae81' into 'main'`，2026-12-25 09:00:39 +0800），共 10 个 commit；与审查直接相关的是 `d750ee7 paper/mechanism: fix Know-C scale/coverage wording after claim audit`：
  - `3 model scales (0.6B–2.5B)` → `3 model settings (0.6B–2.5B; Qwen2.5-1.5B is baseline-only with no ULP-Scope arm)`（`paper/mechanism/main.tex:86`）；
  - Table 1 caption 增加 “`Qwen2.5-1.5B` is a baseline-only replication (no ULP-Scope arm); ULP-Scope is evaluated on `Qwen3-0.6B` and `Gemma-2B`.”（`:217`）；
  - Architectural Sensitivity 段改为实际覆盖：localization sweep = Qwen3-0.6B + Gemma-2B，LR audit = Qwen3-0.6B only；
  - Limitations 增加 “`Qwen3-0.6B` and `Qwen2.5-1.5B` … different Qwen generations, so scale and generation are confounded; … ‘two families’ means Qwen vs. Gemma, not a within-family scaling series”（`:387`）。
- 该提交**不改数值、不改 `data/`/`scripts/`/`tables/`/`Makefile`**（`git diff e1b87bb..e46d2b9 --stat -- paper/mechanism/{data,scripts,tables,Makefile}` 为空）；此外还改了 `paper/mechanism/figs/make_gen3_knowc_figs.py`（Fig 3(a) 图例 `Qwen (0.6B/1.5B)`→`Qwen3-0.6B`）并重生成 `figs/fig3_mlp_localization_memory.{pdf,svg}` 与 `main.pdf`（已核 diff：无数值改动；上面的 `--stat` 过滤不覆盖 `figs/`）。`main.tex` 的 `\nm{` 仍为 0；`ccfa_ext.json` 仍为 14 cells + 2 个陈旧 excluded（§2.3.1 结论不变）；`3B` 提及仍为 0 次；`review/check_shipped.py` 仍 rc=1（6 failures）；三份 PDF 现为 `paper/main.pdf 6de900c0…`（17 pp）、`paper/allocation/main.pdf 41a965a4…`（14 pp）、`paper/mechanism/main.pdf 57e8febd…`（15 pp）。**当时观察**工作树 dirty 由 58 降至 12（当前仅能验证 12 条全为残余 untracked；`b7f79b6` 提交了 tofu-figure-cli 12-24 再生，另有其他 worker 修表格/图）。
- **影响**：本报告 §2–§6 分析以 `e1b87bb` 为基线；§0 第 2 条关于 “3 scales / 2 families 混杂”的**文字**问题已在 `e46d2b9` 上由 `d750ee7` 部分修正，但方法覆盖仍只有 0.6B + Gemma-2B、1.5B 仍无方法臂、3B 仍为旧基线非方法证据、7B/8B 仍缺数据；`ccfa_ext`/freeze/校验器结论不受影响。

---

## 2. 每篇稿件的模型覆盖（以现行 shipped 源为口径）

### 2.1 Know-A（`paper/main.tex` + `paper/sections/*.tex`）

| 角色 | 模型 | 证据（源 / 数据 / 本机权重） |
|---|---|---|
| 稠密 / 学习稀疏编码器 | `Alibaba-NLP/gte-multilingual-base`（768-d CLS，Matryoshka + 8-bit PQ + sparse impact head） | `paper/sections/appendix.tex`（`tab:app_repro_hparams`，`\texttt{Alibaba-NLP/gte-multilingual-base}`）；`paper/scripts/run_knowa_gen5_scale50k.py:411` / `run_knowa_gen6_addons.py:245` 指向 `/mnt/rangehow/models/gte-multilingual-base`；本机存在（0.61 GB 权重） |
| 编码器（byte-matched / 2×2 / recite eval） | `BAAI/bge-large-en-v1.5`（1,024-d） | `paper/sections/appendix.tex`；`paper/scripts/run_byte_matched_addressing.py:221` 指向 HF snapshot `…/models--BAAI--bge-large-en-v1.5/snapshots/d4aa6901…`；本机 HF hub 存在（1.34 GB 权重） |
| 读者 + 跨族判官 | `Qwen/Qwen2.5-7B-Instruct` ↔ `meta-llama/Meta-Llama-3.1-8B-Instruct` | `paper/sections/appendix.tex`（"Reader \& Cross-Family Judges"）；`run_cck_2x2_disentangle.py:259-260` 等调用本地 vLLM `http://127.0.0.1:8105/v1`（Qwen2.5-7B-Instruct）与 `:8106/v1`（Meta-Llama-3.1-8B-Instruct）；校准阈值 `τ* = -0.125`（Qwen）/ `-1.249`（Llama），`n_cal=60 / n_test=240`，2,400-eval 5×2，300-QA gate，greedy `T=0, seed 42` |
| 权重大小 | `/mnt/rangehow/models/Qwen2.5-7B-Instruct` 15.23 GB；`/mnt/rangehow/models/Meta-Llama-3.1-8B-Instruct` 16.06 GB | 只读目录 + safetensors 大小 |

- Know-A **不再声称**注入 store 训练：Gen-3 稿中无 `Qwen3-0.6B` / `Qwen2.5-1.5B` / `3B` store 字样；但仓库里仍有上一代 M8a 3B news store 的冻结行 `paper/figs/data/m8a_gv_3b_row.json`、表 `paper/figs/tables/app_m8a_gv_3b_tab.tex`，且 `paper/figs/check_numbers.py` 有 52 行（55 处）`m8a` 引用；`paper/figs/data/models.csv` 仍是旧数据（337 行：`Qwen3-0.6B-Base` 195、`Qwen2.5-1.5B-Instruct` 51、`Qwen2.5-1.5B` 45、`qwen3-0.6b` 30、`Qwen2.5-3B` 15、`Qwen2.5-3B-Instruct` 1 等轨迹）。这些属于**数据仍在、正文与校验器错位**，不是现行模型覆盖。
- 语料侧：`paper/data/knowa_gen5..gen8_*.json` 冻结了规模扫描结果（N 171→956,566，Heaps R²=0.9968）；但百万语料由 `paper/scripts/run_knowa_gen7_1M_and_cckopt.py` 现场 `load_dataset("hotpot_qa","fullwiki")` 等构建（本机 HF hub 未发现 hotpot_qa/squad 数据集目录），不是本地可离线重建的冻结语料。

### 2.2 Know-B（`paper/allocation/main.tex`）

| 模型 | 覆盖与数量 | 证据 |
|---|---|---|
| `Qwen3-0.6B-Base` | 231 runs（micro-allocation、3×2 decoupling、DWA、Kendall、K=3 multi-domain、N=1,000 Wiki） | 摘要/§+ `paper/allocation/main.tex:369`：442 runs 分解 = 231 Qwen3-0.6B-Base + 15 Gemma-2B + 196 cross-scale macro cells；`paper/allocation/data/` 冻结 244 个 `MANIFEST.json`（84 个 `model_path=/mnt/rangehow/models/Qwen3-0.6B-Base`） |
| Google `Gemma-2B`（2.51B） | 15 runs（wide-bound DoReMi-Retention 等） | `paper/allocation/main.tex:236-256`；`paper/allocation/data/` 中 `gemma2b` 相关 15 个 manifest（如 `gen6_decouple_k3_gemma/gemma2b_ships200_doremi_retention_wide_s{1,2}`，各含 `overall_em 0.748` 等）；本机 `/mnt/rangehow/models/gemma-2b` 5.01 GB |
| `Qwen2.5-7B` | 自述 196 cross-scale macro cells（**未证**：本机无 cell 级证据，仅 108 行预注册/98 行 scored pairs，见 §2.2）；7B×wiki200 的 108 行预注册测试（94 decisive + 4 tie = 98/108 resolved；10 unresolved）；7B×c200 未跑 | `paper/allocation/data/matrix_cells.csv`；`status_report.md`；`directions/B_supervision/results/grid/CAPACITY_REQUEST_7B_c200.json`；本机 HF hub `models--Qwen--Qwen2.5-7B` 15.23 GB（snapshot `d149729398…`） |
| 硬件 | 正文称全部运行在单张 RTX 3090 (24 GiB)（`batch 8` for K=2 / `9` for K=3；BF16 compute + FP32 master + AdamW） | `paper/allocation/main.tex:369`；**442 口径待核（7B×wiki200 来源为 `8×H200`，见下）** |

- **442 runs 范围待核（非既定矛盾）**：`paper/allocation/main.tex:369` 称 “All $442$ controlled runs … execute … on single NVIDIA RTX 3090 (24 GiB) GPUs”，但同篇 7B×wiki200 的数据来源是 `full 8×H200 nodes`（`paper/allocation/data/status_report.md:56-57`，`root.shxs_training_cluster.hadoop-aipnlp.h800_elastic`）。**442 的统计范围尚无法从本机冻结数据核对**：若 442 含这些 7B 结转运行，则“单卡 3090”表述不成立；若不含，需说明 442 的构成与 7B 结转/196 macro cells 的边界；故标为**待核**，不当作已证矛盾。
- **196 cells 未证**：`main.tex:369` 的 `196 cross-scale macro cells` 在本机冻结数据中无 cell 级证据（未验证）——本地仅有 `predictions_preregistered.csv` 108 行（文件 109 行含表头）、`scored_pairs.csv` 98 行（94 decisive + 4 tie）、`dispositions.csv` 108 行；`knowb_gen3_macro_audit.json` 只有 `7b_wiki200`/`06b_synth`/`7b_crossover_intervals` 聚合；244 个 `MANIFEST.json` 中没有 7B 的 `model_path`/运行目录（仅 q06b/gemma2b/decouple/k3/deconfounded）。故 196 只是论文自述计数，**未证**。
- 7B wiki200 数值是**从既有集群运行结转**（`/mnt/dolphinfs` 已不存在：`ls /mnt/dolphinfs` → `No such file or directory`），只有冻结 CSV（`paper/allocation/data/{scored_pairs,dispositions,predictions_preregistered}.csv`）支撑，不能在本机重算。
- 语料可用性（`reports/bc_experiment_plan_20261213/verify.json`）：`c200` (`fictional_v2_200`)、`ships200`、`natural_wiki` 存在；`c400`、`s500` **不存在**；`wiki200` 原版缺失（`data_rebuild/data/wiki200` 明确"NOT the paper's"且不同源）；`wiki415` 原版路径未在检查表内、仅在 `data_rebuild/data/wiki415` 存在重建版。

### 2.3 Know-C / ULP-Scope（`paper/mechanism/main.tex`）

| 模型 | 现行稿件角色与种子 | 方法覆盖（ULP-Scope） |
|---|---|---|
| `Qwen3-0.6B-Base`（0.596B，Qwen3ForCausalLM） | ships200 3 seeds core；natural_wiki 3 seeds；35-run SR-drift audit | 有：ULP-Res online/ midrun / ULP-SR |
| `Qwen2.5-1.5B`（1.54B，Qwen2ForCausalLM） | ships200 / c200 / natural_wiki 各 3 seeds | **无**：`repl_arms.json` 的 6 个基线/对照臂（bf16、bf16_fp32opt、fp32、kahan、remat100、sr；33 cells）与 `natural_docs_15b.json` 的 3 臂（fp32、bf16、kahan；9 cells）均无 `ulp_scope*` 臂 |
| Google `Gemma-2B`（2.506B，GemmaForCausalLM） | ships200 2 seeds core；natural_wiki 2 seeds core | 有：ULP-Res online；midrun（15 ep 剩 10 ep） |
| （未进正文）`Qwen2.5-3B` | **旧基线 / 机制基线证据（非 ULP-Scope 方法证据）**：`cells.json` 25 cells（cuda 3 seeds × bf16/fp32/kahan/lr5x/sr；npu 2 seeds × bf16/fp32/kahan/sr + bf16_fp32opt 2）；`evalprec_2x2.md` 1 seed（bf16 0.031–0.044 vs fp32 0.887，20 ep） | **无**：没有任何 `ulp_scope_online/midrun/sr` 臂；只有 bf16/bf16_fp32opt/fp32/kahan/sr/lr5x 旧基线 |

- 论文自述覆盖（`paper/mechanism/main.tex:86`）："`3` model scales (`0.6B`--`2.5B`), `2` architecture families (`Qwen` and `Gemma`)"；`:204` 列出三模型与语料（`ships200` 200 docs / 480 held-out + 480 paraphrase + 480 cloze；`c200` 200 biographies；`natural_wiki` 171 real post-cutoff articles / 175 held-out QA）；`:382` Limits 写 "validating \ULPSR{} and \ULPRes{} inside `7B`--`70B` distributed FSDP/ZeRO-3 pipelines remains an engineering next step"（**未写 7B 2-card 实测容量不足数字**；`check_7b_evidence.py` 因此失败）。
- 冻结数据 `paper/mechanism/data/` **完全没有 `ulp_scope`**：`grep -rl "ulp_scope\|ULPRes\|ulp_scope_online\|ulp_scope_midrun\|ulp_scope_sr" paper/mechanism/data/*.json` 返回 0 个文件；`freeze_ccfa_ext.py` 的 `SRC` 只有 `ccfa_ext_gemma2b` 与 `ccfa_ext_q06b`，不含 `ccfa_ext_q06b_ulpscope`（18 cells）与 `ccfa_ext_llama8b`。

#### 2.3.1 `ccfa_ext.json` 冻结链复核：原快照 vs 当前/新版（只读）

- **原快照**（`paper/mechanism/data/ccfa_ext.json`，mtime `2026-12-21 20:41:25 +0800`，由 `scripts/freeze_ccfa_ext.py` 生成）：
  - `families` = `gemma2b` 6 cells + `q06b` 8 cells = **14 complete cells**，全部为 `ships200`、seed 1、旧基线/机制臂：`gemma2b` = bf16, bf16_fp32opt, fp32, kahan, selective_mlp_kahan, sr；`q06b` = bf16, fp32, kahan_bf16res, kahan, remat5, selective_attn_kahan, selective_mlp_kahan, sr。**无 `kahan_bf16`、无第二 seed、无 natural_wiki、无任何 ULP-Scope 臂。**
  - `excluded` = `[gemma2b_ships200_selective_attn_kahan_s1, q06b_ships200_remat10_s1]`，reason 均写 `no MANIFEST.json (unfinished cell)`。
  - 每 cell 的 `manifest_sha256` / `config_sha256` 记录在 JSON 内；本次逐一复算：**14/14 与当前 `experiments/results/.../{MANIFEST,config}.json` 完全一致（0 mismatch）**——已冻结的 14 条本身没漂。
  - `tables/numbers_ext.json`（mtime 20:46，93 keys）与 `tables/tab_ext.tex`（14 arm 行）由旧快照生成；`tables/numbers.json` 中 `ext.*` 93 keys 与旧快照一致。
- **陈旧 `excluded` 与遗漏（对照当前目录，不修改现场）**：
  - 两个被记 excluded 的 cell **都已完成**：`q06b_ships200_remat10_s1` 的 `DONE`/`MANIFEST.json` = `20:49`（晚于冻结 `20:41:25`）；`gemma2b_ships200_selective_attn_kahan_s1` 的 `DONE`/`MANIFEST.json` = `20:57`；两目录均有完整 `metrics.jsonl`/generations。即 `excluded` 在冻结当时（20:41）的语义是对的，但冻结后两个 cell 完成、快照未重跑，故 `no MANIFEST.json (unfinished cell)` **对当前树已为假**（是“快照陈旧”，不是 freeze 脚本当时算错）。
  - 若现在重跑 `freeze_ccfa_ext.py`（只读内存模拟，未写盘）：`gemma2b` 会得到 **20 complete / 0 excluded**；`q06b` 会得到 **10 complete / 1 excluded**；合计 **30 complete cells**，唯一 incomplete 为 `q06b_ships200_remat50_s1`（仅有 `config.json` + epoch0 `qa_seen`，无 `MANIFEST.json`/`DONE`，目录 mtime 21:08–21:09），它**不在**原快照的 `excluded` 里。
  - 原快照相对当前 `experiments/results/ccfa_ext_gemma2b` + `ccfa_ext_q06b` 的**遗漏共 16 个已完成 cell**：
    - `gemma2b` +14：`gemma2b_ships200_bf16_s2`、`gemma2b_ships200_kahan_bf16_s{1,2}`、`gemma2b_ships200_selective_attn_kahan_s1`（原 excluded 之一）、`gemma2b_ships200_ulp_scope_{online,midrun}_s{1,2}`（4）、`gemma2b_natural_wiki_{bf16,kahan_bf16,ulp_scope_online}_s{1,2}`（6）；
    - `q06b` +2：`q06b_ships200_remat10_s1`（原 excluded 之一）、`q06b_ships200_remat25_s1`（`DONE` 21:08）。
  - 原快照/`freeze_ccfa_ext.py` **完全未覆盖**的 Gen-3 目录：`experiments/results/ccfa_ext_q06b_ulpscope/`（18 个 complete cell：`q06b_ships200_ulp_scope_{online,midrun}_s{1,2,3}` + `q06b_natural_wiki_{bf16,kahan_bf16,ulp_scope_online,ulp_scope_midrun}_s{1,2,3}`）与 `experiments/results/ccfa_ext_llama8b/`（1 个 incomplete：仅 epoch0）；`freeze_ccfa_ext.py` 的 `SRC` 要覆盖它们必须显式扩展。
- **原快照 vs 新版边界**：原快照只覆盖“seed-1、ships200、旧基线臂”那 14 行，不是 Gen-3 方法/多家族证据；Gen-3 新数据（ULP-Scope 臂、`kahan_bf16`、第二 seed、`natural_wiki`、35-run SR-drift）存在于已提交 raw `experiments/results/`（`ccfa_ext_q06b_ulpscope` 18 cells、`ccfa_ext_gemma2b` 20 cells、`ccfa_ext_q06b` 10 complete、`knowc_gen3_sr_drift` 40 DONE），但**未进任何 `paper/mechanism/data` 冻结 json / snapshot txt**。`check_artifacts.py` 只从旧冻结 `ccfa_ext.json` 的 `families` 派生 `ext.*`（14 arms），不检查其 `excluded` 与 manifest 摘要，也不读 18-cell `q06b_ulpscope` 目录。
- **per-seed 入库 vs 派生快照过期（关键区分）**：
  - **per-seed 入库**：Gen-3 的逐 seed 运行目录已提交进仓库（`git ls-files`：`ccfa_ext_q06b_ulpscope` 194 文件 / 18 metrics / 18 DONE / 18 MANIFEST；`ccfa_ext_gemma2b` 190 / 20 / 20 / 20；`ccfa_ext_q06b` 176 / 10 / 10 / 10；`knowc_gen3_sr_drift` 240 文件 / 40 DONE，逐 seed 为 `RESULT.json` + generations，无 metrics/MANIFEST；`ccfa_ext_llama8b` 5 文件 / 0 DONE），均随 `98912d9`（2026-12-22 11:05:40 +0800）入库；两个原 `excluded` cell 的 DONE/MANIFEST/generations 也已入库。
  - **派生快照过期**：`paper/mechanism/data/ccfa_ext.json` 是 20:41:25 生成、随 `97015f6`（2026-12-21 20:49:13 +0800）提交的旧派生聚合；14 条 frozen digest 仍匹配，但 `families`/`excluded` 未随 per-seed 入库重跑（2 excluded 已完成、漏 16 个已完成 cell、不含 18-cell `q06b_ulpscope`）；`numbers_ext.json`/`tab_ext.tex` 同属旧派生。
  - **结论**：不是 per-seed 数据缺失，而是**派生快照停在上一次 freeze**；Gen-3 per-seed 数据在 repo 内可重算（§8 shell 复核），只需重跑派生冻结。`knowc_gen3_sr_drift` 是 **per-seed 已入库、派生快照从未存在（absent，不是 stale）**。

#### 2.3.2 `paper/mechanism/data` 其余冻结链只读复核（均未写盘）

| 冻结文件 | 快照记录 | 本次只读复核结果 |
|---|---|---|
| `ccfa_ext.json` | 无独立 `*SNAPSHOT.txt`；per-cell `manifest_sha256`/`config_sha256` | 14/14 digests match；`excluded` 陈旧、遗漏 16 completed cells（见 §2.3.1） |
| `natural_docs.json` | `NATURAL_DOCS_SNAPSHOT.txt` | 12/12 输入 sha256 match（`results/paper_c_evidence/natural_wiki/...`）；`natural_docs.json` 自身 digest `fb039880…` match；cells=5（q06b 旧基线） |
| `natural_docs_15b.json` | `NATURAL_DOCS_15B_SNAPSHOT.txt` | 16/16 输入 sha256 match（14 direct + `corpus/MANIFEST.json`→`experiments/natural_docs/data/natural_wiki/MANIFEST.json`、`experiments/configs/natural15b.json`）；`natural_docs_15b.json` digest `614062ef…` match；cells=9 |
| `repl_collapse.json` | `COLLAPSE_SNAPSHOT.txt` | 2/2 corpora `qa.jsonl` sha256 match；12/12 cell `generations-inject-epoch30-heldout.json` sha256 match；`repl_collapse.json` digest `f7e1a007…` match |
| `sevenB_evidence.json` | `SEVENB_EVIDENCE.txt` | 7/7 copied raw 输入 sha256 match（4 条 `(not copied)` 仅记录源哈希）；`sevenB_evidence.json` digest `7084b9b5…` match |
| `repl_summary/runs/frequency_bins/launch_config/REPORT/config` | `REPLICATION_SNAPSHOT.txt` | 6/6 `file` digests 与 `data/repl_*` 副本 match；`launch_config/REPORT/config` 的 `source` 与 `experiments/` match；`summary/runs/frequency_bins` 的 `source` 与重导出的 `scratch/paper_c_refreeze_20261216/` match（`experiments/results/{summary.json,runs.csv,frequency_bins.csv}` 仍是快照头部列出的 15-cell 旧摘要 `bf150534…/46c60864…/6c4d0b24…`） |
| `repl_arms.json` | `provenance.inputs` 内嵌 | 4/4 input sha256 match；`row_count=33`，`repl_runs.csv` sha `e958ca94…` match |
| `repl_cluster_ci.json` | 内嵌 `inputs` | 18/18 path+sha256 match；`matches_frozen=True` |
| `cells.json` / `summary_cuda.json` / `summary_npu.json` | `SNAPSHOT.txt`（仅来源路径 + `DONE cells extracted: 88`） | 无 per-file 哈希可验；源 `/mnt/dolphinfs/...` 已不存在；`len(cells.json)=88` 与计数一致；内容为旧基线 88 cells（63 q06b + 25 q3b，无 `ulp_scope` 臂） |

- 现行 Table 1 的 ULP-Scope / natural_wiki 数值可从 raw run 目录重算并吻合（只读脚本）：
  - `experiments/results/ccfa_ext_q06b_ulpscope/q06b_ships200_ulp_scope_online_s{1,2,3}` → 0.8375/0.7667/0.8292，mean **0.8111**（表 0.8111±.0387）；`…ulp_scope_midrun_s*` → **0.8187**；
  - `q06b_natural_wiki_bf16_s*` → mean **0.0632**；`…ulp_scope_online` → **0.1321**；`…kahan_bf16` → **0.1589**；
  - `ccfa_ext_gemma2b/gemma2b_natural_wiki_bf16_s{1,2}` → **0.0531**；`…ulp_scope_online` → **0.1125**；`…kahan_bf16` → **0.1594**；
  - 这些 raw 目录已提交（`git ls-files`：`ccfa_ext_q06b_ulpscope` 194 个、`ccfa_ext_gemma2b` 190 个、`knowc_gen3_sr_drift` 240 个、`ccfa_ext_llama8b` 5 个），但**未被任何冻结脚本 digest 化**，也不被 `check_artifacts.py` 重算。
- SR-drift 审计：`experiments/results/knowc_gen3_sr_drift/` 共 41 个目录、40 个 `DONE`（缺 `ulp_scope_res_lr2e-5_s2/DONE`），模型均为 `/mnt/rangehow/models/Qwen3-0.6B-Base`；论文引用 "35 runs" = 5 臂 × (3 seeds@5e-6 + 3@1e-5 + paired s1@2e-5)；另有 6 个未引用目录：5 个 s2 high-LR（`bf16_lr2e-5_s2`、`fp32_lr2e-5_s2`、`sr_lr2e-5_s2`、`ulp_scope_res_lr2e-5_s2`、`ulp_scope_sr_lr2e-5_s2`，其中仅 `ulp_scope_res_lr2e-5_s2` 无 DONE）+ 1 个 `fp32_lr2e-5_s3`（有 DONE）。`paper/mechanism/data/*.json` 无任何 `sr_drift`/`dormant_drift` 字段，Table 2 数值只能对 raw `RESULT.json` 复算。

---

## 3. 训练资源发现机制（现有实现与证据）

### 3.1 GPU / CUDA 场地发现

| 机制 | 位置 | 行为与证据 |
|---|---|---|
| 沙箱 → CUDA 桥 | `reports/gpu_env.sh` | 说明 worker 进程树无 `/dev/nvidia*` 的 `O_RDWR`（`cuInit(0)=304`），故经同用户 `systemd-run --user` 瞬时 sibling unit 取得 CUDA；固定解释器 `GPU_ENV_PYTHON=/mnt/rangehow/miniconda3/bin/python`（避免 unit 内 `/usr/bin/python3` 无 torch 的 PATH 陷阱）；透传 `HF_HOME/HF_HUB_OFFLINE/TRANSFORMERS_OFFLINE/CUDA_VISIBLE_DEVICES/CUDA_DEVICE_ORDER/...`；**建议 UUID 而不是 index**（`0000:01:00.0` 掉卡后 index 会移位）；`--selftest` 调 `gpu_probe.py` 并把 JSON/log 写入 `reports/gpu_probe/`；`GPU_ENV_MIN_DEVICES` 默认 7 |
| CUDA 探针 | `reports/gpu_probe/gpu_probe.py` | 依次执行 `nvidia-smi`、`nvidia-smi -L`、`nvidia-smi --query-gpu=...`、`cuInit(0)`（ctypes libcuda）、`torch.cuda.is_available/device_count`、每 device 1024² fp16 matmul、主机取证；仅当 `cuInit==0` 且全部 device matmul 通过时 exit 0；写 `<UTC>.json/.log` |
| 自由卡发现 | `experiments/launch.py` | `gpu_free_mb()` 调 `nvidia-smi --query-gpu=index,memory.free --format=csv,noheader,nounits`；`pick_gpus(pool, n, need_mb)` 只取 `free >= need_mb` 的卡（`--min-free-mb` 默认 20500）；按 cell 预留（同一卡不重复分发）；给子进程注入 `CUDA_VISIBLE_DEVICES`、`ARM_NGPUS`、`TOKENIZERS_PARALLELISM=false`、`OMP_NUM_THREADS=4`、`PYTORCH_CUDA_ALLOC_CONF=expandable_segments:True`；`--concurrency 3`、`--max-hours`、失败重试 `--max-attempts 3`；跳过已有 `results/<tag>/DONE` 的 cell（`--dry-run` 打印 done/pending 计数） |
| UUID 绑定 + 阈值 | `results/posthoc_a/paperA_cells_runner.py` | 例：`--allow-uuids GPU-bf72…,GPU-6a36… --min-free-mib 23700`；不许用裸 index（`reports/gpu_provenance_audit_20261212.md` 记录裸 index 先例与风险） |
| CUDA 恢复轮询 | `experiments/resume_when_cuda_returns.sh` | 每 300 s × 36 次轮询 `torch.cuda.init(); device_count>=2`（`CUDA_VISIBLE_DEVICES=1,2`），恢复后重派 `part2/part1c/part1b` stages |
| 容量探针 | `results/paper_c_evidence/probe_7b_capacity.json`；`reports/gpu_capacity_plan.md` | 7B 单卡 24GB 不可容：`fit_fp32.fits_2x24Gb_with_zeroshard3=false`、`min_gpus_at_24Gb_zero3` fp32=**6** / bf16=**5**；`arm_state_GiB fp32=113.48`、`bf16=56.74` |

### 3.2 模型 / 语料资源发现

- **当前可跑配置的 snapshot 路径**（`experiments/configs/replication.json`、`experiments/configs/natural15b.json`）直接写死：
  - `Qwen2.5-1.5B` → `/mnt/rangehow/github-recovery-2026-11/ToFu/data/mcp-cache/huggingface/hub/models--Qwen--Qwen2.5-1.5B/snapshots/8faed761d45a263340a0528343f099c05c9a4323`（3.09 GB 权重，存在）；
  - `Qwen3-0.6B-Base` → `.../models--Qwen--Qwen3-0.6B-Base/snapshots/da87bfb608c14b7cf20ba1ce41287e8de496c0cd`（1.19 GB，存在）；
  - 语料 `ships200`=`directions/C_fast_acquisition/data/ships200`、`c200`=`directions/C_fast_acquisition/data/fictional_v2_200`。
- **权重存在性检查**：`reports/bc_experiment_plan_20261213/verify.py` 搜索 `/mnt/rangehow/.cache/huggingface/hub` 与 ToFu mcp-cache 两个 hub 的 `models--Qwen--<id>/snapshots/*/*.safetensors`，把 `Qwen2.5-7B`、`Qwen2.5-3B`、`Qwen2.5-1.5B`、`Qwen3-0.6B-Base` 的 `weights=true` 与 snapshot 路径写入 `verify.json`；同时对 `c200/ships200/natural_wiki/wiki200 rebuild/c400/s500` 逐一 `exists` 与文件列表。
- **不复用的旧集群路径**：`directions/D_extraction_transfer/cells.py:17` 与 `directions/B_supervision/code/cells.py:10` 仍以 `/mnt/dolphinfs/ssd_pool/...` 为 `R/ROOT`（`ls /mnt/dolphinfs` 失败），`MODEL_PATHS` 指向 `$R/D/models/Qwen2.5-3B` 等；`paper/mechanism/scripts/snapshot.py` 的 `DEFAULT_RUNS` 也指向该树；这些脚本在本机不能解析模型/语料。
- **本机可用权重全表**（只读目录 + safetensors 合计；不在现场做下载）：

| 位置 | 模型 | 权重规模 |
|---|---|---:|
| `/mnt/rangehow/models` | `Qwen3-0.6B-Base` | 1.19 GB |
| | `Qwen2.5-1.5B` | 3.09 GB |
| | `gemma-2b` | 5.01 GB |
| | `Qwen2.5-7B-Instruct` | 15.23 GB |
| | `Meta-Llama-3.1-8B` | 16.06 GB |
| | `Meta-Llama-3.1-8B-Instruct` | 16.06 GB |
| | `gemma-2-9b-it` | 18.48 GB |
| | `Qwen3.5-9B`（12-23 新增） | 19.31 GB |
| | `Olmo-3-7B-Instruct`（12-23 新增） | 14.60 GB |
| | `Qwen2.5-72B-Instruct` | 145.41 GB |
| | `Qwen2-7B-Instruct` | 15.23 GB |
| | `gte-Qwen2-7B-instruct` | 30.45 GB |
| | `gte-multilingual-base` | 0.61 GB |
| `/mnt/rangehow/.cache/huggingface/hub` | `Qwen2.5-3B` | 6.17 GB |
| | `Qwen2.5-3B-Instruct` | 6.17 GB |
| | `Qwen2.5-0.5B` | 0.99 GB |
| | `Qwen2.5-7B` | 15.23 GB |
| | `Qwen2.5-7B-Instruct` | 15.23 GB |
| | `Qwen3-8B` | 16.38 GB |
| | `Qwen3-0.6B-Base` | 1.19 GB |
| | `BAAI/bge-large-en-v1.5` | 1.34 GB |
| | `Alibaba-NLP/gte-large-en-v1.5` | 1.74 GB |
| | `google/gemma-4-E4B-it` | 15.99 GB |
| ToFu mcp-cache hub | `Qwen2.5-1.5B` / `Qwen3-0.6B-Base` | 3.09 / 1.19 GB |
| | `Qwen2.5-3B`、`Qwen2.5-7B`、`Qwen3-0.6B` | **0 GB（仅 config/tokenizer，无权重）** |

- 磁盘：`/mnt` 101T 总量，61T 可用（`df -h /mnt`），存储不是瓶颈。

### 3.3 语料可用性（只读实测）

- 存在：`directions/C_fast_acquisition/data/{ships200,fictional_v2_200}`（各有 `docs.jsonl`/`qa.jsonl`）；`experiments/natural_docs/data/natural_wiki`（`docs.jsonl`,`qa.jsonl`,`MANIFEST.json`）；`data_rebuild/data/{arx,gv,wiki200,wiki415,audit}`（重建版，非原文）。
- 缺失/不可用：`/mnt/dolphinfs`（原集群树，含 `$KI_RUNS`、原 wiki200/wiki415/c400/s500、7B 原始 run）；`c400`、`s500`；原始 `wiki200`（论文使用的 200 篇）；本机 HF hub 无 `hotpot_qa`/`squad` 数据集缓存（Know-A 的百万文档规模扫描依赖脚本现场 `load_dataset`）。

### 3.4 最新 GPU 可用/在用快照

- `reports/gpu_probe/20261221T100650Z.{json,log}`（2026-12-21 10:06 UTC）：
  - `hostname=good3090`, `user=rangehow`, `cuInit=0`, `cuda_available=true`, `device_count=7`, `verdict=PASS`；
  - `nvidia-smi -L` 7 张 3090：`22:00.0 / 41:00.0 / 61:00.0 / 81:00.0 / A1:00.0 / C1:00.0 / E1:00.0`（即 12-13 快照里 dead 的 `a1:00.0` 已回归，见 `reports/gpu_link_health_snapshot_20261213.md`）；
  - `nvidia-smi --query-gpu=index,...,memory.used,utilization.gpu` 显示 7 张卡分别 `19140/2766/7094/8758/21344/14794/15586 MiB` 被 python 进程占用（PIDs 2230808/2230909/2231026/2231026/2237667/2237778/2237856）。探针 JSON/log 只记录进程名 `.../rangehow/miniconda3/bin/python`、PID 与显存，**没有 argv/cwd/user**，故归属未记录；只能说该快照时 7 张卡非空闲，不能断言占用方是谁。
- 本轮在 worker 沙箱内 `nvidia-smi`：`Failed to initialize NVML: Unknown Error`（所以不能声称更晚状态）。
- 由此：`7B fp32` 需 6 卡、`7B bf16` 需 5 卡；整机 7 卡可用但当时被占用——"7B 容量不足"是**2 卡分配**下的结论，不等于整机无资源。

---

## 4. ULP-Scope：同族放大 vs 跨代对照 的逐项证据矩阵

> 术语定义（本审查采用并显式标注为解释）：**同族放大** = 同一模型家族、同一代内沿参数规模向上（例如 Qwen2.5-1.5B→3B→7B；Gemma-2B→gemma-2-9b-it；Qwen3-0.6B→Qwen3-8B）；**跨代对照** = 同一家族相邻代际在**同等/近同等规模**下比较（例如 Qwen2.5-0.5B vs Qwen3-0.6B；Qwen2.5-7B vs Qwen3-8B；Qwen3-8B vs Qwen3.5-9B）。

### 4.1 同族放大

| 家族/梯级 | 论文是否覆盖 | 仓库/本机证据 | 状态 |
|---|---|---|---|
| Qwen3 0.6B（论文主模型） | 是（ships200 / natural_wiki；ULP-Scope 全部三臂） | `ccfa_ext_q06b_ulpscope` 18 cells；`knowc_gen3_sr_drift` 40 DONE | **在用** |
| Qwen3 → `Qwen3-8B` | 否 | `/mnt/rangehow/.cache/huggingface/hub/models--Qwen--Qwen3-8B` 16.38 GB 权重，本机可读；无任何 run | **可用未用** |
| Qwen2.5 1.5B | 是（6 个基线/对照臂：bf16、bf16_fp32opt、fp32、kahan、remat100、sr；**无 `ulp_scope*` 臂**） | `repl_arms.json`（33 cells）、`natural_docs_15b.json`（9 cells）、`repl_collapse.json`（12 cells） | **在用（仅基线）** |
| Qwen2.5 1.5B → 3B | **否（shipped 稿 0 次 3B；方法仅 0.6B/Gemma-2B）** | **旧基线/机制基线证据，非方法证据**：`cells.json` 25 个 `q3b` cell（bf16/bf16_fp32opt/fp32/kahan/sr/lr5x，无 `ulp_scope` 臂；见 §2.3）+ `evalprec_2x2.md` 1 seed（bf16 vs fp32）；生成表 `tab_em3b.tex` / `tab_arms.tex` / `tab_evalprec.tex` 仍在并被 `check_artifacts.py` 引用；`paper/.tofu/paper_generations/gen_1/mechanism` 是 Gen-3 前全套 | **同族放大仅有旧基线数据且被 Gen-3 正文撤回（WITHDRAWN）；无 3B 方法证据** |
| Qwen2.5 1.5B → 7B | **否** | `sevenB_evidence.json`：2×24GiB 实测 shard 14.185 GiB/card、free 4.136、needed 47.50、shortfall 43.364、fwd+bwd OOM 23.033 GiB（29 MiB free）、fwd-only 19.129 GiB / 0.832 s；`what_would_fit.min_cards_at_this_budget=6`；`probe_7b_capacity.json` fp32=6 / bf16=5；`experiments/results/knowc_gen3_qwen7b/{bf16_lr1e-5_s1,ulp_scope_res_lr1e-5_s1}` 为 0 文件空目录（Dec 22 创建，untracked）；`Qwen2.5-7B` 权重 15.23 GB 在 HF hub 可读 | **缺数据（容量失败 + 空 run）** |
| Gemma 2B | 是（ships200 2 seeds、natural_wiki 2 seeds；ULP online/midrun） | `ccfa_ext_gemma2b` 20 dirs 全 DONE；`ccfa_ext_gemma2b/gemma2b_natural_wiki_*` 6 cells | **在用** |
| Gemma 2B → `gemma-2-9b-it` | 否 | `/mnt/rangehow/models/gemma-2-9b-it` 18.48 GB 权重（mtime 2024-08，非本轮新增）；无 run | **可用未用** |

### 4.2 跨代 / 跨族对照

| 对照 | 论文是否覆盖 | 现状与证据 |
|---|---|---|
| Qwen3-0.6B vs Qwen2.5-1.5B（同 Qwen 谱系相邻代） | 论文用这两个模型说 "2 families / 3 scales"，但二者**既跨代又不同规模**，且与 Gemma 2.5B 不同 family；不能分离代际效应与规模效应 | `paper/mechanism/main.tex:86,204`。无同规模匹配对 |
| 同规模跨代：`Qwen2.5-0.5B` vs `Qwen3-0.6B` | 否 | HF hub `models--Qwen--Qwen2.5-0.5B` 0.99 GB 权重可读；无 run；`Qwen3-0.6B`（非 Base）在 ToFu mcp-cache 0 权重，但 `/mnt/rangehow/models/Qwen3-0.6B-Base` 可用（可与 Qwen2.5-0.5B-Base 对） |
| 跨代：Qwen2.5-7B vs Qwen3-8B / Qwen3.5-9B | 否 | 权重均在本机（15.23 / 16.38 / 19.31 GB）；无 run |
| 跨族 8B：`Meta-Llama-3.1-8B` | **否（未完成）** | `experiments/results/ccfa_ext_llama8b/llama8b_ships200_bf16_s1/`：`config.json`（model `/mnt/rangehow/models/Meta-Llama-3.1-8B`, `n_params 8,030,261,248`, `epochs 15`, `lr 2e-5`, `batch_size 4`, `cpu_offload true`, `grad_ckpt true`, `total_steps 2400`）+ 4 个 epoch-0 基线 `generations-inject-epoch0-{heldout,qa_seen,heldout_paraphrase,heldout_reversal}.json`；**无 `metrics.jsonl`、无 `MANIFEST.json`、无 `DONE`**；5 个文件已 tracked（commit 98912d9）。`ccfa_ext.json` 的 `families` 只有 gemma2b/q06b，不含 llama |
| 其他跨族：`Olmo-3-7B-Instruct`（12-23 新增）、`gemma-2-9b-it` | 否 | 权重可读，无 run |

### 4.3 ULP-Scope 结论（针对该题）

- "同族放大"只有 **Qwen2.5-3B 的旧基线（机制基线）证据**——明确限定：它是 bf16/fp32/kahan/sr/lr5x/bf16_fp32opt 的旧臂，**不是 ULP-Scope 方法证据**，且未进现行正文；7B/9B/8B 均未跑；"跨代对照"只有 **Qwen3-0.6B vs Qwen2.5-1.5B** 这个混杂对照，Llama-3.1-8B 只有基线生成。
- 论文 "zero-defect multi-family evaluation" 的**方法覆盖**实际上只有 2 个模型（0.6B Qwen3、2.5B Gemma）带 ULP-Scope 臂；1.5B 只有机制/基线臂。若审稿人把 "3 scales, 2 families" 读成"方法在三规模两家族上验证"，则**缺少 1.5B 上的 ULP-Scope 结果**（不需要新模型，`Qwen2.5-1.5B` 权重与 2×3090 足够，`repl_config` 已给出 1.5B 2-card 成本 30ep，约 0.81h/9 cells）。

---

## 5. "可用 / 在用 / 缺数据"汇总（模型 × 稿件）

| 模型 | 可用（本机权重） | 在用（shipped 稿件） | 缺数据 / 备注 |
|---|---|---|---|
| `Qwen3-0.6B-Base` | 是（1.19 GB，3 处：`/mnt/rangehow/models`、HF hub、ToFu mcp-cache） | Know-B（231 runs）、Know-C（core+SR audit） | Know-B 无 `wiki200` 原版；Know-C 的 `ulp_scope` data 未冻结、`check_*` 失败 |
| `Qwen2.5-1.5B` | 是（3.09 GB） | Know-C（6 个基线/对照臂含 `remat100`；natural15b 3 臂 9 cells） | **无 ULP-Scope 臂**；Know-A 旧 `models.csv` 有旧轨迹、现行稿不再提 |
| `Gemma-2B` | 是（5.01 GB） | Know-B（15 runs）、Know-C（core 2 seeds + natural 2 seeds） | Know-C ULP online/midrun 与 natural 只对 raw runs 可重算；`ccfa_ext.json`（原快照）把 `gemma2b_ships200_selective_attn_kahan_s1` 记为 excluded（"no MANIFEST.json"），但该目录已在 20:57 完成（DONE+MANIFEST）；实际未完成的是 `q06b_ships200_remat50_s1`（见 §2.3.1） |
| `Qwen2.5-7B`（base） | 是（HF hub 15.23 GB） | Know-B（自述 196 macro cells，本机无 cell 级证据；7B×wiki200 结转；7B×c200 缺） | Know-C 7B 只有容量失败/空目录；`/mnt/rangehow/models` 只有 7B-Instruct 无 7B base（HF hub 有） |
| `Qwen2.5-3B` | 是（HF hub 6.17 GB） | **否**（shipped Know-C 0 次 3B；旧冻结数据有 25 个**旧基线/机制基线** cells，非方法证据） | 同族 rung 被 Gen-3 正文撤回；权重/数据都在，但只含 bf16/bf16_fp32opt/fp32/kahan/sr/lr5x 旧臂 |
| `Meta-Llama-3.1-8B` | 是（16.06 GB） | **否**（`ccfa_ext_llama8b` 仅 epoch0） | 跨族 8B 未完成；缺 metrics/MANIFEST/DONE |
| `Meta-Llama-3.1-8B-Instruct` | 是（16.06 GB） | Know-A（跨族判官/读者） | 需本地 vLLM 端点 `:8106`（当前未见运行中服务） |
| `Qwen2.5-7B-Instruct` | 是（15.23 GB） | Know-A（读者/判官） | 同上，端点 `:8105` |
| `gte-multilingual-base` | 是（0.61 GB） | Know-A（mGTE-Raw/Sparse/Cal） | — |
| `BAAI/bge-large-en-v1.5` | 是（HF hub 1.34 GB） | Know-A（byte-matched / 2×2 / recite eval） | 脚本硬编码 snapshot `d4aa6901…` |
| `Qwen2.5-0.5B` / `Qwen3-8B` / `gemma-2-9b-it` / `Qwen3.5-9B` / `Olmo-3-7B-Instruct` | 是 | **否** | 现成可做的同族放大 / 跨代对照候选 |

---

## 6. 问题与风险清单（按优先级；均附现场证据）

### P1 — 数值校验链与门禁记录在 Gen-3/Gen-6 重写后失效
- 三篇 `main.tex` 及 `paper/sections/*.tex` 的 `\nm{` 计数 = 0（全部硬编码）；旧冻结 `tables/numbers.json`（2155 macros）、`tables/prose_inventory.json`（362 pinned keys/545 uses）、`scripts/check_artifacts.py`、`scripts/check_numbers.py` 全仍按上一代写。
- 只读执行（未改文件）：
  - `paper/mechanism`：`python3 scripts/check_numbers.py` → `0 macros used in main.tex, 58 values checked against review, 229 replication values recomputed, 62 anchors; 456 problems`（rc=1）；`python3 scripts/check_artifacts.py` → `FAIL: 488 problem(s)`（rc=1）；`python3 scripts/check_7b_evidence.py` → 10 条 FAIL（`main.tex does not quote '14.185~GiB'` … `does not say the forward-only anchor is not a 7B result`，rc=1）。
  - `paper/figs/check_numbers.py` → `FileNotFoundError: .../paper/sections/analysis.tex`（rc=1；Gen-3 删除 `analysis.tex` 但 checker 仍读 `SWEEP_CLAIMS`）。
  - `paper/allocation/scripts/check_numbers.py` → `CHECK FAILED ... prereg: main.tex does not state the >= 0.90 bar` 等，rc=1。
  - `review/check_shipped.py` → rc=1：`6 failure(s): 3 shipped PDF(s) not named by a live record, 3 orphan pin(s)`；live record `review/gate_records/registry.d/live.json` → `gate_20261220T203151Z_A-33bb345751ed_B-fc83746b4e9b_C-7d4841f7005c.json`，钉 `A 33bb3457… / B fc83746b… / C 7d4841f7…`；现行 HEAD `A bf718060… / B f9cd7470… / C 8e34d0a7…`，dirty 工作树 `A 2fb88d13… / B 4a6ab3d7… / C d7920cf8…`；均对不上。
- 影响：三篇论文“数值对照”与“数据快照→正文”的可追溯链实际断开；任何 `make check`/`check_shipped` 依赖都不可信，需重建或明确退役旧 checker。

### P1 — ULP-Scope 同族放大 / 跨代对照未覆盖，且宣称的 "3 scales, 2 families" 是混杂设计
- 见 §4。要点：ULP-Scope 方法只测 0.6B(Qwen3) 与 Gemma-2B；1.5B 无方法臂；3B 旧基线/机制基线数据被 Gen-3 正文删除（**非方法证据**）；7B 无结果；Llama-3.1-8B 仅 epoch0；无同规模跨代对。
- 若按论文的 "multi-family evaluation" 声称审计，这是 claim–evidence 的范围缺口（generality），不是单纯资源不足：至少 1.5B 上的 ULP-Scope 方法臂是低成本可补的；同族 3B 只能纳入旧基线行（不得写成方法证据），方法意义的 3B 需新跑。

### P2 — 派生快照过期（per-seed 已入库）；`ccfa_ext.json` 的 excluded 记录已陈旧
- **per-seed 已入库、派生快照未重生成**（见 §2.3.1）：`paper/mechanism/data/*.json` 无 `ulp_scope`（0 命中）；`freeze_ccfa_ext.py` 的 `SRC` 只含 `ccfa_ext_gemma2b` 与 `ccfa_ext_q06b`，不含 `ccfa_ext_q06b_ulpscope`、`ccfa_ext_llama8b`、`knowc_gen3_sr_drift`；`experiments/configs/natural15b.json` 的 1.5B natural 9 cells 已冻结（`natural_docs_15b.json`）但 `ccfa_ext_gemma2b/gemma2b_natural_wiki_*` 6 cells 未冻结。per-seed 数据本身已在 git（1894+ 文件），缺的是派生冻结重跑。
- `ccfa_ext.json`（原快照 20:41:25）的 `excluded` 两 cell 均已完成（remat10 20:49、gemma selective_attn 20:57）；若重跑 freeze 将得 30 complete/1 excluded（`q06b_ships200_remat50_s1`，原快照未列）；原快照遗漏 16 个已完成 cell（gemma +14、q06b +2）且不含 18-cell `q06b_ulpscope`。逐项见 §2.3.1。
- 其余冻结链（`natural_docs*.json`、`repl_collapse.json`、`sevenB_evidence.json`、`repl_summary/runs/frequency_bins/launch_config/REPORT/config`、`repl_arms.json`、`repl_cluster_ci.json`）本次只读复核的 digest 全部 match；`cells.json`/`summary_{cuda,npu}.json` 无 per-file 哈希且源 `/mnt/dolphinfs` 已不可读（见 §2.3.2）。
- 结果：Table 1 的 ULP-Scope / natural 部分、Table 2 的 SR-drift 数值只能对 `experiments/results/*` raw 目录复算（本次已抽验吻合），但不在 paper 的 digest/重算机制内。

### P2 — 训练资源"发现"机制只在实验脚本层，存在历史断链
- 旧集群路径 `/mnt/dolphinfs` 已消失；`directions/*/code/cells.py`、`paper/mechanism/scripts/snapshot.py` 仍指向它，不能作为当前资源发现入口。
- 沙箱不能直接 `nvidia-smi`（NVML Unknown Error）；实际入口是 `reports/gpu_env.sh` 的 systemd transient unit + `gpu_probe.py`。
- 12-13 硬件快照（8 on bus / 7 driver-bound / 6 NVML，`a1:00.0` dead）到 12-20/21 已恢复为 7 设备全 PASS；文档引用旧状态时需注意日期。
- 最新 12-21 探针显示 7 卡均被 python 进程占用（探针无 argv/cwd，**归属未记录**，不能断言是哪方任务）；`7B fp32` 需 6 卡、`bf16` 需 5 卡的容量结论只在 2 卡分区测试过；整机当前是否空闲未在本次实时测量。

### P2 — Know-B 442 runs 口径待核与 196 cells 未证
- `paper/allocation/main.tex:369` 的 “All 442 controlled runs … single NVIDIA RTX 3090 (24 GiB)” 与同篇 7B×wiki200 的 `full 8×H200 nodes`（`paper/allocation/data/status_report.md:56-57`）口径不一致；**442 的范围（是否含 7B 结转/196 macro cells）待核**；7B×c200 未跑。
- 196 cross-scale macro cells **未证**：无本机 cell 级冻结，只有 `predictions_preregistered.csv`（108 行）、`scored_pairs.csv`（98 行，94 decisive + 4 tie）、`dispositions.csv`（108 行）与 `knowb_gen3_macro_audit.json` 聚合；244 个 manifest 无 7B 记录。

### P2 — 语料/原始数据缺口
- Know-B：`c400`、`s500`、原 `wiki200` 缺失（verify.json）；7B wiki200 数据为既有集群结转，不可本机重算（`/mnt/dolphinfs` 不存在）。
- Know-A：百万规模语料依赖在线 `load_dataset("hotpot_qa", "fullwiki")`，本机无 `hotpot_qa` 数据集缓存；`data_rebuild` 版明确不是论文原语料。
- Know-C：3 个语料均本地存在（ships200、fictional_v2_200、natural_wiki 171 docs/420 q）。

### P3 — Know-A Gen-3 删除 M8a 3B store 内容但保留数据/校验器
- `paper/figs/data/m8a_gv_3b_row.json`、`paper/figs/tables/app_m8a_gv_3b_tab.tex` 存在、`check_numbers.py` 有 52 行（55 处）`m8a` 断言；`paper/sections/*.tex` 与 `paper/main.tex` 中 `m8a` / `3B` store 命中 0。`paper/sections/analysis.tex` 被删，导致 checker 崩溃。

### P3 — e1b87bb 会话初期的 PDF/工作树不一致（历史观测）
- 当时（e1b87bb）`git status --short` 显示 `paper/{main,allocation/main,mechanism/main}.pdf` 均 M（Dec 24 重生成），HEAD 与工作树哈希不同（工作树 `2fb88d13… / 4a6ab3d7… / d7920cf8…`，页数 17/14/14）；该工作树 PDF 现已不存在，无法再验证。当前只能验证 `e1b87bb` HEAD 哈希（`bf718060… / f9cd7470… / 8e34d0a7…`）与 `e46d2b9` 现哈希（`6de900c0… / 41a965a4… / 57e8febd…`）。当时 58 条 dirty 的计数属历史观测（当前树已因其他 Worker 提交变为 12 条 untracked）；knowledge-restored 项目内 `.tofu/memory/STATE.md` 记录了该 dirty 归属问题，不是本次造成，本次未改、未清理。

---

## 7. 建议（全部可在只读审查后再决定；本次未执行）

1. **先决定 Gen-3 稿件与旧冻结器的关系**：要么在现行 `main.tex` 恢复 `\nm{}` 宏并从 `data/` 生成、更新 `prose_inventory.json`/`check_artifacts.py` 期望；要么明确退役上一代 scripts/tables/numbers（含 `tab_em3b/tab_arms/tab_evalprec/tab_nd15b/tab_repl*` 等）并从 `paper/.tofu/paper_generations/gen_1` 归档。保持现在“三者并存”会让所有数值对照和 `check_shipped` 持续红。
2. **把 Gen-3 新数据冻结进 `paper/mechanism/data/`，并修 `ccfa_ext.json` 陈旧 `excluded`/遗漏**：重跑 `freeze_ccfa_ext.py`（将得 gemma2b 20 complete + q06b 10 complete，唯一 excluded 为 `q06b_ships200_remat50_s1`；原 `excluded` 两 cell 已完成）；扩展 `SRC` 覆盖 `ccfa_ext_q06b_ulpscope`（18 cells）、`ccfa_ext_gemma2b/gemma2b_natural_wiki_*`（6 cells）、`knowc_gen3_sr_drift`（40 DONE/35 quoted；注意缺 1 个 DONE 的 `ulp_scope_res_lr2e-5_s2`）、`ccfa_ext_llama8b`（明确记 `incomplete/no result`，不得当结果）。同步更新 `check_*`/`numbers_ext.json`/`tab_ext.tex`。
3. **ULP-Scope 覆盖补强优先级**（按成本/证据价值）：
   - 最低成本：`Qwen2.5-1.5B` 上补 ULP-Scope online（3 seeds，2×3090，已有 config/脚本，约 0.8 h/9-cell 量级的历史实测）。
   - 同族放大：恢复/纳入已有 `Qwen2.5-3B` 的 25+ 旧 cells（在 `cells.json`），但**必须限定为旧基线/机制基线证据，不得写成 ULP-Scope 方法证据**（它们无 `ulp_scope` 臂）；如需 3B 方法证据，需要新跑（`Qwen2.5-3B` 6.17 GB 权重现成）。
   - 跨代对照：同规模对 `Qwen2.5-0.5B`（0.99 GB）vs `Qwen3-0.6B-Base`（1.19 GB）或 `Qwen2.5-7B` vs `Qwen3-8B`（15.23/16.38 GB），权重都在本机。
   - 7B：把 "2×24 GiB 实测 shortfall（6 卡 fp32 / 5 卡 bf16）" 写回 Limitations；若要真跑，需 6 张空闲 3090（本机 7 张在 12-21 快照皆被占用，需先协调；不要在没有 6 张空闲卡时声称可跑）。
   - `ccfa_ext_llama8b` 只有 epoch0：在论文/数据里明确标为未完成，或清理空壳避免被误当 8B 结果。
4. **门禁记录**：Gen-3 PDF 落定后重跑 gate 并 emit 新 live record，再 `check_shipped`；当前 live record 指向 53/22/25 页旧 PDF，与 17/14/14 现行 PDF 不一致。
5. **资源发现脚本收口**：把 `directions/*/code/cells.py` 的 `/mnt/dolphinfs` 默认值替换为本地可解析路径或显式报错；将 `gpu_probe` 的最新状态（2026-12-21）更新到 GPU 健康文档，纠正 12-13 的“6 NVML”旧表述；把 `launch.py` 的 free-card 发现逻辑作为唯一 GPU 资源发现入口记录在 runbook（现为 `reports/gpu_env.sh` + `reports/gpu_probe` + `launch.py` 三处，缺一 centralized 说明）。

---

## 8. 本次只读复核命令与结果（结果摘要；关键项附无 Python 的可执行校验）

说明：本仓库（ToFu）为 Rust-only，**不新增任何 `.py`/Python 脚本**。以下可执行复核只用 host 既有合规命令：POSIX/coreutils（`sha256sum`、`awk`、`sed`、`find`、`tail`、`grep`、`stat`、`wc`）与 `jq`。`校验器` 一节的 6 条 `python3 scripts/...` 行是**目标项目 knowledge-restored 自带只读校验器**的历史执行记录（非本仓库新增文件或脚本）。

```text
# 稿件身份 / 模型覆盖 / 数据冻结
cd /mnt/rangehow/github-recovery-2026-11/knowledge-restored
git log -1 --format='%h %ci %s'            # 审查基线 e1b87bb 2026-12-23；会话后期现场已到 e46d2b9 2026-12-25 09:00:39
grep -c '\\nm{' paper/main.tex paper/allocation/main.tex paper/mechanism/main.tex  # 0 0 0
pdfinfo paper/main.pdf                     # e1b87bb 基线: 17 pp (HEAD bf718060…; 当时工作树 2fb88d13… 现已不存在)
pdfinfo paper/allocation/main.pdf          # e1b87bb 基线: 14 pp (HEAD f9cd7470…; 当时工作树 4a6ab3d7… 现已不存在)
pdfinfo paper/mechanism/main.pdf           # e1b87bb 基线: 14 pp (HEAD 8e34d0a7…; 当时工作树 d7920cf8… 现已不存在)
# e46d2b9 现场 (2026-12-25 09:00): A 6de900c0… 17pp / B 41a965a4… 14pp / C 57e8febd… 15pp (§1.1)

# 校验器（目标项目 knowledge-restored 自带只读脚本的历史执行记录；本仓库未新增 Python）
cd paper/mechanism && python3 scripts/check_numbers.py     # rc=1, 456 problems
cd paper/mechanism && python3 scripts/check_artifacts.py   # rc=1, FAIL: 488 problem(s)
cd paper/mechanism && python3 scripts/check_7b_evidence.py # rc=1, 10 FAIL
cd paper/figs && python3 check_numbers.py                  # rc=1, FileNotFoundError sections/analysis.tex
cd paper/allocation && python3 scripts/check_numbers.py    # rc=1, CHECK FAILED...
python3 review/check_shipped.py                            # rc=1, 6 failure(s)

# 冻结链复核（POSIX/coreutils + jq；无 Python；只读）
# --- ccfa_ext.json：14 frozen cell 的 manifest/config sha256 对盘；当前目录计数 ---
jq -r '.families | to_entries[] | .key as $fam | .value[] | [$fam, .tag, .manifest_sha256, .config_sha256] | @tsv' \
  paper/mechanism/data/ccfa_ext.json |
while IFS=$'\t' read -r fam tag msha csha; do
  d="experiments/results/ccfa_ext_${fam}/${tag}"
  [ "$(sha256sum "$d/MANIFEST.json" | cut -d' ' -f1)" = "$msha" ] && \
  [ "$(sha256sum "$d/config.json" | cut -d' ' -f1)" = "$csha" ] || echo "MISMATCH $fam/$tag"
done
# expected: 无 MISMATCH（14/14 digest match）
for fam in gemma2b q06b; do
  s=experiments/results/ccfa_ext_$fam
  echo "$fam dirs=$(find "$s" -mindepth 1 -maxdepth 1 -type d | wc -l) complete=$(find "$s" -mindepth 2 -maxdepth 2 -name MANIFEST.json | wc -l) excluded=[$(for d in "$s"/*/; do [ -f "$d/MANIFEST.json" ] || basename "$d"; done | tr '\n' ' ')]"
done
# expected: gemma2b dirs=20 complete=20 excluded=[] ; q06b dirs=11 complete=10 excluded=[q06b_ships200_remat50_s1 ]
jq -r '.excluded[].tag' paper/mechanism/data/ccfa_ext.json | while read -r tag; do
  for fam in gemma2b q06b; do d=experiments/results/ccfa_ext_$fam/$tag
    [ -d "$d" ] && echo "$tag DONE=$([ -f "$d/DONE" ] && echo yes || echo no) MANIFEST=$([ -f "$d/MANIFEST.json" ] && echo yes || echo no)"
  done
done
# expected: 两个原 excluded tag 均 DONE=yes MANIFEST=yes（即 excluded 记录已过期）

# --- NATURAL_DOCS_SNAPSHOT（12 inputs）---
awk '/^[0-9a-f]{64}  /{print $1"  "$2}' paper/mechanism/data/NATURAL_DOCS_SNAPSHOT.txt |
while read -r s p; do
  case "$p" in probe_7b_capacity.json) f=results/paper_c_evidence/$p;; *) f=results/paper_c_evidence/natural_wiki/$p;; esac
  [ "$(sha256sum "$f" | cut -d' ' -f1)" = "$s" ] || echo "MISMATCH $p"
done
# expected: 无 MISMATCH（12/12）

# --- NATURAL_DOCS_15B_SNAPSHOT（16 inputs；path-form 两行由 case 映射）---
awk '/^[0-9a-f]{64}  /{print $1"  "$2}' paper/mechanism/data/NATURAL_DOCS_15B_SNAPSHOT.txt |
while read -r s p; do
  case "$p" in
    corpus/MANIFEST.json) f=experiments/natural_docs/data/natural_wiki/MANIFEST.json;;
    experiments/configs/*) f="$p";;
    *) f=experiments/results/natural15b/$p;;
  esac
  [ "$(sha256sum "$f" | cut -d' ' -f1)" = "$s" ] || echo "MISMATCH $p"
done
# expected: 无 MISMATCH（16/16）

# --- SEVENB_EVIDENCE（7 copied inputs；4 条 (not copied) 跳过）---
awk '/^[0-9a-f]{64}  / && !/\(not copied\)/{print $1"  "$2}' paper/mechanism/data/SEVENB_EVIDENCE.txt |
while read -r s p; do
  [ "$(sha256sum "paper/mechanism/data/$p" | cut -d' ' -f1)" = "$s" ] || echo "MISMATCH $p"
done
# expected: 无 MISMATCH（7/7；另 4 条 (not copied)）

# --- COLLAPSE_SNAPSHOT（2 corpora + 12 cells）---
for c in c200 ships200; do
  want=$(awk -v c="$c" '$1==c":" && $2=="qa.jsonl"{print $3}' paper/mechanism/data/COLLAPSE_SNAPSHOT.txt)
  case $c in c200) f=directions/C_fast_acquisition/data/fictional_v2_200/qa.jsonl;; ships200) f=directions/C_fast_acquisition/data/ships200/qa.jsonl;; esac
  [ "$(sha256sum "$f" | cut -d' ' -f1)" = "$want" ] || echo "MISMATCH $c"
done
awk '/^  [^ ]+: / && $NF ~ /^[0-9a-f]{64}$/{tag=$1; sub(":$","",tag); print tag, $NF}' \
  paper/mechanism/data/COLLAPSE_SNAPSHOT.txt |
while read -r tag want; do
  [ "$(sha256sum "experiments/results/$tag/generations-inject-epoch30-heldout.json" | cut -d' ' -f1)" = "$want" ] || echo "MISMATCH $tag"
done
# expected: 无 MISMATCH（2/2 corpora + 12/12 cells）

# --- REPLICATION_SNAPSHOT（6 source/file pairs）---
awk '/ -> / && / source / && / file /{print $1, $3, $5, $7}' paper/mechanism/data/REPLICATION_SNAPSHOT.txt |
while read -r rel dst sd fd; do
  src=""
  for cand in "experiments/$rel" "scratch/paper_c_refreeze_20261216/$(basename "$rel")"; do
    [ "$(sha256sum "$cand" 2>/dev/null | cut -d' ' -f1)" = "$sd" ] && src="$cand"
  done
  [ -n "$src" ] && [ "$(sha256sum "paper/mechanism/$dst" | cut -d' ' -f1)" = "$fd" ] || echo "MISMATCH $rel -> $dst"
done
# expected: 无 MISMATCH（6/6；summary/runs/frequency_bins 的 source 匹配 scratch/paper_c_refreeze_20261216/）

# --- repl_arms + repl_cluster_ci（jq 读内嵌 inputs）---
jq -r '.provenance.inputs | to_entries[] | [.key, .value.sha256] | @tsv' paper/mechanism/data/repl_arms.json |
while IFS=$'\t' read -r k h; do
  [ "$(sha256sum "paper/mechanism/data/$k" | cut -d' ' -f1)" = "$h" ] || echo "MISMATCH $k"
done
# expected: 无 MISMATCH（4/4 inputs；rows=33）
jq -r '.provenance.inputs["repl_runs.csv"].row_count' paper/mechanism/data/repl_arms.json   # 33
jq -r '.inputs | to_entries[] | [.value.path, .value.sha256] | @tsv' paper/mechanism/data/repl_cluster_ci.json |
while IFS=$'\t' read -r p h; do
  [ "$(sha256sum "$p" | cut -d' ' -f1)" = "$h" ] || echo "MISMATCH $p"
done
# expected: 无 MISMATCH（18/18 cluster_ci inputs）

# --- 4 个被引 data digest（sha256sum 直接输出，与上文预期比对）---
sha256sum paper/mechanism/data/natural_docs.json paper/mechanism/data/natural_docs_15b.json \
          paper/mechanism/data/repl_collapse.json paper/mechanism/data/sevenB_evidence.json
# expected: fb039880… / 614062ef… / f7e1a007… / 7084b9b5…

# 冻结 vs raw（POSIX/coreutils：逐 seed heldout_em 末行均值；无 Python）
avg() { for f in $1; do tail -1 "$f" | grep -o '"heldout_em": *[0-9.eE-]*' | awk '{print $2}'; done | awk '{s+=$1; n++} END{printf "%.4f\n", s/n}'; }
q=experiments/results/ccfa_ext_q06b_ulpscope; g=experiments/results/ccfa_ext_gemma2b
echo "q06b ships200 online=$(avg "$q/q06b_ships200_ulp_scope_online_s*/metrics.jsonl") midrun=$(avg "$q/q06b_ships200_ulp_scope_midrun_s*/metrics.jsonl")"
echo "q06b natural bf16=$(avg "$q/q06b_natural_wiki_bf16_s*/metrics.jsonl") online=$(avg "$q/q06b_natural_wiki_ulp_scope_online_s*/metrics.jsonl") kahan=$(avg "$q/q06b_natural_wiki_kahan_bf16_s*/metrics.jsonl")"
echo "gemma natural bf16=$(avg "$g/gemma2b_natural_wiki_bf16_s*/metrics.jsonl") online=$(avg "$g/gemma2b_natural_wiki_ulp_scope_online_s*/metrics.jsonl") kahan=$(avg "$g/gemma2b_natural_wiki_kahan_bf16_s*/metrics.jsonl")"
# expected: 0.8111 0.8187 / 0.0632 0.1321 0.1589 / 0.0531 0.1125 0.1594
grep -rl "ulp_scope\|ULPRes\|ulp_scope_online\|ulp_scope_midrun" paper/mechanism/data/*.json  # 0 files
git ls-files experiments/results/ccfa_ext_q06b_ulpscope | wc -l   # 194
git ls-files experiments/results/ccfa_ext_gemma2b | wc -l         # 190
git ls-files experiments/results/knowc_gen3_sr_drift | wc -l      # 240
git ls-files experiments/results/ccfa_ext_llama8b | wc -l         # 5

# per-seed 入库（git tracked）vs 派生快照（时间戳）
for d in ccfa_ext_q06b_ulpscope ccfa_ext_gemma2b ccfa_ext_q06b knowc_gen3_sr_drift ccfa_ext_llama8b; do
  p=experiments/results/$d
  printf "%-24s tracked=%-4s metrics=%-3s done=%-3s manifest=%s\n" "$d" "$(git ls-files $p | wc -l)" "$(git ls-files $p | grep -c 'metrics.jsonl')" "$(git ls-files $p | grep -c '/DONE$')" "$(git ls-files $p | grep -c 'MANIFEST.json')"
done
# expected: ccfa_ext_q06b_ulpscope 194/18/18/18; ccfa_ext_gemma2b 190/20/20/20; ccfa_ext_q06b 176/10/10/10;
#           knowc_gen3_sr_drift 240/0/40/0; ccfa_ext_llama8b 5/0/0/0
git log -1 --format='%h %ci %s' -- paper/mechanism/data/ccfa_ext.json            # 97015f6 2026-12-21 20:49:13
git log -1 --format='%h %ci %s' -- experiments/results/ccfa_ext_q06b_ulpscope  # 98912d9 2026-12-22 11:05:40

# 运行目录完整性（[结果摘要] 目录枚举 + DONE/MANIFEST 存在计数）
# ccfa_ext_q06b_ulpscope: 18 dirs / 18 DONE / 18 MANIFEST
# ccfa_ext_gemma2b:      20 dirs / 20 DONE / 20 MANIFEST
# ccfa_ext_q06b:         11 dirs / 10 DONE / 10 MANIFEST (q06b_ships200_remat50_s1 无 DONE，无 MANIFEST)
# ccfa_ext_llama8b:       1 dir  /  0 DONE /  0 MANIFEST
# natural15b:             9 DONE / 9 cell MANIFEST (+ run_manifests/MANIFEST.json + floor)
# knowc_gen3_sr_drift:   41 dirs / 40 DONE (缺 ulp_scope_res_lr2e-5_s2)
# knowc_gen3_qwen7b:      2 dirs / 0 files (untracked empty)

# GPU 资源发现证据（jq 读已落盘探针 JSON，不实时调用 nvidia-smi）
jq '{hostname, cuInit, cuda_available, device_count, verdict}' reports/gpu_probe/20261221T100650Z.json
jq -r '.nvidia_smi_query.stdout' reports/gpu_probe/20261221T100650Z.json | head -8
# expected: hostname good3090, cuInit 0, cuda_available true, device_count 7, verdict PASS
# expected table: 7 GPUs with used 19140/2766/7094/8758/21344/14794/15586 MiB
nvidia-smi --query-gpu=index,name,memory.total,memory.used,utilization.gpu --format=csv,noheader
# -> Failed to initialize NVML: Unknown Error   (worker sandbox; 需 reports/gpu_env.sh 的 venue)
ls /mnt/dolphinfs        # -> No such file or directory
# 模型权重只读扫描：/mnt/rangehow/models、/mnt/rangehow/.cache/huggingface/hub、ToFu mcp-cache
#  完整/缺权重清单见 §3.2；/mnt 61T free
```

---

## 9. 未做 / 未验证 / 边界

- 未运行任何训练、评估、渲染、编译、部署、重启；未修改 knowledge-restored 与任何其他工作区；未查询数据库；未联网（包括未访问 HF/arXiv/OpenAI 等）；未复跑历史任务。
- 未实时测量当前 GPU；"在用"仅以 2026-12-21 10:06Z 的探针 JSON/log 为准；worker 沙箱中的 `ps` 看不到宿主全部进程，不能据此断言当前空闲/占用。
- 未加载任何模型权重，权重可用性按目录存在与 `.safetensors` 字节大小统计；未验证权重完整性哈希。
- 对"当前 shipped"的判定以审查基线 `e1b87bb` 的源码/PDF 与冻结 data 为准，并记录了会话期间现场推进到 `e46d2b9` 的 delta（§1.1）；未对当时 dirty 的 58 项做归属判断。**历史观测边界**：Dec-24 工作树 PDF 哈希（`2fb88d13…/4a6ab3d7…/d7920cf8…`）与当时 58 条 dirty 计数现已不可从当前树复原；当前可验证的是 `e1b87bb` HEAD 哈希、`e46d2b9` 现哈希及当前 12 条 untracked。
- 术语"同族放大 / 跨代对照"未在仓库文档中出现，本报告采用 §4 开头显式定义并标注为解释。

---

## 10. 勘误（2026-12-25，只读复核；保留上文历史）

- 复核现场：`/mnt/rangehow/github-recovery-2026-11/knowledge-restored`，只读；`HEAD = a870700`（`2026-12-25 11:01:26 +0800`，`Merge 'worker/asgn-89f495e93888' into 'main'`）。复核前后 knowledge-restored 均为原 12 条 untracked、无 tracked 改动；未运行训练/评估/部署、未联网、未调用任何真实供应商或付费接口、未查询数据库。
- 本节为**增量追加**：上文原文与历史观测保持不变；仅更正 §0.2 / §2.2 / §5 / §6 的 Know-B 三组计数单位，并新增“不混加”边界。**2026-12-25 按 f900 独立复核收紧**：244 仅按 `DONE`+`MANIFEST.json` 目录交集定义；246/442 来源拆分属推断；98×2 与原文 196 仅数值吻合；冻结记录与原集群未核实分开；48 仅为摘要与历史时点观测。

### 10.1 244 = 同时含 `DONE` 与 `MANIFEST.json` 的目录（交集定义；不靠减法推导）

- **交并集复算（集合作用于 `paper/allocation/data/` 的目录路径）**：
  - `|MANIFEST.json 所在目录|` = **244**，`|DONE 所在目录|` = **244**；
  - **交集** `|MANIFEST 目录 ∩ DONE 目录|` = **244**（`comm -12`）；
  - **并集** `|MANIFEST 目录 ∪ DONE 目录|` = **244**（`sort -u`）；`仅 DONE` = 0，`仅 MANIFEST` = 0；
  - 因此 **244 = 同时含 `DONE` 与 `MANIFEST.json` 的目录数**；它不是由目录总数或减法推导出来的。
- 现场目录旁证（仅作上下文，不用于定义 244）：`paper/allocation/data/` 顶层 7 个分组目录 + 14 个文件；目录合计 256 = 7 个分组 + **249** 个二层面目录；二层面中另有 **4** 个空目录（`gen6_decouple_k3_gemma/gemma2b_ships200_faithful_doremi_ref_s2`、`gen4_remedy_and_1k/ships200_pcgrad_domainavg_s2`、`deconfounded_2x2/gemma2b_ships200_B300_qa_only_s1`、`deconfounded_2x2/gemma2b_ships200_B600_staged_doc_to_qa_s2`）与 **1** 个语料目录 `gen4_remedy_and_1k/wiki1k_corpus`（仅 `docs.jsonl`、`qa.jsonl`，无 `MANIFEST.json`/`DONE`）。原文 §2.2 的“244 个 `MANIFEST.json`”应写为 **244 个 DONE+MANIFEST 交集目录**，不是 249、也不是 256。
- 分组构成（244 个交集目录）：`deconfounded_2x2` 95、`gen6_decouple_k3_gemma` 33、`gen4_remedy_and_1k` 33、`gen5_faithful_doremi` 32、`gen3_baselines_ships200` 21、`causal_order_probe_wiki` 15、`causal_order_probe` 15（合计 244）。
- `model_path` 字段：84 个 `/mnt/rangehow/models/Qwen3-0.6B-Base`、11 个 `/mnt/rangehow/models/gemma-2b`、149 个 MANIFEST 无 `model_path` 键（旧 schema；`gen6` 另用 `mode` 值 `decouple`/`k3`/`gemma2b`）。244 个交集目录均无 7B 的 `model_path`/运行记录；原文括号内“仅 q06b/gemma2b/decouple/k3/deconfounded”不是完整分组清单，以本段为准。

### 10.2 98×2=196 与原文 196 仅数值吻合；不是 196 runs；246/442 拆分属推断

- `paper/allocation/data/scored_pairs.csv`：98 个数据行（全部 `scope=token_extended_pair`、`model=Qwen2.5-7B`、`corpus=wiki200`），每行同时含 mix 与 QA 两臂的 `recall_mix`/`recall_qa` 及 `run_dir_mix`/`run_dir_qa`；本地按 **98 行 × 2 臂 = 196 条评估臂记录** 计算。
- **仅数值吻合**：本地 `98×2=196` 与论文 `main.tex`（e1b87bb 第 369 行；a870700 第 367 行）的 `196 cross-scale macro cells` 只是**数值相同**；冻结数据未记录原文 196 的生成式、定义，也未记录它与 `scored_pairs.csv` 98 行两臂的对应关系。因此不能断言“原文 196 = 98×2 个评估臂”，也不能把本地 98×2 当作原文 196 的证明；可核实的事实只有：本地 `scored_pairs.csv` 98 行且每行两臂，按此计得 196 条臂级评估记录。
- `predictions_preregistered.csv` 108 行、`dispositions.csv` 108 行（94 `scored` + 4 `tie` + 10 `unresolved_budget`）、`scored_pairs.csv` 98 行（94 decisive + 4 tie）与本地 98×2=196 臂，是各自独立的冻结记录口径，不能互换或混加。
- **246/442 来源拆分属推断**：论文同句自述 “$442$ controlled runs（$231$ Qwen3-0.6B-Base … $+15$ Gemma-2B $+196$ cross-scale macro cells）”；由此得到 `231+15=246` 并把 442 解读为“246 runs + 196 arms”只是**基于论文文字的推断**，本机冻结数据没有 231/15/442 的独立计数或来源记录，无法复算核实。若按论文文字确为并列相加，则存在 run 数与评估臂数混加的单位疑点；但该拆分与 442 口径本身仍标为“论文自述/待核推断”，不能当作 442 个训练 run 的已证事实。
- 因此原文 §0.2/§2.2/§5/§6 的“196 未证 / 无 cell 级证据”应精确化为：原文 196 的定义/来源未在冻结数据中记录；本地可由冻结 CSV 计得的是 98×2=196 条评估臂记录（与原文 196 仅数值吻合，不是 196 runs，也不能等同为原文 196 的证据）。

### 10.3 7B 冻结路径：冻结记录可读 vs 原集群未核实（12 + 12；交集 0、并集 24）

- **冻结记录（本次只读可复核）**：
  - **主测试层（30-epoch primary）**：`paper/allocation/data/primary30_dispositions.csv` 108 行 = 4 `scored` + 24 `missing_pair` + 80 `unresolved_budget`；`run_dir_qa_cover`/`run_dir_mix`/`run_dir_qa` 中唯一路径 = **12** 个（12 个唯一 app id；对应 `directions/B_supervision/RUN_LEDGER_7B_20261115.md` 的 “12 primary cells”）；路径前缀 `/mnt/dolphinfs/ssd_pool/docker/user/hadoop-nlp-sh02/hadoop-aipnlp/FMG/ruanjunhao04/knowledge_runs/B/sup/alloc7b/...`。
  - **扩展配对层（token-extended exploratory）**：`paper/allocation/data/scored_pairs.csv` 的 `run_dir_mix`/`run_dir_qa` 中唯一路径 = **12** 个（6 个唯一 app id = 6 pair × 2 臂；对应 `status_report.md` 的 6 对扩展运行）；路径前缀 `/mnt/dolphinfs/.../knowledge_runs/B/sup/alloc7b_crossover/...`。
  - **交并集复算**：`|primary| = 12`、`|extended| = 12`、`|交集| = 0`（两层路径互不重叠）、`|并集| = 24` 个唯一 7B 路径字符串。
- **本机路径存在性 ≠ 原集群核实**：
  - 本次仅对冻结 CSV 中的绝对路径做本机 `[ -e ]` 检查：primary **0/12** 存在、extended **0/12** 存在；这只说明这些 `/mnt/dolphinfs/...` 路径在本机不可达（`ls /mnt/dolphinfs` → No such file or directory），**不能证明原集群是否曾存在这些运行/指标/DONE**，也不构成任何原集群核实。
  - **未在原集群核实**：本次未访问原集群；没有对任何 7B raw run 的目录、metrics、generations 或 DONE 做复查。`status_report.md:56-57` 的 `full 8×H200 nodes`（`root.shxs_training_cluster.hadoop-aipnlp.h800_elastic`）只是冻结文字里的来源记录，不是本次核实；本机不能重算 raw 指标。`7B×c200` 在冻结 `matrix_cells.csv` 中记录为 not run（原集群未核）。
  - 结论边界：只能说“冻结路径记录存在（12+12，交集 0、并集 24），本机路径不可达，原集群未核实”；不要写成“原集群未运行/数据缺失”，也不要把路径并集 24 当作已核实 run。

### 10.4 不混加：并列计数表（禁止相加）

| 口径 | 数值 | 单位/定义 | 本机可复核性 / 边界 |
|---|---:|---|---|
| 本地 DONE+MANIFEST 目录 | 244 | `paper/allocation/data/` 中同时含 `DONE` 与 `MANIFEST.json` 的目录交集（并集亦 244；非减法推导） | 244/244 本地存在；仅本地冻结记录 |
| 7B primary 冻结路径 | 12 | `primary30_dispositions.csv` 唯一 run_dir 路径字符串（12 primary cells） | 本机 0/12 可达；原集群未核实 |
| 7B extended 冻结路径 | 12 | `scored_pairs.csv` 唯一 run_dir 路径字符串（6 pair × 2 臂） | 本机 0/12 可达；原集群未核实 |
| 本地 98×2 臂级评估记录 | 196 | `scored_pairs.csv` 98 scored/tie 行 × 2 臂；与原文 196 仅数值吻合 | 可由冻结 CSV 计得；非 runs；不等同原文 196 定义 |

- **禁止相加**：`244 + 12 + 12 = 268`、`244 + 196 = 440`、`196 + 12 = 208`、`231 + 15 + 196 = 442 runs`、`12 + 12 = 24 runs` 都不是可用的运行数口径；其中 `24 = |primary ∪ extended|` 只是唯一路径并集（交集 0、本机 0 存在、原集群未核），不是 24 个已核实 run；`231+15=246` 与 `442` 的来源拆分只是论文文字推断（见 10.2）。244、196、12、12 分别属于不同单位/层次/来源，报告正文并列提及但不能合并计数。
- 同样不要混淆：`244` 由 `|DONE 目录 ∩ MANIFEST 目录|` 直接定义（并集同为 244；`仅 DONE=0`、`仅 MANIFEST=0`）；`249`（二层目录）− `4` 空 − `1` 语料只是现场旁证，不用于定义 244。`108` 预注册行 ≠ `98` scored/tie 行 ≠ 本地 98×2=196 臂级记录；primary 的 `4/108 scored` ≠ extended 的 `98/108 resolved`（均为冻结记录口径）。

### 10.5 只读复算命令与实测输出（bash/coreutils + jq；无新增 Python）

```text
cd /mnt/rangehow/github-recovery-2026-11/knowledge-restored
git log -1 --format='%h %ci %s'  # a870700 2026-12-25 11:01:26 +0800 Merge 'worker/asgn-89f495e93888' into 'main'

# 244：DONE 目录 ∩ MANIFEST 目录 = 244；并集 = 244；仅 DONE / 仅 MANIFEST = 0（直接集合运算，不做减法）
echo "man=$(find paper/allocation/data -name MANIFEST.json -printf '%h\n' | sort -u | wc -l)"
echo "done=$(find paper/allocation/data -name DONE -printf '%h\n' | sort -u | wc -l)"
echo "inter=$(comm -12 <(find paper/allocation/data -name MANIFEST.json -printf '%h\n' | sort -u) \
                  <(find paper/allocation/data -name DONE -printf '%h\n' | sort -u) | wc -l)"
echo "union=$(sort -u <(find paper/allocation/data -name MANIFEST.json -printf '%h\n' | sort -u) \
                  <(find paper/allocation/data -name DONE -printf '%h\n' | sort -u) | wc -l)"
echo "done_only=$(comm -13 <(find paper/allocation/data -name MANIFEST.json -printf '%h\n' | sort -u) \
                       <(find paper/allocation/data -name DONE -printf '%h\n' | sort -u) | wc -l)"
echo "man_only=$(comm -23 <(find paper/allocation/data -name MANIFEST.json -printf '%h\n' | sort -u) \
                      <(find paper/allocation/data -name DONE -printf '%h\n' | sort -u) | wc -l)"
# -> man=244 done=244 inter=244 union=244 done_only=0 man_only=0
# 旁证（不用于定义 244）：
find paper/allocation/data -mindepth 1 -type d | wc -l                       # 256
find paper/allocation/data -mindepth 2 -maxdepth 2 -type d | wc -l           # 249
find paper/allocation/data -mindepth 2 -maxdepth 2 -type d -empty | wc -l    # 4
find paper/allocation/data -mindepth 2 -maxdepth 2 -type d ! -empty -exec test ! -f '{}/MANIFEST.json' ';' -print
# -> paper/allocation/data/gen4_remedy_and_1k/wiki1k_corpus
comm -12 <(find paper/allocation/data -name MANIFEST.json -printf '%h\n' | sort) \
         <(find paper/allocation/data -name DONE -printf '%h\n' | sort) |
  sed 's#paper/allocation/data/##' | cut -d/ -f1 | sort | uniq -c
# -> 15 causal_order_probe / 15 causal_order_probe_wiki / 95 deconfounded_2x2 /
#    21 gen3_baselines_ships200 / 33 gen4_remedy_and_1k / 32 gen5_faithful_doremi / 33 gen6_decouple_k3_gemma
comm -12 <(find paper/allocation/data -name MANIFEST.json -printf '%h\n' | sort) \
         <(find paper/allocation/data -name DONE -printf '%h\n' | sort) |
  while read -r h; do jq -r '.model_path // "NONE"' "$h/MANIFEST.json"; done | sort | uniq -c
# -> 11 gemma-2b / 84 Qwen3-0.6B-Base / 149 NONE

# 本地 scored_pairs 98 行 × 2 臂 = 196 条臂级记录（与原文 196 仅数值吻合）
awk 'END{print NR-1, (NR-1)*2}' paper/allocation/data/scored_pairs.csv     # 98 196
awk -F, 'NR>1{print $17}' paper/allocation/data/dispositions.csv | sort | uniq -c
# -> 4 tie / 94 scored / 10 unresolved_budget
awk 'END{print NR-1}' paper/allocation/data/predictions_preregistered.csv  # 108
awk 'END{print NR-1}' paper/allocation/data/primary30_dispositions.csv     # 108
awk -F, 'NR>1{print $16}' paper/allocation/data/primary30_dispositions.csv | sort | uniq -c
# -> 24 missing_pair / 4 scored / 80 unresolved_budget

# 7B 冻结路径：|primary|=12, |extended|=12, |交集|=0, |并集|=24；本机存在性 0/12、0/12
run_dirs() { awk -F, 'NR==1{for(i=1;i<=NF;i++) c[$i]=i; next}
  {for(k in c) if(k ~ /^run_dir_/ && $(c[k])!="") print $(c[k])}' "$1" | sort -u; }
echo "primary=$(run_dirs paper/allocation/data/primary30_dispositions.csv | wc -l)"
echo "extended=$(run_dirs paper/allocation/data/scored_pairs.csv | wc -l)"
echo "inter=$(comm -12 <(run_dirs paper/allocation/data/primary30_dispositions.csv) \
                  <(run_dirs paper/allocation/data/scored_pairs.csv) | wc -l)"
echo "union=$(sort -u <(run_dirs paper/allocation/data/primary30_dispositions.csv) \
                  <(run_dirs paper/allocation/data/scored_pairs.csv) | wc -l)"
echo "exists_primary=$(run_dirs paper/allocation/data/primary30_dispositions.csv | while read -r p; do [ -e "$p" ] && echo EXISTS; done | wc -l)"
echo "exists_extended=$(run_dirs paper/allocation/data/scored_pairs.csv | while read -r p; do [ -e "$p" ] && echo EXISTS; done | wc -l)"
# -> primary=12 extended=12 inter=0 union=24 exists_primary=0 exists_extended=0

# 48 摘要（仅 manifest_sha256；config_sha256 仅 18 个条目；历史时点）
jq -c '[.families[][]] | {n:length, complete:(map(select(.complete==true))|length),
       manifest_digest:(map(select(.manifest_sha256!=null))|length),
       config_digest:(map(select(.config_sha256!=null))|length)}' paper/mechanism/data/ccfa_ext.json
# -> {"n":48,"complete":48,"manifest_digest":48,"config_digest":18}
jq -r '.families | to_entries[] | .key as $fam | .value[] |
       [$fam,.tag,(.manifest_sha256//"NULL"),(.config_sha256//"NULL")] | @tsv' paper/mechanism/data/ccfa_ext.json |
  while IFS=$'\t' read -r fam tag msha csha; do
    d="experiments/results/ccfa_ext_${fam}/${tag}"
    mm=$([ -f "$d/MANIFEST.json" ] && sha256sum "$d/MANIFEST.json" | cut -d' ' -f1 || echo NULL)
    [ "$msha" = "NULL" ] || [ "$mm" = "$msha" ] || echo "MANIFEST_MISMATCH $fam/$tag"
    if [ "$csha" != "NULL" ]; then
      cc=$([ -f "$d/config.json" ] && sha256sum "$d/config.json" | cut -d' ' -f1 || echo NULL)
      [ "$cc" = "$csha" ] || echo "CONFIG_MISMATCH $fam/$tag"
    fi
  done   # expected: 无 MISMATCH（48/48 manifest；18/18 已列 config；其余 30 个 config_sha256=null）
```

以上命令在 `knowledge-restored` 根目录只读执行（用 bash 进程替换做集合比较），未写盘；复核前后 `git status --short` 均为 12 条 untracked、无 tracked 改动。

### 10.6 同日现场 delta（48 仅为摘要时点观测；与上述计数勘误分开）

- `knowledge-restored` 在本次复核时 `HEAD = a870700`（`2026-12-25 11:01:26 +0800`），较上文 §1.1 的 `e46d2b9`（`09:00:39`）新增了 `9763afe`（`10:14:26`，`refresh ccfa_ext snapshot: include all 48 completed cells + q06b_ulpscope family`）。
- **历史时点限定**：以下只是本次复核在 `a870700` / `9763afe` 时点的只读观测，不是对更晚现场或长期状态的断言；`paper/mechanism/data/ccfa_ext.json` 当前工作区 mtime 为 `2026-12-25 11:01:26 +0800`。上文 §1.1 / §2.3.1 / §6 P2 的旧记录保留不改。
- **48 摘要范围限定**：`ccfa_ext.json` 在该时点包含 **48** 个 `complete` cell 记录（`gemma2b` 20 + `q06b` 10 + `q06b_ulpscope` 18）和 **1** 个 `excluded`（`q06b_ships200_remat50_s1`，`no MANIFEST.json (unfinished cell)`）。本次只复核了**摘要字段**：
  - `manifest_sha256`：48/48 个条目均有记录，且与本地 `experiments/results/ccfa_ext_<family>/<tag>/MANIFEST.json` 的 sha256 一致；
  - `config_sha256`：仅 18 个条目有记录（18/18 match），其余 30 个为 null；不是 48/48 config 核实；
  - 未重算 48 个 cell 的 metrics/generations，也未核实它们与原集群 raw run 的一致性；因此 “48 complete” 仅是该时点快照的记录字段与本地目录摘要的一致性观测，不是对 48 个 cell 结果或原集群的全面核实。
- 故上文 §2.3.1 / §6 P2 中“原快照 14 cells + 2 个陈旧 excluded”“若现在重跑会得 30 complete”是 `e46d2b9` 当时（10:14 之前）的历史记录，现已被 `9763afe` 的 48-cell 快照取代（上述时点与摘要范围限定内）；原文保留不改，只在此标记现场 delta。
