# 独立请求 owner 审计（离线、固定 Git tree）

## 范围和固定对象

本审计只针对 project-coordination 的 same-task 共享读请求，不声称覆盖所有前端请求。候选提交 `a6ff46ec93155332991e34e5b3e4d06c5345900e`，tree `d22aa873eb1fc051244f4a0001e31b28af59f0bd`；旧版提交 `b60c9dbdebfa7ad174dd14752caec10a8103411d`，tree `f06598ff61c317a3b543dbd0a4b7ab99b67a034e`。

| 源码路径 | candidate blob | legacy blob |
|---|---|---|
| `frontend/src/features/project-coordination-read-join.ts` | `9c2ab0b09db8d68b7b578c03fcb8e13859197441` | `aa433988641e45a1f8adc40364dd44ad662e208a` |
| `frontend/src/runtime/sections/presence.js` | `7f401e94d66d4dbb796cd3d07e33743f56eba904` | `a833740bad1927c52c2b3b85f930b64281d02cd3` |
| `frontend/src/features/project-coordination-surface.ts` | `459b1fc0d140e3aa13031ec2a67753bab4256f0f` | `c49a42840ff2a4d179aada8688c9091169d4167d` |
| `frontend/src/runtime/sections/push.js` | `04d9aaf3e237799141fd6c24ee653d3a74817c66` | 同左 |
| `frontend/src/api/endpoint-registry/project.ts` | `7b9ac7ec474093727cf81dddf6e6700008e12e5c` | 同左 |
| `frontend/src/api/endpoint-registry/ports.ts` | `02790f20b1498b71ac02b538d56750afb22326de` | 同左 |
| `frontend/src/api/transport.ts` | `3734bdb999ea24d7de887281838f3e18e6a64693` | 同左 |
| `frontend/src/api/errors.ts` | `a672ef664120a6fcb07a624fd1930b0702fea14c` | 同左 |

`audit.cjs` 先 `git ls-tree` 固定提交，再按 blob ID `git cat-file blob` 在内存中给 esbuild 提供全部产品模块；相对产品导入只允许 `frontend/src` 内 Git 对象，拒绝其他导入，不从工作区加载产品源码。产物完全在内存中。输出 `SOURCE` 中列出所有加载/解析到的产品路径及 blob（其中 CSS 被关闭、`?url` 只解析资源地址，详见边界）。`presence.js` 和 `push.js` 的 ID 独立打印。禁止 Git lazy fetch 和交互提示。

## 最终运行原始结果

- `raw-010-candidate.txt`：退出码 **1**；20 条，**17 PASS、3 FAIL**。SHA-256 `5c56b64dd6b7b08c20c8d7930be3398e3a3d638f93a647fe5d104bda54e0c8dc`。
- `raw-011-legacy.txt`：退出码 **1**；20 条，**10 PASS、10 FAIL**。SHA-256 `85187944ef863a67d94d5235c9c030e440bcbccfc8472800dab96ebae57aa30a`。
- 上述原始运行所用测试脚本 SHA-256 `ea7a2bdae630a3ec1adc5ee0720ad81961eca7d9c714a59739030279f7371236`；后来追加了一项独立尾随校验（未改动原断言），目前脚本 SHA-256 `00ab7a1d930c06a8ec113f2342aec8b78d576c2bf593b2fec5db369985a87342`。
- `raw-001` 是最初构建失败：测试 loader 当时不支持 Vite 的 `?url`。修正测试 loader 后保留原输出；`raw-002` 到 `raw-009` 为逐步扩充测试的完整原始输出，不可把旧版本测试总数当作最终总数。

结果是同一组不因版本更改的断言；没有将旧版或候选的失败标记为通过。真正的行为观察见原输出中 `OBS`，堆栈和 `SUMMARY` 均保留。

## 关键观察

