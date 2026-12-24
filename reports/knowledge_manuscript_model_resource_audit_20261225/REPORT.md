# 只读审查：三篇独立稿件的模型覆盖、训练资源发现机制与"可用 / 在用 / 缺数据"证据

- 审查对象：`/mnt/rangehow/github-recovery-2026-11/knowledge-restored`（现场只读）
- 现场基线：`HEAD = e1b87bb`（`2026-12-23 11:10:03 +0800`，`polish(know-c)`），工作树有 58 条未提交变更（28 M + 30 ??；含三份 `main.pdf` 于 `2026-12-24 02:18–02:23` 被再次生成）。
- 本报告落盘：ToFu 独立树 `worker/asgn-e4c8365461f2`（已先合并 `main = b0e9a00ff0`），不改动 knowledge-restored、ToFu 数据库、部署或任何其他工作区。
- 只读约束执行情况：未启动任何实例/训练/渲染/部署；未查询任何数据库；未访问外网或付费接口；未重放历史操作；模型文件只读取目录与 `.safetensors` 字节大小，不加载权重、不下载。
- 现场沙箱内直接运行 `nvidia-smi --query-gpu=...` 返回 `Failed to initialize NVML: Unknown Error`，因此"在用"GPU 证据取自已落盘的最新探针 `reports/gpu_probe/20261221T100650Z.*`，不是本次实时测量（见 §3.4）。

---

## 0. 结论摘要（先看这五条）

1. **三篇独立稿件的实际模型覆盖远小于仓库里存在的证据**：
   - Know-A（`paper/main.tex`）：2 个编码器（`gte-multilingual-base`、`BAAI/bge-large-en-v1.5`）+ 2 个读者/跨族判官（`Qwen/Qwen2.5-7B-Instruct` ↔ `meta-llama/Meta-Llama-3.1-8B-Instruct`）。
   - Know-B（`paper/allocation/main.tex`）：`Qwen3-0.6B-Base`（231 runs）+ Google `Gemma-2B`（2.51B，15 runs）+ `Qwen2.5-7B`（196 个 cross-scale macro cells；其中 7B×wiki200 来自既有 8×H200 运行，7B×c200 未跑）。
   - Know-C / ULP-Scope（`paper/mechanism/main.tex`）：`Qwen3-0.6B-Base`、`Qwen2.5-1.5B`、Google `Gemma-2B`（2.506B）；方法本身（ULP-Scope online/midrun/SR）只在 `Qwen3-0.6B` 与 `Gemma-2B` 上测过，`Qwen2.5-1.5B` 只有 bf16/fp32/kahan/sr 基线。
2. **ULP-Scope 的"同族放大"与"跨代对照"都是缺口，而不是已覆盖的轴**：
   - 论文摘要/贡献声称 "`3` model scales (`0.6B`–`2.5B`), `2` architecture families (`Qwen` and `Gemma`)"，但这三个模型把**规模、代际、家族**三者绑在一起：`Qwen3-0.6B`（Qwen3 代）vs `Qwen2.5-1.5B`（Qwen2.5 代）既跨代又不同规模；`Gemma-2B` 又换家族且规模再变。不存在同族等条件放大序列，也不存在同规模跨代对照。
   - **同族放大**：`Qwen2.5-3B` 的机制证据其实已经冻结在 `paper/mechanism/data/cells.json`（25 个 q3b cell：cuda 3 seeds × bf16/fp32/kahan/lr5x/sr；npu 2 seeds × bf16/fp32/kahan/sr + bf16_fp32opt 2）和 `paper/mechanism/data/evalprec_2x2.md`（1 seed：bf16 0.044 vs fp32 0.887），但**现行 shipped 的 `paper/mechanism/main.tex` 对 "3B" 的提及为 0 次**——Gen-3 重写把这条同族 rung 从正文删掉了（生成表 `tab_em3b.tex`/`tab_arms.tex`/`tab_evalprec.tex` 和校验器仍在）。`Qwen2.5-7B` 只有 2×24GiB 上的容量失败记录（`sevenB_evidence.json`）和两个**空目录** `experiments/results/knowc_gen3_qwen7b/{bf16_lr1e-5_s1,ulp_scope_res_lr1e-5_s1}`；同族 7B 没有结果。
   - **跨代/跨族对照**：`Meta-Llama-3.1-8B` 的 `ccfa_ext_llama8b` run 只有 **epoch-0 基线生成文件**（4 个 generations JSON + config；无 `metrics.jsonl`、无 `MANIFEST.json`、无 `DONE`），不是结果；`Qwen2.5-7B` 同样无结果。
   - **可用但未用的候选**（文件系统上有完整权重，只读统计）：同族放大 `Qwen2.5-3B`（6.17 GB，HF hub）、`Qwen2.5-7B`（15.23 GB，HF hub）、`gemma-2-9b-it`（18.48 GB）、`Qwen3-8B`（16.38 GB）；跨代/对照 `Qwen2.5-0.5B`（0.99 GB）、`Qwen3.5-9B`（19.31 GB，12-23 新增）、`Olmo-3-7B-Instruct`（14.60 GB，12-23 新增）、`Meta-Llama-3.1-8B`（16.06 GB）。
