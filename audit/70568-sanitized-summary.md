# 70568 固定候选：脱敏独立审计摘要

**结论：不能据此宣称候选全面安全通过，也不能将合成性能结果视为线上体验。** 指定基线为 `1213bf507d1e7640faa80c34dcc1e9d9d80f559a`，候选为 `70568bc8dc7745149c55d300dc3a95c6c1759348`。本摘要仅整理既有独立审计证据；本次未重跑产品测试或基准实验，不包含可执行探针、具体复现序列或用户私有数据。

## 1. 源码关系与权限结论

指定基线是候选祖先。两者的 Git tree 分别为 `1401cf095558f660b5c40c32a2fde6d8a7bd5735` 和 `6700c381a1b864478e3d493ed3a0b0014bbce8ed`。完整树差异为 **30 个文件（新增 20、修改 10）、64,052 行新增、98 行删除**；基线之后有 12 个仅为候选可达的提交。候选的同步合并同时包含共享基线，不能只看合并第一父节点来归因。

实际入口涉及项目 progress/history 路由及 coordinator progress、history、evidence 和 project-dispatch 模块。以下是固定树对应源码的 SHA-256；`—` 表示基线中不存在。哈希对照证明指定内容一致，不是对未列依赖或历史运行环境的运行时证明。

| 模块 | 基线 `1213` | 候选 `70568` |
|---|---|---|
| `routes/api_v1/project_brain.py` | `1ba7835ea58374185a819257f0103bfbb4c6d7c5fcaf1abd3f183852ee84ad46` | 同左 |
| `routes/api_v1/auth.py` | `f28677f79c1a0b215a6b395bb3a10e1e77eee3f3221dadb7b147173d57f3d9e9` | 同左 |
| `lib/identity.py` | `cb0ec79e51ba986d803aac021c0b09eea4f416aa2706b956e6327b105652c124` | 同左 |
| `lib/conversations/coordinator_task_history.py` | `d66ab7dc9ee6b646a6e29d56dff147d3a03a40e862d955b25cba9538267ce1b6` | 同左 |
| `lib/conversations/coordinator_progress.py` | `4ac630062bc5d32c1f4f73c21cd6543539184ecdf4c359239dfb86124ea5b4e4` | `1815df2afd0107bf191d9c75df4047ad8c4012491f0dc7a3848db6010a7bbeb0` |
| `lib/conversations/coordinator_progress_evidence.py` | `a2302c8301c876449c44f79ea1185326e53d300aa64004caa692bc3aa4c5decb` | `0e20c68215d159dccd8fefbd0af800f40b948f7fa73b634a89d9d4355732eeef` |
| `lib/conversations/coordinator_work_evidence.py` | `4952f842d7d59e5ccf8999740bd9879f35df213cfa399ba773774238403d2bb5` | `a5fced587ae5951982d87e57475cb771e0846b8db94c0c2581b9d513518fcb0a` |
| `lib/conversations/coordinator_parallel_evidence.py` | `c2b0f0d8088fb7dc70c8d2103c906e342d56efaa41e7159cdd9a9715734a77b4` | `9b6aeb80a94b3492ce76629941546f55a09b9c573230c1b3a26f5db5d8269e43` |
| `lib/project_dispatch/segmented.py` | `6526d5abf3e9598ede2aa729c7d0d7db650d5c2ba3b1a7751173b767c9e0110b` | `d98ce7d391f6f27bba3d22a0d5af08c763844c33235727f6802f070efd6e4247` |
| `lib/conversations/coordinator_evidence_witness.py` | — | `47ad6217628cdc5bd37811e39cf4e69617f17895ad50a996c8b706921662a61d` |

既有独立合成对照的归因如下：

