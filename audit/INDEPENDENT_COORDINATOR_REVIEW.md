# 独立项目负责人审计：不建议合并固定候选

## 结论和证据范围

固定候选 `a6ff46ec93155332991e34e5b3e4d06c5345900e` 解决了多个可复现的加载/重连问题，但**本审计不建议按当前状态合并**：合成环境仍复现 report 401/403 后旧内容残留、管理抽屉新 Coordinator 读取期间旧工作重新显示、以及 Studio 503 被表示为空数据等反例。这里的 owner 变更是合成的 **Coordinator conversation ID / binding revision**，不是已验证的真实登录主体切换；没有声称线上越权或真实事故。真实 principal/服务端鉴权/屏幕阅读器和浏览器行为均为 **unknown**。

任务开始时 main 为 `b60c9dbdebfa7ad174dd14752caec10a8103411d`，tree `f06598ff61c317a3b543dbd0a4b7ab99b67a034e`；候选 tree `d22aa873eb1fc051244f4a0001e31b28af59f0bd`，唯一父提交即该 main。审计期间 main 进至 `b0705c0c7454d66d21f6955fe5e89fc2e0cb030a`；`git diff --name-only b60c9db... b0705c0... -- frontend/src` 为空。因此原对照固定，不把并发的非前端变动算作候选差异。交付后 main 仍可能继续移动。全部 21 条变更路径、两树相应 Git blob 和内容 SHA-256 见 `independent-owner-performance/source-identities.tsv`；各 harness 的动态依赖 blob 另见其原始日志/manifest。

## 逐项验收

| 检查 | 结果 | 证据及不足 |
|---|---|---|
| 1. 固定 candidate / 旧 main，以真实 owner 和 fake HTTP 重现加载、错误遮挡 | **PASS，发现残缺修复** | `independent-owner-sidebar/sidebar-*-node22-final.log`、`independent-owner-performance/drawer-lifecycle-both-denials-node22.23.json`、`independent-owner-studio/runs/run.NVJiyirD/`。旧版 sidebar 在 binding + progress ready 而 report pending 时仍 loading；candidate 摘要先显示。旧版 drawer 的 binding 500 被 pending board 遮挡，candidate 先显示 retry。旧版 Studio first snapshot 卡住后 reconnect 不发替换读；candidate 此样本恢复。 |
| 2. project/owner/权限/草稿/旧响应/reconnect/abort 不串 | **FAIL；部分 PASS，真实 principal 为 unknown** | 下表逐项列出。report 自身 401/403 的旧内容、换 Coordinator 后 pending 的旧工作仍有可复现反例；不等同后端已发生跨用户泄露。 |
| 3. 可重算同机 p50/p95、最终内容和请求数 | **PASS，仅合成** | 受支持 Node 22.23.5，同方案每版本每场景 20 样本，完整原始 `independent-owner-performance/samples-node22.23.json`；Node 22.6.0 较早原始数据亦保留。摘要可见与 refresh 真完成分开计算。 |
| 4. 不启动浏览器/网络或读用户数据；独立测试报告 checkpoint | **PASS（工具级与行为记录）；OS 全进程隔离 unknown** | 固定 Git tree、jsdom、fake fetch/WS 和 synthetic fixtures；无安装、浏览器、真实服务或用户数据。`fetch` 替代和若干 Node 网络入口 guard **不等于**全进程 OS 网络/IPC 隔离证明。只交付 `audit/` 测试与报告；无法核验真实屏幕阅读器/线上性能。 |

## 场景细项