3. **训练资源发现机制存在且可审计**，分两层：GPU 场地发现（`reports/gpu_env.sh` → `systemd-run --user` 瞬时 unit；`reports/gpu_probe/gpu_probe.py`；`experiments/launch.py` 的 `nvidia-smi --query-gpu=index,memory.free` + `pick_gpus` + `--min-free-mb`；`results/posthoc_a/paperA_cells_runner.py` 的 `--allow-uuids --min-free-mib`）与模型/语料发现（`experiments/configs/*.json` 硬编码 HF snapshot 路径；`reports/bc_experiment_plan_20261213/verify.py` 扫描两个 HF hub 的 `*.safetensors`；`directions/*/code/cells.py` 仍指向已不存在的 `/mnt/dolphinfs`）。
4. **7B 的"不可行"只在 2 卡分区成立，不是整机结论**：`results/paper_c_evidence/probe_7b_capacity.json` 给出 fp32 `min_gpus_at_24Gb_zero3 = 6`、bf16 `= 5`；最新探针 `20261221T100650Z` 显示本机 `7` 张 3090 全部 `cuInit=0`、7/7 matmul 通过（12-13 的 `8 on bus / 7 bound / 6 NVML` 已恢复），但**同一快照里 7 张卡均被其他 python 进程占用**（19.1/2.8/7.1/8.8/21.3/14.8/15.6 GiB used）——卡是"可用但当时不在空闲"。
5. **Gen-3/Gen-6 重写后，三篇论文的数值校验链全部失效，且 live gate 记录与 shipped PDF 不一致**（与"缺数据证据/数值对照"直接相关，属于跨条目发现）：
   - 三篇 `main.tex`/sections 的 `\nm{` 宏计数均为 **0**（全部改成硬编码数字）。
   - `paper/mechanism`: `check_numbers.py` rc=1（456 problems；"0 macros used in main.tex"）；`check_artifacts.py` rc=1（488 problems）；`check_7b_evidence.py` rc=1（10 FAIL）。
   - `paper/figs/check_numbers.py`（Know-A）直接崩溃：`FileNotFoundError: .../paper/sections/analysis.tex`（Gen-3 重写删除了 `analysis.tex`，但校验器仍读它）。
   - `paper/allocation/scripts/check_numbers.py`（Know-B）rc=1（"CHECK FAILED ... main.tex does not state ..."）。
   - `review/check_shipped.py` rc=1：`6 failure(s): 3 shipped PDF(s) not named by a live record, 3 orphan pin(s)`；live record（`gate_20261220T203151Z...`）仍钉 `A=33bb3457… / B=fc83746b… / C=7d4841f7…`，而当前 HEAD PDF 为 `A=bf718060… / B=f9cd7470… / C=8e34d0a7…`（17/14/14 页），工作树（Dec 24 重生成）又分别是 `A=2fb88d13… / B=4a6ab3d7… / C=d7920cf8…`。

---

## 1. 独立稿件清单与身份

`paper/.tofu_paper_meta.json`、`paper/allocation/.tofu_paper_meta.json`、`paper/mechanism/.tofu_paper_meta.json` 均声明 `venue: ICML 2027`、`stage: submission`、`paper_type: long`、`entry_tex: main.tex`。当前独立稿件恰为 3 篇：

