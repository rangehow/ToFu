# 独立侧栏审计（仅本分工）

## 固定版本与可复现性

- 候选 `a6ff46ec93155332991e34e5b3e4d06c5345900e`；`b60c9db` 完整为 `b60c9dbdebfa7ad174dd14752caec10a8103411d`，也是候选唯一父提交。测试从 `git archive` 抽取固定提交的 `frontend/src` 到 `$TMPDIR` 私有新目录，未 checkout/reset。
- `main` 持续移动：初查为 `b60c9dbdebfa7ad174dd14752caec10a8103411d`；2026-11-27 09:57:25 UTC 为 `ae325371a400ddef4c8a10574cc4b8ec1de80da6`（`sidebar-git-snapshot.log`）；2026-11-27 10:00:40 UTC 为 `b6c79b251a3119c7ae5ae01c859de2f55efc23b4`（`sidebar-git-final.log`）。最后快照时与 candidate 的共同祖先是 b60c9db 完整 SHA，`candidate...main` 独有提交数分别为 1 / 5。HEAD 始终为 b60c9db。不可将任一快照误称为永恒的当前 main。
- 完整 candidate 相对旧版改动路径列于 `sidebar-git-final.log`。侧栏涉及 `frontend/src/features/project-coordination-surface.ts`、`project-coordination-read-join.ts`、`frontend/src/runtime/sections/presence.js`；候选另改工作区、router、world 等，见完整清单。
- 离线确认并使用已安装的 Node v22.23.5、jsdom 25.0.1、esbuild 0.28.1，未安装依赖；最终 `sidebar-audit.cjs` SHA-256 `74ceeb2d1370a97e952d7a9b3f69a2b1af50b9e7bcb2230ac8e40b7549c8e663`（`sidebar-node22-final-info.log`）。前期 Node 22.6.0 运行的原始输出也保留。

从仓库根运行以下命令（两个进程均预期退出 1；每次重定向时应使用新日志名，以保留原始输出）：

```sh
fnm exec --using 22.23.5 -- node audit/independent-owner-sidebar/sidebar-audit.cjs candidate
fnm exec --using 22.23.5 -- node audit/independent-owner-sidebar/sidebar-audit.cjs old
```

实测对应 `sidebar-candidate-node22-final.log` 和 `sidebar-old-node22-final.log`。`git archive`、本地 esbuild、jsdom；真实 retained `presence.js`、真实 typed surface、same-task join、真实项目 endpoint 和 HTTP transport；所有 fetch 被替换为仅接受合成 URL 的合成 HTTP。Router 和 conversation-group 邻居是 stub；并非完整应用或真实浏览器。默认 fake fetch 实现 abort；三项 late-generation 测试故意模拟忽略 abort 的旧响应。记录 facade 实际拒绝状态后才检查 UI。合成数据不来自用户或私有会话。

## 汇总与审计假设

支持的 Node 22.23.5 最后一次运行：候选 **26 项 19 PASS / 7 FAIL**；旧版 **26 项 7 PASS / 19 FAIL**。两个退出码都是 1。七个候选 FAIL 中：