1. **预取消**：首个 signal 调用前已 abort，candidate 的真实 transport `fetch` 调用计数为 0；legacy 为 1，随后 abort。同一 task 里接着来一个活调用者，candidate 共 1 次、legacy 共 2 次，两个版本的活调用者均得到合成 200 结果。活请求已有一个消费者时，预取消的第二消费者都不会取消它。
2. **双消费者、清理和边界**：同一个 key、同一同步调用序列共享 1 次 `fetch`；分别取消首者或次者，都只使该调用者 reject，另一者保留 200 并在完成后移除 signal listener。两个都离开时底层 signal abort 一次，同 task 新消费者开始新请求；等待一次 microtask 后，即使旧 HTTP 仍 pending，相同 key 也会开始新请求。不同 project/endpoint 不合并。两版本在这些测试相同。
3. **状态码与 DOM**：共享真实 transport 对 401/403 向两个消费者返回同一 `ApiError`，status 和 `unauthorized`/`forbidden` 保留，listener 清理正常。真实 `presence.js` + 两个真实 surface + 真正的 endpoint/transport 均由 Git blob 加载；模拟 `fetch` 返回成功后再返回 401/403：candidate 移除 sidebar 旧可点击导航、显示错误，并在 coordinator 当前画布移除 board；legacy 仍保留可点击旧导航和 board。单个 surface 先 destroy 时另一个仍成功渲染且未取消共享请求；pagehide 后两个 surface 退订且 3 条基础请求各收到一次 abort。
4. **常见重连时序**：先让初始请求经过 microtask，再发一次 reconnect；candidate 发出的初始 3 条被 abort、另发 3 条。即使故意让 fake HTTP 忽略 abort 并在新的 200 后回旧 200，也不覆盖新 DOM；legacy 当时只停留在原来的 3 条等待中，旧结果可先显示，之后才排队再读。
5. **候选剩余失败 — 重复重连**：在一个恢复 HTTP 未完成期间，以两个独立 event-loop task 触发两次 reconnect，candidate 初始 3 条被取消、恢复 3 条，恢复结果返回后又多发 6 条，总计 12 次 `fetch`，不是断言期望的 6 次。`raw-010` 的 `OBS dom-duplicate-reconnect` 和 `OBS real-push-duplicate-reconnect` 均记录这一结果；后者执行真实 `push.js` 的 `onopen`/监听器循环，只用内存 Fake WebSocket 模拟开闭，避免依赖真实网络。两条 FAIL 是同一现象的两个验证路径。候选 surface 的 `invalidate`（约 209–218 行）在 recovering flight 仍将 `pending` 置 true，`finally`（约 592–596 行）随后再次 refresh；两 surface 的后续读取跨 microtask 未合并。不能仅从此推断真实部署发生频率。
6. **候选剩余失败 — 同 task 的同步重连边界**：在 mount 发出 3 条初始请求后、join owner 的 microtask 淘汰前，同步调用两个真实 surface 的 reconnect 回调，candidate 没有 abort 原 3 条且没有开始 3 条新请求；原 200 返回后旧的 `synthetic-leader` 出现在 sidebar（`OBS dom-reconnect-same-task`）。测试直接注入这个顺序：真实浏览器/真实 push 生命周期是否会以此精确顺序发生为 **unknown**，不把它描述为已观测的线上触发。机制上单个 surface 离开时另一消费者还持有旧 entry；第一个恢复读取立即又可加入该 entry。

这些请求数是**实际产品 transport 到被替换 `fetch` 的调用次数**，不是估计端点调用次数；由于禁止网络，它们不是 TCP 发送数，也不能证明服务器收到多少请求。初始 3 条分别是 `/coordination`、`/progress`、`/reports`；打开 coordinator canvas 时还会产生 worker-model 和 deliverables 请求，详见原始数据，不应将 3 条泛化为整个 UI 的请求总数。

## 受支持 Node 与尾随校验复核

本地已有 Node v22.23.5（无下载），按原版脚本复跑：`raw-012-node22.23-candidate.txt` 仍为 17 PASS / 3 FAIL，`raw-013-node22.23-legacy.txt` 仍为 10 PASS / 10 FAIL；这两个输出的 SHA-256 恰与旧版原输出相同。原断言一个不删。然后追加新的独立测试并生成 `raw-014-node22.23-trailing-candidate.txt`：17 PASS / 4 FAIL。第二次 reconnect 后，让恢复批次返回旧 A、尾随批次返回新 B，真实 sidebar 最终显示 B，因此不能为省请求而丢弃第二次 reconnect；但观察到两个 surface 各自发出三条尾随 fetch，共 6 条，未合并。测试设定的“一次共享尾随批次 3 条”是合成效率目标；原本“恰好 6 条总请求”断言在允许必要尾随校验时过严。合成中观察到 12 条是事实，不因此宣称每个真实额外请求均不必要或量化线上影响。

## 复现

前提：本地已有上述两个 Git 对象、Node、`esbuild`、`jsdom`，无需也不允许运行安装器。实际环境为 Node `v22.6.0`、esbuild `0.28.1`、jsdom `25.0.1`；仓库 package.json 声明的 Node 版本范围从 22.12 起，本次 Node 低于其声明范围，结果只代表实际执行环境。

从仓库根目录，逐条运行：

```sh
fnm exec --using 22.23.5 -- node audit/independent-owner-request/audit.cjs candidate
fnm exec --using 22.23.5 -- node audit/independent-owner-request/audit.cjs legacy
```

每条都应输出包括 `SOURCE`、`ADAPTER`、`PUSH`、`OBS`、`PASS`/`FAIL`、`SUMMARY` 的未压缩结果并返回非零；当前脚本比原 20 项多一项独立尾随校验。可以重定向到新的文件名；不要覆盖已有的 raw 输出。退出码 1 在此表示至少一条断言失败，不是预设的成功。

## 方法边界

- 使用 jsdom 内存 DOM、内存 localStorage、合成路径和响应；没有真实浏览器、服务器、网络、用户数据或安装器。Fake WebSocket 从未打开网络连接。
- 大多数组件测试使用合成 push 回调；另有独立测试加载 Git 版真实 push.js，用 Fake WebSocket 驱动真实监听器循环。Router/Watchdog 和非本研究范围的 conversation-groups 由简易桩替代，CSS 停用，未加载语言包（UI 标签回退为 i18n key）；无法验证视觉布局、真实本地化文案、浏览器调度或服务器授权。
- 响应语义由真实 project endpoints、endpoint ports、transport、errors 解码；所有 HTTP 响应都是 synthetic `Response`，不验证后端实现。
- 本研究不验证所有可能的身份 key、所有请求生命周期/错误种类，或真实 deployment 到达上述边界的概率；这些是 unknown，不是通过。