| 代号 | 入口 | 标题（HEAD 源） | HEAD PDF | 页数 |
|---|---|---|---|---:|
| Know-A | `paper/main.tex`（107 行，`\input` 7 个 `paper/sections/*.tex`） | *Scale-Calibrated Sub-Kilobyte Document Addressing and Claim-Verified Abstention for Compact Retrieval-Augmented Systems* | `bf718060e84f7bd0…`（工作树 `2fb88d13…`） | 17 |
| Know-B | `paper/allocation/main.tex`（579 行，自包含） | *When Excess-Loss Mixing Breaks Down: Finite-Corpus Reference-Model Collapse, Rolling-EMA Mirror Descent, and Allocation Trade-Offs in Knowledge Injection* | `f9cd7470549027bd…`（工作树 `4a6ab3d7…`） | 14 |
| Know-C | `paper/mechanism/main.tex`（637 行，自包含） | *ULP-Scope: Diagnosing Silent BF16 Extraction Collapse, Preventing SR Random-Walk Drift, and Self-Healing Knowledge Injection* | `8e34d0a7c1c7886d…`（工作树 `d7920cf8…`） | 14 |

其他非当前稿件：`paper/framings/{A_synthetic_data,B_amortized_hypernetwork,C_selective_training}.tex`（旧立意片段）；`submissions/acl2027_knowledge/{A,C}`（ACL 2027 旧投稿存档）；`supplementary/out/analysis/{allocation,mechanism}/main.tex`（旧补充包副本）。`paper/.tofu/paper_generations/gen_1/mechanism/` 保存着 Gen-3 重写前的 mechanism 全套（`main.tex`/scripts/tables，见 §6）。

---

## 2. 每篇稿件的模型覆盖（以现行 shipped 源为口径）

### 2.1 Know-A（`paper/main.tex` + `paper/sections/*.tex`）

| 角色 | 模型 | 证据（源 / 数据 / 本机权重） |
|---|---|---|
| 稠密 / 学习稀疏编码器 | `Alibaba-NLP/gte-multilingual-base`（768-d CLS，Matryoshka + 8-bit PQ + sparse impact head） | `paper/sections/appendix.tex`（`tab:app_repro_hparams`，`\texttt{Alibaba-NLP/gte-multilingual-base}`）；`paper/scripts/run_knowa_gen5_scale50k.py:411` / `run_knowa_gen6_addons.py:245` 指向 `/mnt/rangehow/models/gte-multilingual-base`；本机存在（0.61 GB 权重） |
| 编码器（byte-matched / 2×2 / recite eval） | `BAAI/bge-large-en-v1.5`（1,024-d） | `paper/sections/appendix.tex`；`paper/scripts/run_byte_matched_addressing.py:221` 指向 HF snapshot `…/models--BAAI--bge-large-en-v1.5/snapshots/d4aa6901…`；本机 HF hub 存在（1.34 GB 权重） |
| 读者 + 跨族判官 | `Qwen/Qwen2.5-7B-Instruct` ↔ `meta-llama/Meta-Llama-3.1-8B-Instruct` | `paper/sections/appendix.tex`（"Reader \& Cross-Family Judges"）；`run_cck_2x2_disentangle.py:259-260` 等调用本地 vLLM `http://127.0.0.1:8105/v1`（Qwen2.5-7B-Instruct）与 `:8106/v1`（Meta-Llama-3.1-8B-Instruct）；校准阈值 `τ* = -0.125`（Qwen）/ `-1.249`（Llama），`n_cal=60 / n_test=240`，2,400-eval 5×2，300-QA gate，greedy `T=0, seed 42` |
| 权重大小 | `/mnt/rangehow/models/Qwen2.5-7B-Instruct` 15.23 GB；`/mnt/rangehow/models/Meta-Llama-3.1-8B-Instruct` 16.06 GB | 只读目录 + safetensors 大小 |

- Know-A **不再声称**注入 store 训练：Gen-3 稿中无 `Qwen3-0.6B` / `Qwen2.5-1.5B` / `3B` store 字样；但仓库里仍有上一代 M8a 3B news store 的冻结行 `paper/figs/data/m8a_gv_3b_row.json`、表 `paper/figs/tables/app_m8a_gv_3b_tab.tex`，且 `paper/figs/check_numbers.py` 有 52 处 `m8a` 期望文本；`paper/figs/data/models.csv` 仍是旧数据（`Qwen2.5-1.5B`、`Qwen2.5-1.5B-Instruct`、`Qwen2.5-3B` 轨迹）。这些属于**数据仍在、正文与校验器错位**，不是现行模型覆盖。
- 语料侧：`paper/data/knowa_gen5..gen8_*.json` 冻结了规模扫描结果（N 171→956,566，Heaps R²=0.9968）；但百万语料由 `paper/scripts/run_knowa_gen7_1M_and_cckopt.py` 现场 `load_dataset("hotpot_qa","fullwiki")` 等构建（本机 HF hub 未发现 hotpot_qa/squad 数据集目录），不是本地可离线重建的冻结语料。