1. **两项为实质反例**：合成 report HTTP 401 和 403 已经被真实 transport/facade 处理，且 binding 成功、progress 请求尚未完成时，先前的未读报告标题仍在当前已连接的侧栏 DOM 中可见，且没有 report 错误警告。这不是 binding 返回 401 的情形，而是**report 读自身被拒绝**。待 progress 完成后，候选能清除旧标题并显示错误（对应后续 PASS）。真实 endpoint 配置 12 秒 read timeout；测试证明拒绝之后、progress 未完成期间的可见窗口，不宣称普通可取消的真实 fetch 永久挂住。合成 `SYNTHETIC-REPORT-SECRET` 不含用户数据。
2. **两项为同一身份桥反例**：binding 和 progress 已成功、report 尚未返回时，行已经有真实绑定，`runtimeScope.isCoordinatorConversation('synthetic-lead-A')` 却为 false；将 Coordinator 作为当前活跃对话从一开始挂载时仍为 false。report 随后成功时才变 true（另有 PASS 对照）。固定源码 `project-coordination-surface.ts:590-603` 的 `coordinatorId()` 取决于三项全 settled 的 `settled`；retained `presence.js:315-317` 把它用于公开身份判断；`runtime/sections/main/main_send_pipeline.js:24-28` 依赖此判断直接选择 steer。测试直接验证身份桥，不宣称已动态运行发送流程。旧版同样暴露此反例。
3. **一项为严格节点身份期望不满足**：binding + board 先 ready、report 挂住时，candidate 先显示 active 摘要、允许 Enter 导航并保留焦点；后续一个 `unread:false` report 到达，`outerHTML` 不变、焦点仍在新 row 上，但 row 旧节点被替换（日志有 `sameNode:false,sameMarkup:true,focusOnCurrentRow:true`）。将相同可见投影必须保留相同 DOM 节点作为严格审计断言；单凭这项不应称为认证或键盘故障。普通已完成数据的相同 push 另测节点及焦点均保留。
4. **两项是测试错误假设**：保留的 active-switch 测试错误地要求此前被 abort 的 report 没有 settled；单独新加的 already-active 测试排除了旧 generation，证实上述真实身份桥反例。另一保留断言要求 pagehide 之后旧 DOM 行仍为同一节点，但真实 `destroy()` 按设计清空 host（candidate `project-coordination-surface.ts:626-634`），因此该项 FAIL 不构成产品反例，且未删除/弱化它。另加独立正确测试：销毁后 host 清空，忽略 abort 的旧结果不能重新挂载、被摘除旧行不能导航、重新挂载只出现新绑定；两个版本均 PASS。

源码关联（均以固定 candidate tree 为准）：`project-coordination-surface.ts:285-291` 对 report 只记 `reportSettled`；`:578-593` sidebar 先 await progress，然后才处理全部结果；`:374-382` 直到 paint 收到 report 401/403 才清空 `lastReport`。相同的底层等待顺序解释了上述可见窗口。

## 已覆盖及边界

- binding 先成功 + board active + report 挂住：候选成功及时显示 board、行可键盘导航；旧版停留 `common.loading`。候选 report 500 显式错误且绑定可用；旧版静默无 report warning。
- binding 先 500、progress/report 都未完成：两版本皆显示重试而非停在 loading（覆盖的是 sidebar，非管理抽屉）。
- binding 分别返回 401/403：候选移除旧侧栏目标/内容，阻止当前行点击和 Enter，焦点转到 retry；旧版保留行、旧 work 标题与可点击旧导航。候选在随后新 owner/revision 绑定成功、两个新辅助读取仍挂起时，不显示旧未读标题。
- progress 401/403 而 report 挂住：候选及时移除旧 board 标题并显示 board unavailable；旧版未及时移除。正常空 board 与 progress 500 两版本均区分。
- 跨 project 但 coordinator ID/revision 重名的 progress/report：候选拒绝；旧版显示合成的另一个 project 的报告标题。快速 project 切换、同 project conversation 切换，晚到旧结果不覆盖新行，两版本均 PASS。retained reconnect 时旧绑定/工作一直 pending：候选开新 generation 并围栏迟到结果，旧版未及时重连恢复。
- 未在此分工测完整管理抽屉的授权草稿隔离或 drawer 关闭重开；未证明真实浏览器布局、无障碍树或真实服务器权限策略。抽屉结论不能由本 sidebar PASS 推断。

## 保留的调试记录

`sidebar-candidate-run1.log` / `sidebar-old-run1.log` 是早期脚手架 cleanup 拒绝未观察导致 Node 退出，不能当产品结论。`*-run2.log` 的 deferred slot 漏暴露 promise，不能当挂起或代际隔离证据；之后修复脚手架，未删除或改弱任何失败断言。`*-run3.log` 至 `*-run6.log`、`*-final.log` 原样保留，其中 run3/4/5 的 fake pending fetch 刻意忽略 abort，run6 之后默认 abort-aware。`*-final.log` 首次新增了错误的 pagehide 节点保留断言；`*-final2.log` 保留其 FAIL 并新增正确的独立 lifecycle 测试。`*-final4.log` 新增 active-switch 测试时错误地把旧请求被 abort 的 settled 也算作新请求 settled，保留原 FAIL；`*-node22-final.log` 新增独立 already-active 测试，验证真实桥接反例。全部测试和输出均在本目录；没有生产源码修改或提交。

最后一次 main 和 tracked-status 观察 `sidebar-node22-final-info.log`：2026-11-27 10:06:02 UTC，main 仍为 `b6c79b251a3119c7ae5ae01c859de2f55efc23b4`；tracked status 为空。