- **项目、owner 和 tenant：**所测正负控中，assignment 证据按相应 scope 过滤；同 owner/project、不同 tenant 的合成主体看到的 board/history 范围在两版相同，属于 baseline 已有边界。不能由此断言生产身份体系允许构造这种主体，也不能宣称所有字段或所有跨租户路径已隔离。
- **旧文档和重复标题：**在所测缺少旧版任务键的记录中，progress 与 history 的键兼容性不一致，两版结果相同，非候选新引入；未证明进一步真实环境后果。
- **版本化 witness 和并发撤销：**候选新增 witness；在所测撤销时序中，候选不再输出原先的正向证据，而 baseline 仍保留旧投影。**最终跨实体复核不是单一原子快照**；两版均存在最后复核之后状态再次变化的边界，不能证明所有并发撤销均不越权，时窗是否扩大亦未知。
- 合成对照使用受控端口和注入的合成身份，不验证真实凭据、真实存储 schema/admission、完整应用装配或所有并发执行。未新增多租户策略或变更权限默认。

## 2. 合成 SQLite 基准：独立聚合

原始最终 scope 数据 SHA-256 为 `081bf4a2de778ff2589c9a472789476f437d693d452124e4c5be6c7d5b0e4783`，Git blob SHA-1 为 `515f286dff089aa40b6813d7c6b0bd6462813b5c`。共有 **16 组 × 每组 61 个保留样本**：每组布局为 32 个任务，shared 布局共享一个 assignment，distinct 布局各用一个 assignment；32 是任务数，不是样本数。每种布局与延迟先有一次 fixture-first 观察，再保留 61 次；该首读不是新进程冷启动。0/1 ms 是每次存储交换的人为延迟。

四臂为固定历史模块、另一固定历史模块、复用前模块组合和候选模块组合；其余依赖来自当前合成运行环境，**不是完整产品版本的 before/after**。nearest-rank p50/p95 分别取 61 个排序值的第 31、58 个。表中交换及点读为记录的去重计数；具体查询次数记录的是最后一次观察，不代表每个样本的完整轨迹。

| 布局 | 延迟 ms | 臂 | evidence p50/p95 ms | HTTP p50/p95 ms | 交换/点读 | 最末 dispatch get/list、record get/list |
|---|---:|---|---:|---:|---:|---|
| shared | 0 | main | 89.454/112.126 | 134.296/160.765 | 76/32 | 69/2、4/1 |
| shared | 0 | fixed | 36.805/38.916 | 79.125/84.973 | 16/2 | 9/2、4/1 |
| shared | 0 | pre_reuse | 36.601/38.972 | 81.423/86.865 | 17/2 | 12/2、4/1 |
| shared | 0 | changed | 33.571/35.268 | 76.915/83.539 | 13/0 | 8/2、4/1 |
| shared | 1 | main | 200.324/209.765 | 261.499/274.258 | 76/32 | 69/2、4/1 |
| shared | 1 | fixed | 44.655/48.502 | 102.008/110.154 | 16/2 | 9/2、4/1 |
| shared | 1 | pre_reuse | 44.447/48.298 | 104.212/110.109 | 17/2 | 12/2、4/1 |
| shared | 1 | changed | 37.180/40.784 | 97.786/102.193 | 13/0 | 8/2、4/1 |
| distinct | 0 | main | 83.503/94.843 | 174.306/190.287 | 76/32 | 131/2、4/1 |
| distinct | 0 | fixed | 103.536/107.873 | 190.517/200.878 | 76/32 | 131/2、4/1 |
| distinct | 0 | pre_reuse | 89.575/108.634 | 185.469/214.210 | 77/32 | 165/2、4/1 |
| distinct | 0 | changed | 45.443/48.505 | 141.318/147.434 | 13/0 | 101/2、4/1 |
| distinct | 1 | main | 193.126/200.156 | 301.626/312.463 | 76/32 | 131/2、4/1 |
| distinct | 1 | fixed | 195.018/203.642 | 306.693/318.245 | 76/32 | 131/2、4/1 |
| distinct | 1 | pre_reuse | 193.390/202.738 | 319.487/338.618 | 77/32 | 165/2、4/1 |
| distinct | 1 | changed | 51.984/54.535 | 160.202/171.609 | 13/0 | 101/2、4/1 |