| 行为 | 结果 | 已观测事实与边界 |
|---|---|---|
| binding + progress ready、report pending | **PASS（候选），旧版 FAIL** | 候选可见真实工作摘要、可 Enter；旧版仍显示 loading。report 完成后候选焦点恢复，但即使内容相同行节点被替换：严格身份断言 **FAIL**，不能据此称键盘故障。普通完成态同值 push 的行和焦点则保留。 |
| binding 先 500，work 挂住 | **PASS（候选 drawer 与 sidebar）** | drawer 候选先显示 retry，旧版需等被故意保持的旧 board；retry 后迟到旧结果不覆盖。sidebar 两版均已能显示错误；不得把 sidebar 的旧版结果误说成 drawer 旧版结果。 |
| report 500 | **PASS（所测侧栏）** | 候选在报告失败后保留可用绑定并显示 warning；旧版静默。其他组合另计。 |
| binding 401/403：旧工作和草稿 | **PASS（候选所测 drawer、sidebar、canvas）** | 候选 drawer 旧子树结构性 hidden/inert，焦点 retry；sidebar 移除旧导航；canvas 清旧 board。真实浏览器 inert、无障碍树和后端授权 **unknown**。旧版相应合成测试保留旧内容/导航。 |
| report 自身 401/403 | **FAIL** | sidebar 的 binding 成功而 progress 挂起时，已拒绝的旧 report 标题仍可见且暂无线索；候选待 progress 完成后可清除并告警。Studio 的 report slot 变为 error，但旧报告标题与正文仍在 brief、文档仍在 office；两版均失败。合成 401/403 触发是否代表真实 principal 访问撤销为 unknown。 |
| 同 owner 重新授权、换 Coordinator、草稿及关闭重开 | **草稿 PASS；旧工作 FAIL** | 合成 A/rev1 草稿在 401/403 下隐藏，同 A 恢复原节点和内容；换 B/rev2 后旧表单 inert、合成 submit 未调用 grant，重开 B 为空。独立反例：若新 board 尚 pending，候选在 B binding=200 后重新显示并允许导航先前缓存的 A 工作。`/project/board` 是项目级：不以此单独断言旧历史一定不可被新主体授权访问。未测试真实 principal 或浏览器提交。 |
| 同 ID/revision 的跨 project 数据与旧 generation | **PASS（所测侧栏）** | candidate 拒绝跨项目 progress/report；快速 project、conversation 切换及故意忽略 abort 的迟到响应未覆盖新 DOM。范围以测试为限。 |
| 预 abort 与双消费者 | **PASS** | candidate 预 abort 的首调用发起 0 次 fake fetch；双消费者同 task 共享，单方取消不取消另一方、末方离开底层 abort，401/403 传播、监听器清理均有记录。 |
| 身份桥与同任务 reconnect | **FAIL / 可达性 unknown** | 侧栏已显示绑定、report 未完成时 `isCoordinatorConversation` 仍 false；report 完成对照变 true，发送路径未动态测试。同一个 task 在 join 淘汰 microtask 前同步注入 reconnect，可重用旧 flight；真实浏览器该精确时序可达性 unknown。 |
| 重复 reconnect 和请求量 | **观察到性能风险，不把 6 当绝对正确** | 真实 retained + 双 surface、真实 push.js + fake WebSocket 测试：初始 3 次被 abort，恢复 3 次，随后两个 surface 又分别发各 3 次尾随读，合计 12 次 fake fetch。补充测试第二次 reconnect 后尾随返回新 B，最终正确显示 B；不能以减少请求为由丢弃这一必要校验。3 条合并尾随请求是合成效率目标，不证明真实环境每条额外请求都不必要。原要求恰好 6 的失败断言仍完整保留，但其前提可能过严。 |
| Studio reconnect/旧 seq/Stop/cleanup | **PASS（候选所测）** | 首 snapshot pending 后 reconnect、重复与乱序 seq、旧 generation、journal 关闭/重开、cancel/Stop、焦点和相同 warning 的节点身份均通过；允许至多一次尾随 snapshot。真实浏览器/全部竞态 unknown。 |
| 正常空数据 vs 真错误 | **FAIL（Studio），PASS（所测侧栏）** | Studio folders/router/watchdog 全部 fake 503，展示与成功空团队同一 `world.empty/no-teams`；两版均失败。侧栏空 board 与 progress 错误在所测情形可区分。 |

完整侧栏 26 断言 candidate 19 PASS / 7 FAIL；其中两项是保留的错误测试假设，随后有独立纠正测试，不视作产品反例。Studio candidate 15 PASS / 3 FAIL、旧版 8 / 10；各失败后未运行到的后续检查为 unknown。请求编排最初 20 项 candidate 17 / 3、旧版 10 / 10；保留三项原失败后新增尾随测试，candidate 17 / 4。详见三个子报告和完整原始输出，不将错误测试假设或有争议的效率目标伪装为已证实的产品故障。

## 性能：合成而非线上

Node v22.23.5、jsdom 25.0.1、esbuild 0.28.1；各场景每版预热 2 次、统计 20 次，AB/BA 交替，最近秩 p50/p95。T0 在真实 retained presence 调用之前；work 是真实侧栏工作摘要出现，final 是 sidebar 真实 refresh promise 成功结束、report 响应到达且摘要可见。不是 loading shell，也不是线上渲染时间。

| report fixture 延迟 | 版本 | work p50/p95 ms | final p50/p95 ms | 完成 / 样本 | 每样本 fake fetch |
|---|---|---:|---:|---:|---:|
| 80 ms | 旧 | 84.509 / 87.123 | 84.617 / 87.246 | 20/20 | 3 |
| 80 ms | 候选 | 10.375 / 20.321 | 84.918 / 85.739 | 20/20 | 3 |
| 25 ms | 旧 | 27.034 / 28.214 | 27.085 / 28.263 | 20/20 | 3 |
| 25 ms | 候选 | 9.355 / 12.741 | 27.278 / 28.002 | 20/20 | 3 |

候选在此场景更早展示摘要，但最终完成没有相应加速；三个请求是该精简 fixture 的调用，不代表完整应用请求总数。原始每样本、请求与全部时序见 `samples-node22.23.json`，方法及旧 Node 数据见其 README。

## 执行与交付

所有测试均在仓库根显式运行，不进入默认 `vitest` 或 pytest 收集：

```sh
fnm exec --using 22.23.5 -- node audit/independent-owner-sidebar/sidebar-audit.cjs candidate
fnm exec --using 22.23.5 -- node audit/independent-owner-request/audit.cjs candidate
fnm exec --using 22.23.5 -- bash audit/independent-owner-studio/run.sh
fnm exec --using 22.23.5 -- node audit/independent-owner-performance/reauthorization.cjs
fnm exec --using 22.23.5 -- node audit/independent-owner-performance/drawer-lifecycle.cjs
AUDIT_SAMPLES=20 fnm exec --using 22.23.5 -- node audit/independent-owner-performance/benchmark.cjs
```

前四项含保留的反例，当前退出 1；drawer lifecycle 与 benchmark 的候选检查退出 0。请将新输出写入新文件，不要覆盖原始日志。`run.sh` 仅在 `$TMPDIR` 建立其独占 Git 快照并在退出时清除该副本；不清除测试或结果。测试不改产品源码。对真实 principal、后端权限语义、屏幕阅读器、GPU/canvas、线上网络与性能没有证据，不能从本审计推导通过。
