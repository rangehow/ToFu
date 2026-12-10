# TofuDB 规模化项目（DB-4 / DB-5 / LAT-1）

立项（2026-12-10）。本文件是三条未完成车道的活权威：每条只有在验收门禁全绿后才从本文件移出，落点写回所属权威文档（[原生存储](STORAGE_TOFUDB.md)、[在线 GC](TOFUDB_ONLINE_GC.md)、[性能章程](STORAGE_PERFORMANCE_CHARTER.md)）。已完成的加固（R5 carried mark、lever-2 recovery witness、group-commit barrier 队列、运行时压力/预算感知）不在本项目范围，见 [恢复归因](TOFUDB_RECOVERY_ATTRIBUTION.md) 与 [STORAGE_TOFUDB](STORAGE_TOFUDB.md#runtime-self-management-and-bounded-reopen)。

共同约束（根 `AGENTS.md` 五原则）：不引入调参旋钮；可见性跟随确认，禁止以最终一致性换吞吐；on-disk 格式变更先登记 store feature 并给出降级程序；每一步先写可执行规格，测量纪律遵循章程（同机 A/B/B/A、保留负例、不换弱基线）。

## DB-4：历史退役跟上 WAL 产速

**Problem（实测）。** 保留策略是 64 段（精简模式 16），但生产店曾积压 258,231 段，2026-11-11 的调度修复后仍以远低于产速的速度退役（47 分钟退 32 段，同期 WAL 新增约 460 段/10 分钟，全量见 [STORAGE_TOFUDB](STORAGE_TOFUDB.md)「History retirement keeps pace」）。每片退役包含：校验全部来源 → 把切片 carried 块提升写入 payload segment → 重写整份分页 manifest（积压时约 37MB）→ 双根发布。切片成本随积压线性，补救速度被 manifest 重写封顶；积压反过来拖慢每次 mark 与每次备份（R5 已解 mark 解码一侧，见 [TOFUDB_ONLINE_GC](TOFUDB_ONLINE_GC.md)）。

**Goal。** 持续写入下可退役历史收敛回策略界；单片成本为 O(切片 + 受影响 manifest 路径），不随总段数增长；前台尾延迟在噪声内不变。

**路线候选（按序实验，各自先规格后测量）。**

1. **增量 manifest 发布**：前缘修剪切片只重写通向首叶的路径页，未变叶/内页按 BlockId 原样复用（内容寻址使复用零拷贝），替代整表重编码+重发。读者格式不变的优先；若叶切分策略需变更，按格式边界程序走（feature 登记 + 降级转换，参照 routing root v2 先例）。
2. **切片按字节而非段数定义**：切片大小从既有 segment 字节界推导（目标约一个 payload segment），避免 8 段小切片的固定发布成本占比过高；先测发布成本占比再定，不设可调参数。
3. **退役吞吐规格**：新增回放工作负载规格——固定 WAL 产速下断言可退役水位向策略界收敛、收敛时间与积压线性；与既有三条星vation 规格并存。

**否决项。** 更大切片（延长 CONTROL lane 占用，已否决）；退役间隔/速率旋钮（原则 5）；更多 `try_lock`（已否决）。

**验收门禁。** 回放工作负载收敛达标；前台 P99 无回归（同机 A/B/B/A）；rotation/pruning 故障矩阵全绿；`make test-storage-recovery` 通过。全部满足才移出本文件。

## DB-5：每块写入一次到最终住所

**Problem（实测，章程「Application write amplification」）。** 后台把每个 WAL 字节再重写约五次（rotation 8.0、pack 6.6、GC 5.1、maintenance 2.0 MB/Turn；overlay 5.0 MB/Turn + 42 次 merge fsync）。1000 会话夹具三方足迹：native 113MB / SQL 59MB / 原生 SQLite 20MB。结构性重复包括：carried 块经 WAL→历史段→提升 segment 的多代搬运；后台 pack 与前台 spill 的 loose 中间态；overlay merge 的 COW 页物化重写。

**Goal。** 每字节只产生一次「最终住所」写入（历史段、payload segment 或已验证的 loose 文件，三者择一并在发布点确立）；GC 退化为退役的副产品。分量目标：rotation+pack+GC 后台总量 ≤1 代额外搬运（按章程逐写点归因表复测）。

**路线候选（按实测份额排序逐个实验）。**

1. **路由即住所**：carried 块已可经持久 routing 从历史段读出且 GC mark 已理解历史驻留块——评估退役时不再把 carried 字节提升重写进 payload segment，让历史段本身成为最终住所，GC 只在段退役时回收。先证：省略提升后恢复/备份/GC 三条链的等价性规格（既有 batched-mark 等价套件扩展）。
2. **spill 直达 segment**：前台大载荷 spill 目前写 loose 文件，之后再被 pack 进 segment——评估在 spill 发布点直接写 segment（保留单次 sync+rename 不变式不变）。
3. **overlay merge 直达**：merge 发布时把物化页写进 segment 目录的最终住所，消除 loose 中间写与二次 fsync。

**连带项（各自独立验收，不搭车）。** 文本帧 coalescer 的 held 项（章程）须等 DB-5 的「引擎只发布已确认提交」判据（0/3 观测丢失）满足后才落地；model continuation 的 append-only 段化由 DB-5 引擎半边与 WRITE-AMP 的 SQL/生产者半边分工；task-result 逐轮段化涉及双 authority 契约变更，另行立项决定。

**否决项。** 压缩/截断重复载荷冒充结构修复；放宽确认语义；为保留 RAM 副本而延迟写（RAM 副本曾被实验否决）。

**验收门禁。** 章程逐写点归因表复测达分量目标；1000 会话夹具足迹向 SQL 侧靠拢（给出同夹具三方数）；SIGKILL 单元格零丢确认；全部故障矩阵（commit fault、lost-sync、torn-write）通过。

## LAT-1：1000 会话尾延迟门禁

**Problem（实测，章程 2026-09-30）。** 容量验收 FAILED：流式 P99 约 11s（预算 1s）、admission 约 5s（预算 5s）、settlement 约 11s（预算 5s）；98% 的采样 dispatch 是已识别等待（FIFO admission 与 rotation parking）。此后 snapshot 读通道、WAL barrier 写缓冲、overlay drain 独立线程、lever-2 见证均已落地，但固定到达率的 1000 会话门禁从未在现构建上按生产形态重跑——先重基线，后谈优化。

**Goal。** 三门禁（submission→running ≤5s、streaming ≤1s、settlement ≤5s，P99）在声明卷类别上全绿，或经记录在案的预算重定决策显式改判（禁止静默放宽）。

**路线。**

1. **重基线**：现构建重跑固定到达率夹具（1000 会话、4×8KiB、strict、30s RPC 截止），前后双构建身份校验，原始报告与负例全保留。
2. **缩短 rotation fence**：最终栅栏等待全部 staged payload 排空——DB-4 增量发布与 DB-5 路线 1 落地后复测栅栏时长占比。
3. **writer-persona 读放大**：`blob_reader` 每次打开构建全历史 witness 快照（O(总历史）克隆）——流式逆向 witness 搜索（新段优先、早退、无克隆）候选；注意 replica 路径已返回 None，须保持两通道语义差显式。
4. **点读边界**：native P99 约 80µs vs 原生 SQLite 10µs，其中语义/JSON/worker 边界占比未做函数级分解——先分解再优化，禁止猜测性微优化。

**验收门禁。** 章程三门禁全绿（或预算重定决策文件落点）；exact readback + SIGKILL 恢复全过；RSS 与峰值同报；失败腿与中间构建全保留在证据包。

## 排序与依赖

1. LAT-1.1 重基线（最便宜，校准其余两车道优先级）→
2. DB-4 路线 1（增量 manifest，范围最封闭）→
3. DB-5 路线 1 实验（路由即住所，消掉一代整搬运）→
4. DB-5 路线 2/3 按复测份额排队；held coalescer 项在 DB-5 确认判据满足后插入 →
5. LAT-1.2/3 收尾复跑，门禁结论落回章程。

每条车道完成时：从本文件删除该节，在所属权威文档写入 Problem/Decision/Alternatives 与验证入口（根原则 2），章程对应行翻为 done 并附证据指针。