### 2.2 Know-B（`paper/allocation/main.tex`）

| 模型 | 覆盖与数量 | 证据 |
|---|---|---|
| `Qwen3-0.6B-Base` | 231 runs（micro-allocation、3×2 decoupling、DWA、Kendall、K=3 multi-domain、N=1,000 Wiki） | 摘要/§+ `paper/allocation/main.tex:369`：442 runs 分解 = 231 Qwen3-0.6B-Base + 15 Gemma-2B + 196 cross-scale macro cells；`paper/allocation/data/` 冻结 244 个 `MANIFEST.json`（84 个 `model_path=/mnt/rangehow/models/Qwen3-0.6B-Base`） |
| Google `Gemma-2B`（2.51B） | 15 runs（wide-bound DoReMi-Retention 等） | `paper/allocation/main.tex:236-256`；`paper/allocation/data/` 中 `gemma2b` 相关 15 个 manifest（如 `gen6_decouple_k3_gemma/gemma2b_ships200_doremi_retention_wide_s{1,2}`，各含 `overall_em 0.748` 等）；本机 `/mnt/rangehow/models/gemma-2b` 5.01 GB |
| `Qwen2.5-7B` | 196 cross-scale macro cells；7B×wiki200 的 108 行预注册测试（94 decisive + 4 tie = 98/108 resolved；10 unresolved）；7B×c200 未跑 | `paper/allocation/data/matrix_cells.csv`；`status_report.md`；`directions/B_supervision/results/grid/CAPACITY_REQUEST_7B_c200.json`；本机 HF hub `models--Qwen--Qwen2.5-7B` 15.23 GB（snapshot `d149729398…`） |
| 硬件 | 全部运行在单张 RTX 3090 (24 GiB)（`batch 8` for K=2 / `9` for K=3；BF16 compute + FP32 master + AdamW） | `paper/allocation/main.tex:369` |

- 7B wiki200 数值是**从既有集群运行结转**（`/mnt/dolphinfs` 已不存在：`ls /mnt/dolphinfs` → `No such file or directory`），只有冻结 CSV（`paper/allocation/data/{scored_pairs,dispositions,predictions_preregistered}.csv`）支撑，不能在本机重算。
- 语料可用性（`reports/bc_experiment_plan_20261213/verify.json`）：`c200` (`fictional_v2_200`)、`ships200`、`natural_wiki` 存在；`c400`、`s500` **不存在**；`wiki200` 原版缺失（`data_rebuild/data/wiki200` 明确"NOT the paper's"且不同源）；`wiki415` 原版路径未在检查表内、仅在 `data_rebuild/data/wiki415` 存在重建版。

### 2.3 Know-C / ULP-Scope（`paper/mechanism/main.tex`）

| 模型 | 现行稿件角色与种子 | 方法覆盖（ULP-Scope） |
|---|---|---|
| `Qwen3-0.6B-Base`（0.596B，Qwen3ForCausalLM） | ships200 3 seeds core；natural_wiki 3 seeds；35-run SR-drift audit | 有：ULP-Res online/ midrun / ULP-SR |
| `Qwen2.5-1.5B`（1.54B，Qwen2ForCausalLM） | ships200 / c200 / natural_wiki 各 3 seeds | **无**：只有 bf16 / bf16_fp32opt / sr / fp32 / kahan 基线（`repl_arms.json`、`natural_docs_15b.json`） |
| Google `Gemma-2B`（2.506B，GemmaForCausalLM） | ships200 2 seeds core；natural_wiki 2 seeds core | 有：ULP-Res online；midrun（15 ep 剩 10 ep） |
| （未进正文）`Qwen2.5-3B` | 旧冻数据：`cells.json` 25 cells（cuda 3 seeds × bf16/fp32/kahan/lr5x/sr；npu 2 seeds × bf16/fp32/kahan/sr + bf16_fp32opt 2）；`evalprec_2x2.md` 1 seed（bf16 0.031–0.044 vs fp32 0.887，20 ep） | 仅 Kahan/SR/bf16_fp32opt 等旧臂；无 ULP-Scope 臂 |

