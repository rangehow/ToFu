# 独立审计：性能与重新授权反例

本目录是手工运行的合成审计，不在默认测试收集路径，不包含产品修改。`benchmark.cjs`、`reauthorization.cjs` 只从 Git 对象提取固定 `frontend/src` 到 `$TMPDIR`，使用现有离线 `esbuild`、`jsdom`，从仓库根目录运行：

```sh
AUDIT_SAMPLES=20 fnm exec --using 22.23.5 -- node audit/independent-owner-performance/benchmark.cjs > result.json
fnm exec --using 22.23.5 -- node audit/independent-owner-performance/reauthorization.cjs > reauthorization-result.json
fnm exec --using 22.23.5 -- node audit/independent-owner-performance/drawer-lifecycle.cjs > drawer-lifecycle-result.json
```

第二条在候选版的两个反例仍存在时**预期退出 1**；不能把它改成预期通过。`reauthorization.json` 是首次反例；`reauthorization-verified.json` 仅改进了 fake transport 在 abort 后不再伪记 200、并把观察时请求状态原样快照，两次失败均保留。`pilot-2.json` 的报告未读覆盖摘要，故只是早期实验；`pilot-3.json` 使用正式指标定义；`pilot.json` 是第一次 runner 启动失败时的空 stdout，不是产品测试。初次正式结果 `samples.json` 使用 Node v22.6.0（低于仓库声明最低版本）；随后离线以本机已安装的 Node v22.23.5 重跑，正式受支持版本结果是 `samples-node22.23.json`，所有旧样本均保留。抽屉反例受支持版本重跑为 `reauthorization-node22.23.json`，其 exit=1 原样保留。空 `.stderr` 表示相应运行无标准错误输出。

## 源身份与边界

- 原始对照 main：`b60c9dbdebfa7ad174dd14752caec10a8103411d`，tree `f06598ff61c317a3b543dbd0a4b7ab99b67a034e`。
- 固定候选：`a6ff46ec93155332991e34e5b3e4d06c5345900e`，tree `d22aa873eb1fc051244f4a0001e31b28af59f0bd`，父提交即上面的 main。
- 审计期间 main 推进到 `b6c79b251a3119c7ae5ae01c859de2f55efc23b4`，从 b60c 到它的 `frontend/src` 差异为空；基准没有悄悄变更对照版本。最新 main 可能继续前进，交付时需重新核对。
- `source-identities.tsv` 包含两固定提交全部 21 条变动路径存在版本的完整 Git blob SHA-1 与内容 SHA-256；新文件无旧版行。
- 测试用 synthetic `/fixture-project` 字符串，不读取真实项目、存储、日志或用户数据；fake HTTP 无监听端口。JS 层替换 `fetch` 并禁止 Node 的常用网络入口，但没有全进程 OS 网络/IPC sandbox 证明，不能声称这一点。未启动真实浏览器、安装器或服务。`jsdom` 不证明布局、真实键盘/辅助技术、性能或服务端权限行为。

## 正式性能结果（仅合成）

同一进程中两版 AB/BA 交替；每场景每版 2 个预热和 20 个统计样本，所有 80 个统计样本完成、3 个 fake HTTP 请求；完整每次请求及相对时序在 `samples-node22.23.json`。Node v22.23.5、jsdom 25.0.1、esbuild 0.28.1。量化方法为 nearest-rank `ceil(p*N)`。

T0 为调用真实 retained `presence.js` 之前；渲染 owner、same-task join、endpoint facade 与 transport 均为对应固定树，只有 HTTP 与邻近宿主和合成数据是 fixture。`work` 是 DOM 摘要实际变为 `coordinatorProgress.sidebar.active`，**不是**绑定按钮或 `common.loading`。`final` 是 sidebar 真实 refresh promise 成功结束、报告响应到达、工作摘要可见；已读报告不覆盖摘要。数值为毫秒：

| fixture | 版本 | n | work p50 / p95 | final p50 / p95 | 完成 | HTTP p50 / p95 |
|---|---|---:|---:|---:|---:|---:|
| 报告延迟 80 ms | main | 20 | 84.509 / 87.123 | 84.617 / 87.246 | 20/20 | 3 / 3 |
| 报告延迟 80 ms | candidate | 20 | 10.375 / 20.321 | 84.918 / 85.739 | 20/20 | 3 / 3 |
| 报告延迟 25 ms | main | 20 | 27.034 / 28.214 | 27.085 / 28.263 | 20/20 | 3 / 3 |
| 报告延迟 25 ms | candidate | 20 | 9.355 / 12.741 | 27.278 / 28.002 | 20/20 | 3 / 3 |

这说明此 fixture 的候选工作摘要更早，并不证明最终加载更快，更不证明生产 SLA；全部合成定时、渲染实现、网络情况都不代表线上。

## 401/403 后换 Coordinator 的合成反例

每个状态均用真实 drawer、join、API facade 和 transport：初次 `board=200` + `binding(A,rev1)=200`，旧工作行可见；刷新时 `binding=401` 或 `403`。候选把旧行所在根子节点设为 hidden/inert，焦点落 retry，旧节点仍在 DOM。随后 retry 返回 `binding(B,rev2)=200`，新 `board` 请求保持 pending；候选恢复旧子节点并用尚未更新的 board 重绘，旧 A 工作行变为可见，合成点击调用真实旧 worker 导航 handler。`reauthorization-verified.json` 和受支持 Node 重跑 `reauthorization-node22.23.json` 的 `events[2].callsAtThisMoment` 固定了新 board 仍无响应、binding 已 200；两个防串检查均为 false，进程退出 1。

`drawer-lifecycle-both-denials-node22.23.json` 是另一组真实 drawer + facade/transport 的对照：binding 先 500、board 忽略 abort 而挂住时，candidate 在旧 board 释放前即展示 retry，旧版未能；候选 retry 后晚到旧 board 不覆盖当前 DOM。草稿从 A/rev1 出发，binding 401、403 两种均被 candidate 结构性 hidden/inert，焦点转 retry；同一 owner 授权恢复保留同节点与草稿。随后更换 B/rev2 时旧草稿控件 inert、显示保留提示，合成提交未触发 grant；关闭并以 B 重新打开后是新的空输入框。旧版在 401/403 时未隐藏草稿。脚本对候选这些检查全通过；此处仅检查 jsdom 的结构性 inert 和 programmatic submit 的 JS revision guard，不证明真实浏览器的 inert 或后端权限。旧版失败记录保留在同一 JSON；较早仅 403 的记录也保留。

这是 Coordinator conversation ID/revision 的合成变更，**没有**真实认证 principal、后端授权及真实浏览器证据，也不能据此断言线上越权或项目级 board 历史一定不可授权。它证明的是：候选在新 owner 工作证据尚未返回时，把先前缓存的工作当作当前内容重新呈现并允许导航。这与请求的 owner/generation 隔离验收未通过。候选相关逻辑为 `frontend/src/features/project-coordination.ts:100-115,310-323,327-331`（相对于固定 candidate 行号）。建议由实现方审视在 binding 身份变更时清空或隔离旧快照，且在授权恢复/新快照未取得前保持不可交互；此处不修改产品。