### 配对差值

先按记录的数组索引计算 A−B，再对 61 个差值求 nearest-rank p50/p95；正数表示 A 更慢。原始文件没有可独立核验的轮次 ID，配对关系依赖所记录的采样顺序。以下 24 组比较重用同一批样本，不是 24 个独立实验。

| 布局/延迟 ms | A−B | HTTP 差值 p50/p95 ms | evidence 差值 p50/p95 ms |
|---|---|---:|---:|
| shared/0 | fixed−main | -59.744/-37.500 | -53.084/-43.313 |
| shared/0 | pre_reuse−fixed | +2.019/+21.409 | -0.118/+10.743 |
| shared/0 | changed−pre_reuse | -5.440/+7.717 | -3.542/+4.913 |
| shared/0 | changed−main | -58.555/-41.517 | -56.305/-45.686 |
| shared/0 | changed−fixed | -2.591/+14.829 | -3.221/+6.242 |
| shared/0 | pre_reuse−main | -54.092/-36.732 | -53.320/-40.936 |
| shared/1 | fixed−main | -159.403/-126.011 | -155.064/-128.075 |
| shared/1 | pre_reuse−fixed | +1.867/+13.850 | -0.475/+4.622 |
| shared/1 | changed−pre_reuse | -7.533/+7.801 | -7.169/+2.064 |
| shared/1 | changed−main | -164.022/-130.604 | -163.007/-138.810 |
| shared/1 | changed−fixed | -4.225/+4.806 | -7.756/-2.530 |
| shared/1 | pre_reuse−main | -158.065/-122.802 | -156.830/-132.671 |
| distinct/0 | fixed−main | +13.661/+35.185 | +18.357/+30.992 |
| distinct/0 | pre_reuse−fixed | +10.835/+44.683 | -0.711/+25.393 |
| distinct/0 | changed−pre_reuse | -47.696/-27.838 | -47.010/-31.059 |
| distinct/0 | changed−main | -33.159/-7.310 | -38.505/-27.165 |
| distinct/0 | changed−fixed | -45.791/-19.546 | -56.196/-33.352 |
| distinct/0 | pre_reuse−main | +18.756/+47.347 | +9.951/+29.056 |
| distinct/1 | fixed−main | +5.782/+33.577 | +3.052/+23.400 |
| distinct/1 | pre_reuse−fixed | +16.699/+42.608 | -1.595/+18.280 |
| distinct/1 | changed−pre_reuse | -161.113/-123.952 | -142.235/-124.748 |
| distinct/1 | changed−main | -144.008/-89.917 | -141.195/-108.079 |
| distinct/1 | changed−fixed | -145.263/-116.770 | -143.407/-124.256 |
| distinct/1 | pre_reuse−main | +17.364/+59.390 | +0.005/+25.212 |

不能只报告获益：shared 布局的 changed−fixed 配对 HTTP p95 在 0/1 ms 分别回退 **+14.829/+4.806 ms**。这只是合成测量中的差值，不能外推为真实用户体验。

### 零任务和基准来源

最终 scope 文件没有零任务组。较早的四臂数据 SHA-256 为 `b4ba25c045921267e47f845f8ad88e5949b0e61800f1e9d6d0d1a1bebe654472`，Git blob SHA-1 为 `561e8874bc3b3bb6290cd62371003bc245bd2617`；零任务 shared 布局各臂 HTTP p50/p95 与交换数如下：