- 论文自述覆盖（`paper/mechanism/main.tex:86`）："`3` model scales (`0.6B`--`2.5B`), `2` architecture families (`Qwen` and `Gemma`)"；`:204` 列出三模型与语料（`ships200` 200 docs / 480 held-out + 480 paraphrase + 480 cloze；`c200` 200 biographies；`natural_wiki` 171 real post-cutoff articles / 175 held-out QA）；`:382` Limits 写 "validating \ULPSR{} and \ULPRes{} inside `7B`--`70B` distributed FSDP/ZeRO-3 pipelines remains an engineering next step"（**未写 7B 2-card 实测容量不足数字**；`check_7b_evidence.py` 因此失败）。
- 冻结数据 `paper/mechanism/data/` **完全没有 `ulp_scope`**：`grep -rl "ulp_scope\|ULPRes\|ulp_scope_online\|ulp_scope_midrun\|ulp_scope_sr" paper/mechanism/data/*.json` 返回 0 个文件；`freeze_ccfa_ext.py` 的 `SRC` 只有 `ccfa_ext_gemma2b` 与 `ccfa_ext_q06b`（旧 seed-1 的 6+8 cells），不含 `ccfa_ext_q06b_ulpscope`（18 cells）与 LLAMA。
- 现行 Table 1 的 ULP-Scope / natural_wiki 数值可从 raw run 目录重算并吻合（只读脚本）：
  - `experiments/results/ccfa_ext_q06b_ulpscope/q06b_ships200_ulp_scope_online_s{1,2,3}` → 0.8375/0.7667/0.8292，mean **0.8111**（表 0.8111±.0387）；`…ulp_scope_midrun_s*` → **0.8187**；
  - `q06b_natural_wiki_bf16_s*` → mean **0.0632**；`…ulp_scope_online` → **0.1321**；`…kahan_bf16` → **0.1589**；
  - `ccfa_ext_gemma2b/gemma2b_natural_wiki_bf16_s{1,2}` → **0.0531**；`…ulp_scope_online` → **0.1125**；`…kahan_bf16` → **0.1594**；
  - 这些 raw 目录已提交（`git ls-files`：`ccfa_ext_q06b_ulpscope` 194 个、`ccfa_ext_gemma2b` 190 个、`knowc_gen3_sr_drift` 240 个、`ccfa_ext_llama8b` 5 个），但**未被任何冻结脚本 digest 化**，也不被 `check_artifacts.py` 重算。
- SR-drift 审计：`experiments/results/knowc_gen3_sr_drift/` 共 41 个目录、40 个 `DONE`（缺 `ulp_scope_res_lr2e-5_s2/DONE`），模型均为 `/mnt/rangehow/models/Qwen3-0.6B-Base`；论文引用 "35 runs" = 5 臂 × (3 seeds@5e-6 + 3@1e-5 + paired s1@2e-5)，另有 5 个未引用的 s2 high-LR 目录（其中 4 个有 DONE）。`paper/mechanism/data/*.json` 无任何 `sr_drift`/`dormant_drift` 字段，Table 2 数值只能对 raw `RESULT.json` 复算。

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
  - `nvidia-smi --query-gpu=index,...,memory.used,utilization.gpu` 显示 7 张卡分别 `19140/2766/7094/8758/21344/14794/15586 MiB` 被 **其他 python 进程** 占用（PIDs 2230808/2230909/2231026/2231026/2237667/2237778/2237856）——即最近一次落盘证据里 7 张卡都在**被其他工作使用**（非 knowledge-restored 的任务）。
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
| Qwen2.5 1.5B | 是（基线 5 臂；**无 ULP-Scope 臂**） | `repl_arms.json`（33 cells）、`natural_docs_15b.json`（9 cells）、`repl_collapse.json`（12 cells） | **在用（仅基线）** |
| Qwen2.5 1.5B → 3B | **否（shipped 稿 0 次 3B）** | 冻结：`cells.json` 25 个 `q3b` cell（见 §2.3）+ `evalprec_2x2.md` 1 seed；生成表 `tab_em3b.tex` / `tab_arms.tex` / `tab_evalprec.tex` 仍在并被 `check_artifacts.py` 引用；`paper/.tofu/paper_generations/gen_1/mechanism` 是 Gen-3 前全套 | **数据已冻结但被 Gen-3 正文撤回（WITHDRAWN）** |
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

- "同族放大"只有 **Qwen2.5-3B 的旧冻结证据**（未进现行正文），7B/9B/8B 均未跑；"跨代对照"只有 **Qwen3-0.6B vs Qwen2.5-1.5B** 这个混杂对照，Llama-3.1-8B 只有基线生成。
- 论文 "zero-defect multi-family evaluation" 的**方法覆盖**实际上只有 2 个模型（0.6B Qwen3、2.5B Gemma）带 ULP-Scope 臂；1.5B 只有机制/基线臂。若审稿人把 "3 scales, 2 families" 读成"方法在三规模两家族上验证"，则**缺少 1.5B 上的 ULP-Scope 结果**（不需要新模型，`Qwen2.5-1.5B` 权重与 2×3090 足够，`repl_config` 已给出 1.5B 2-card 成本 30ep，约 0.81h/9 cells）。