| 延迟 ms | main | fixed | pre_reuse | changed | 交换数 main/fixed/pre_reuse/changed |
|---:|---:|---:|---:|---:|---|
| 0 | 13.268/14.983 | 13.381/14.874 | 14.809/16.449 | 15.278/16.824 | 10/10/11/11 |
| 1 | 23.977/26.829 | 24.388/25.639 | 26.830/28.901 | 27.157/30.173 | 10/10/11/11 |

较早零任务组的 evidence p50/p95，单位 ms：

| 延迟 ms | main | fixed | pre_reuse | changed |
|---:|---:|---:|---:|---:|
| 0 | 4.209/4.581 | 4.316/4.538 | 4.253/4.505 | 4.350/4.698 |
| 1 | 7.494/9.585 | 7.560/8.014 | 7.481/7.968 | 7.558/9.559 |

较早零任务的其他配对差值 p50/p95，单位 ms：

| 延迟 ms | 比较 | HTTP | evidence |
|---:|---|---:|---:|
| 0 | changed−main | +1.850/+4.604 | +0.029/+1.145 |
| 0 | changed−pre_reuse | +0.192/+2.794 | +0.006/+1.181 |
| 1 | changed−main | +2.949/+7.073 | +0.083/+2.370 |
| 1 | changed−pre_reuse | +0.204/+4.145 | +0.033/+2.064 |

该较早实验的 changed−fixed 配对 HTTP p50/p95 为 **+2.095/+3.804 ms** 和 **+2.651/+6.752 ms**，应保留约 2 ms 的额外安全相关成本；不同臂还有其他源码差异，不能把全部差值归因于单一安全检查。此实验的 witness 内容不同于最终候选，**最终版本零任务成本未知**。

四臂中 `main` 的历史模块固定于 `840f739ac4602d9c16114d1f5c94d24413b755d0`，`fixed` 固定于 `28460f3e402ca5b8937a2c33bcaadac70f5a68fc`；`pre_reuse` 使用当前 progress 和先前 evidence 内容，`changed` 使用当前两模块。固定 `840f` 的这两个模块与 `1213` 对应 blob 相同，但 `main` 并非整个 `1213` 产品。`28460` 的 progress/evidence SHA-256 分别为 `278e10390e96e604fe6f5f1904f2d4d581e6f4fd0a9a1b1bb78ffd62950d94b7`、`17199ac97a852478a8aa7b297d48f0278286a9b92a0b952f63dc28b1613565fe`。先前 evidence fixture SHA-256 为 `9f7e494bbd926496af289268b315ec0c8b4a11abb71999b2a257f4efd1b20b16`；较早零任务实验对应 witness SHA-256 为 `9f65bb60ac5486b7a3d5d3d61bba139369669b2bed8a4787a5b606f6c906276b`，不同于最终候选。测量 fixture 和支持文件的候选 blob SHA-256 分别为：

| 源码/fixture | SHA-256 |
|---|---|
| `tests/storage/test_coordinator_progress_load_measurement.py` | `02581afbd0802cd080da70312a6535860f5826690fcd34a70a21f2c1e5acf114` |
| `tests/storage/test_coordinator_board_work_evidence.py` | `892f63e1a72f0d5eeb478969a8b352a7a4c4ace477783b483c2e399061f6d246` |
| `tests/storage/test_coordinator_segmented_allowance.py` | `8aa867f2a6fb914fdd655b68f2120b5bdb8b55fe99fe9515cd2f375bec3d57ad` |
| `tests/project_mod/test_coordinator_request_budget.py` | `a63e106a2ce4feb0cdab042ab2fe0d8b5cf4d6d677b2cc6759c2d578d5f7369e` |
| `tests/support/semantic_authorities.py` | `befe24ecaaa770e25ca89614a11767921b3652732bc336954d91f347803781f7` |
| `tests/conftest.py` | `befab0a8fe08e144682cc4b821a73c88fc00a2efe23c4bb22ae78bbece194c41` |
| 合成隔离 guard 源码 | `c52bc40f6ea3733c189b3edca264732c8a34953b7d0a87f0e6c71a2bf7db5096` |

## 3. 既有测试结果和未知项

本次摘要任务**没有重新运行**下列实验；“新跑”指此前独立审计中的运行，不指本次。历史机器摘要 SHA-256 为 `2e7983d4a44c5188aedbb6b90b7b8e1a7f5983a6f24e2ee74bb22b11d0ca4ecd`。

| 证据 | 结果/exit | 解释 |
|---|---|---|
| 历史最终 17 文件摘要 | 452 passed、3 skipped；记录 exit 0 | 是历史摘要声明；未见独立原始 stdout/exit 收据，不能说本次 452 项通过。 |
| 此前新收集 17 文件 | 455 selected、108 deselected；exit 0 | 数量与 452+3 一致，**仅收集**，不证明测试通过或历史选择器逐项相同。 |
| 此前新跑 witness 单元测试 | 19 passed；exit 0 | 合成单元测试通过，不等于完整存储或并发证明。 |
| 此前新跑候选合成入口检查 | 15/15；exit 0 | 所测路径与限制均为合成环境，不能代表线上。 |
| 此前新跑两版合成入口对照 | 两版各 5/5；exit 0 | 合成身份/端口和真实投影边界，不能代表线上。 |
| 此前 native 选择器 | 13 skipped、13 deselected；exit 0 | 不是 native 行为通过；没有 source-matched engine。 |
| 此前 PostgreSQL 选择器 | 3 skipped、6 deselected；exit 0 | 隔离环境未提供测试工具；不推断宿主环境。 |
| 历史扩展门摘要 | 502 passed、4 collection errors；记录 exit 1 | 扩展门失败，不是通过；记录归因为当时 guard 限制。 |
| 此前单文件 guard 重现 | 0 collected、1 collection error；exit 2 | 只重现一个收集边界，不是完整四错误扩展门重跑。 |

此前独立验证还有 guard 准备失败（exit 4）、依赖导入路径问题导致的 13 个 setup error（exit 1）及合成 harness 校验失败（exit 1）；修正后才得到上表结果。这些失败不能隐去或算作产品通过。**native、PostgreSQL、完整应用栈与所有并发行为仍未知。**

## 4. 范围和披露

此前独立审计使用清空环境、独立 scratch 和 Python 导入前 guard，但未建立 OS 网络命名空间；Python 层防护不能证明任意 native 代码或子进程被 OS 隔离，普通 Git 对仓库级元数据/配置的访问也不能作绝对排除。

范围偏差须保留：更早的作者报告曾无意包含无关历史日志摘录，本审没有重读或复制该摘录；此前独立审计一次过宽检索接触了非合成历史聚合使用指标；后续同步共享分支时，Git 处理并落地了其他审计既有的受跟踪日志 blob。审计模型没有打开或复述该等日志内容，是否含敏感数据未知。因此**不能声称先前审计满足严格的零真实使用数据/零无关日志 I/O**。本摘要不复制上述指标或日志内容；若要求严格证明零接触，需在不挂载真实状态、受 OS 级隔离的环境中重新审核。

## 5. 验收检查

1. **部分满足：**源码关系和实际模块可核对，所测身份/项目/tenant/witness 结果已归因；真实多租户身份、跨实体原子性及全部并发撤销安全仍未知。
2. **满足聚合复算与限定：**列出 16×61 单臂、全部 24 组配对 p50/p95、交换与点读次数，并保留较早零任务约 2 ms 成本和回退；不外推线上。
3. **未完全满足：**历史摘要、真实新跑 exit、skip 和 collection error 已区分；完整 17 文件重跑、native、PG、全栈以及严格零数据/日志 I/O 的证明缺失。
4. **交付范围：**本次只新增脱敏 Markdown 摘要；不提交可执行探针、复现序列、用户私有数据或候选产品代码。最终 Git 变更和文件 SHA 应另行核验。