---

## 5. "可用 / 在用 / 缺数据"汇总（模型 × 稿件）

| 模型 | 可用（本机权重） | 在用（shipped 稿件） | 缺数据 / 备注 |
|---|---|---|---|
| `Qwen3-0.6B-Base` | 是（1.19 GB，3 处：`/mnt/rangehow/models`、HF hub、ToFu mcp-cache） | Know-B（231 runs）、Know-C（core+SR audit） | Know-B 无 `wiki200` 原版；Know-C 的 `ulp_scope` data 未冻结、`check_*` 失败 |
| `Qwen2.5-1.5B` | 是（3.09 GB） | Know-C（基线 5 臂；natural15b 9 cells） | **无 ULP-Scope 臂**；Know-A 旧 `models.csv` 有旧轨迹、现行稿不再提 |
| `Gemma-2B` | 是（5.01 GB） | Know-B（15 runs）、Know-C（core 2 seeds + natural 2 seeds） | Know-C ULP online/midrun 与 natural 只对 raw runs 可重算；`ccfa_ext_gemma2b` 中 `selective_attn_kahan_s1` 等 2 个未完成 cell 在 `ccfa_ext.json` 记为 excluded |
| `Qwen2.5-7B`（base） | 是（HF hub 15.23 GB） | Know-B（196 macro cells，7B×wiki200 结转；7B×c200 缺） | Know-C 7B 只有容量失败/空目录；`/mnt/rangehow/models` 只有 7B-Instruct 无 7B base（HF hub 有） |
| `Qwen2.5-3B` | 是（HF hub 6.17 GB） | **否**（shipped Know-C 0 次 3B；旧冻结数据有 25 cells） | 同族 rung 被 Gen-3 正文撤回；权重/数据都在 |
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
- 见 §4。要点：ULP-Scope 方法只测 0.6B(Qwen3) 与 Gemma-2B；1.5B 无方法臂；3B 冻结数据被 Gen-3 正文删除；7B 无结果；Llama-3.1-8B 仅 epoch0；无同规模跨代对。
- 若按论文的 "multi-family evaluation" 声称审计，这是 claim–evidence 的范围缺口（generality），不是单纯资源不足：至少 1.5B 上的 ULP-Scope 方法臂与同族 3B 行的恢复是低成本可补的。

### P2 — 冻结数据快照未覆盖 Gen-3 新实验
- `paper/mechanism/data/*.json` 无 `ulp_scope`（0 命中）；`freeze_ccfa_ext.py` 的 `SRC` 只含 `ccfa_ext_gemma2b` 与 `ccfa_ext_q06b`（旧 seed1），不含 `ccfa_ext_q06b_ulpscope`、`ccfa_ext_llama8b`、`knowc_gen3_sr_drift`；`experiments/configs/natural15b.json` 的 1.5B natural 9 cells 已冻结（`natural_docs_15b.json`）但 `ccfa_ext_gemma2b/gemma2b_natural_wiki_*` 6 cells 未冻结。
- 结果：Table 1 的 ULP-Scope / natural 部分、Table 2 的 SR-drift 数值只能对 `experiments/results/*` raw 目录复算（本次已抽验吻合），但不在 paper 的 digest/重算机制内。

### P2 — 训练资源"发现"机制只在实验脚本层，存在历史断链
- 旧集群路径 `/mnt/dolphinfs` 已消失；`directions/*/code/cells.py`、`paper/mechanism/scripts/snapshot.py` 仍指向它，不能作为当前资源发现入口。
- 沙箱不能直接 `nvidia-smi`（NVML Unknown Error）；实际入口是 `reports/gpu_env.sh` 的 systemd transient unit + `gpu_probe.py`。
- 12-13 硬件快照（8 on bus / 7 driver-bound / 6 NVML，`a1:00.0` dead）到 12-20/21 已恢复为 7 设备全 PASS；文档引用旧状态时需注意日期。
- 最新 12-21 探针显示 7 卡均被其他 python 进程占用（非本次/知识项目）；`7B fp32` 需 6 卡、`bf16` 需 5 卡的容量结论只在 2 卡分区测试过；整机当前是否空闲未在本次实时测量。

### P2 — 语料/原始数据缺口
- Know-B：`c400`、`s500`、原 `wiki200` 缺失（verify.json）；7B wiki200 数据为既有集群结转，不可本机重算（`/mnt/dolphinfs` 不存在）。
- Know-A：百万规模语料依赖在线 `load_dataset("hotpot_qa", "fullwiki")`，本机无 `hotpot_qa` 数据集缓存；`data_rebuild` 版明确不是论文原语料。
- Know-C：3 个语料均本地存在（ships200、fictional_v2_200、natural_wiki 171 docs/420 q）。

### P3 — Know-A Gen-3 删除 M8a 3B store 内容但保留数据/校验器
- `paper/figs/data/m8a_gv_3b_row.json`、`paper/figs/tables/app_m8a_gv_3b_tab.tex` 存在、`check_numbers.py` 有 52 处 `m8a` 断言；`paper/sections/*.tex` 与 `paper/main.tex` 中 `m8a` / `3B` store 命中 0。`paper/sections/analysis.tex` 被删，导致 checker 崩溃。

### P3 — 当前 PDF 与 HEAD 不一致（现场 58 条 dirty）
- `git status --short` 显示 `paper/{main,allocation/main,mechanism/main}.pdf` 均 M（Dec 24 重生成），HEAD 与工作树哈希不同；页数均为 17/14/14。knowledge-restored 项目内已记录该 58 条 dirty 的归属问题（见其 `.tofu/memory/STATE.md`），不是本次造成；本次未改、未清理。

---

## 7. 建议（全部可在只读审查后再决定；本次未执行）

1. **先决定 Gen-3 稿件与旧冻结器的关系**：要么在现行 `main.tex` 恢复 `\nm{}` 宏并从 `data/` 生成、更新 `prose_inventory.json`/`check_artifacts.py` 期望；要么明确退役上一代 scripts/tables/numbers（含 `tab_em3b/tab_arms/tab_evalprec/tab_nd15b/tab_repl*` 等）并从 `paper/.tofu/paper_generations/gen_1` 归档。保持现在“三者并存”会让所有数值对照和 `check_shipped` 持续红。
2. **把 Gen-3 新数据冻结进 `paper/mechanism/data/`**：`ccfa_ext_q06b_ulpscope`（18 cells）、`ccfa_ext_gemma2b/gemma2b_natural_wiki_*`（6 cells）、`knowc_gen3_sr_drift`（40 DONE/35 quoted；注意缺 1 个 DONE 的 `ulp_scope_res_lr2e-5_s2`）、`ccfa_ext_llama8b`（明确记 `incomplete/no result`，不得当结果）。同步更新 `freeze_ccfa_ext.py` 的 `SRC` 与 `check_*`。
3. **ULP-Scope 覆盖补强优先级**（按成本/证据价值）：
   - 最低成本：`Qwen2.5-1.5B` 上补 ULP-Scope online（3 seeds，2×3090，已有 config/脚本，约 0.8 h/9-cell 量级的历史实测）。
   - 同族放大：恢复/纳入已有 `Qwen2.5-3B`（25+ 旧 cells 已在 `cells.json`），并在正文 Limitations 说明 3B 为同族 rung；如需新跑，`Qwen2.5-3B` 6.17 GB 权重现成。
   - 跨代对照：同规模对 `Qwen2.5-0.5B`（0.99 GB）vs `Qwen3-0.6B-Base`（1.19 GB）或 `Qwen2.5-7B` vs `Qwen3-8B`（15.23/16.38 GB），权重都在本机。
   - 7B：把 "2×24 GiB 实测 shortfall（6 卡 fp32 / 5 卡 bf16）" 写回 Limitations；若要真跑，需 6 张空闲 3090（本机 7 张在 12-21 快照皆被占用，需先协调；不要在没有 6 张空闲卡时声称可跑）。
   - `ccfa_ext_llama8b` 只有 epoch0：在论文/数据里明确标为未完成，或清理空壳避免被误当 8B 结果。
4. **门禁记录**：Gen-3 PDF 落定后重跑 gate 并 emit 新 live record，再 `check_shipped`；当前 live record 指向 53/22/25 页旧 PDF，与 17/14/14 现行 PDF 不一致。
5. **资源发现脚本收口**：把 `directions/*/code/cells.py` 的 `/mnt/dolphinfs` 默认值替换为本地可解析路径或显式报错；将 `gpu_probe` 的最新状态（2026-12-21）更新到 GPU 健康文档，纠正 12-13 的“6 NVML”旧表述；把 `launch.py` 的 free-card 发现逻辑作为唯一 GPU 资源发现入口记录在 runbook（现为 `reports/gpu_env.sh` + `reports/gpu_probe` + `launch.py` 三处，缺一 centralized 说明）。

---

## 8. 本次只读复核命令与结果（可复现）

```text
# 稿件身份 / 模型覆盖 / 数据冻结
cd /mnt/rangehow/github-recovery-2026-11/knowledge-restored
git log -1 --format='%h %ci %s'            # e1b87bb 2026-12-23 11:10:03 +0800
grep -c '\\nm{' paper/main.tex paper/allocation/main.tex paper/mechanism/main.tex  # 0 0 0
pdfinfo paper/main.pdf                     # Pages: 17  (工作树 2fb88d13…; HEAD bf718060…)
pdfinfo paper/allocation/main.pdf          # Pages: 14  (工作树 4a6ab3d7…; HEAD f9cd7470…)
pdfinfo paper/mechanism/main.pdf           # Pages: 14  (工作树 d7920cf8…; HEAD 8e34d0a7…)

# 校验器（只读，均无写文件操作）
cd paper/mechanism && python3 scripts/check_numbers.py     # rc=1, 456 problems
cd paper/mechanism && python3 scripts/check_artifacts.py   # rc=1, FAIL: 488 problem(s)
cd paper/mechanism && python3 scripts/check_7b_evidence.py # rc=1, 10 FAIL
cd paper/figs && python3 check_numbers.py                  # rc=1, FileNotFoundError sections/analysis.tex
cd paper/allocation && python3 scripts/check_numbers.py    # rc=1, CHECK FAILED...
python3 review/check_shipped.py                            # rc=1, 6 failure(s)

# 冻结 vs raw（抽验）
python3 - <<'PY'  # means from experiments/results/ccfa_ext_q06b_ulpscope & ccfa_ext_gemma2b
# q06b ships200 ulp_scope_online_s1..3 -> 0.8375/0.7667/0.8292 -> mean 0.8111
# q06b ships200 ulp_scope_midrun_s1..3 -> 0.8042/0.8042/0.8479 -> mean 0.8187
# q06b natural bf16 -> 0.0632; ulp_scope_online -> 0.1321; kahan_bf16 -> 0.1589
# gemma2b natural bf16 -> 0.0531; ulp_scope_online -> 0.1125; kahan_bf16 -> 0.1594
PY
grep -rl "ulp_scope\|ULPRes\|ulp_scope_online\|ulp_scope_midrun" paper/mechanism/data/*.json  # 0 files
git ls-files experiments/results/ccfa_ext_q06b_ulpscope | wc -l   # 194
git ls-files experiments/results/ccfa_ext_gemma2b | wc -l         # 190
git ls-files experiments/results/knowc_gen3_sr_drift | wc -l      # 240
git ls-files experiments/results/ccfa_ext_llama8b | wc -l         # 5

# 运行目录完整性
# ccfa_ext_q06b_ulpscope: 18 dirs / 18 DONE / 18 MANIFEST
# ccfa_ext_gemma2b:      20 dirs / 20 DONE / 20 MANIFEST
# ccfa_ext_q06b:         11 dirs / 10 DONE / 10 MANIFEST (q06b_ships200_remat50_s1 无 DONE)
# ccfa_ext_llama8b:       1 dir  /  0 DONE /  0 MANIFEST
# natural15b:             9 DONE / 9 cell MANIFEST (+ run_manifests/MANIFEST.json + floor)
# knowc_gen3_sr_drift:   41 dirs / 40 DONE (缺 ulp_scope_res_lr2e-5_s2)
# knowc_gen3_qwen7b:      2 dirs / 0 files (untracked empty)

# GPU 资源发现证据
python3 - <<'PY'  # reports/gpu_probe/20261221T100650Z.json
# hostname good3090, cuInit 0, cuda_available true, device_count 7, verdict PASS
# nvidia-smi: 7 GPUs, used 19140/2766/7094/8758/21344/14794/15586 MiB by python PIDs
PY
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
- 对"当前 shipped"的判定以 `knowledge-restored` HEAD 源码/PDF 与冻结 data 为准，同时标出了工作树 dirty 的 PDF 差异；未对 dirty 的 58 项做归属判断。
- 术语"同族放大 / 跨代对照"未在仓库文档中出现，本报告采用 §4 开头显式定义并标注为解释。
