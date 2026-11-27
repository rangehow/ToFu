# ToFu 规范 PPT 创作/导出链路 vs 自建 assemble.py 管线

状态：只读研究 + 文档。本文不修改产品代码，不改变任何默认值。
日期：2026-11-27。答复对象：MTR-Suite interview deck slide 31（91.34% 进度条）。
证据脚本：`probe.py`（本目录，退出码 0，可重跑）。

**验收项对照**：§1 → 验收 1；§2 → 验收 2；§3 → 验收 3；§4 → 验收 4；§5 → 验收 5；§6 → 验收 6。

## 0. 结论

1. ToFu 的规范链路是 **PPTD（YAML）→ 10 个 Stage 的 recipe → 原生 OOXML PPTX**。
   `python-pptx` 只是 OOXML writer 的实现细节，规范链路里没有 `assemble.py`，也没有
   Impress 验证环节。**slide job 的交付物只有 PPTX，没有 PDF 交付物**；另有两条与该
   deck 相关的 PDF 路径：大象 channel 的**预览副本**（从 `deck.pptd` 重渲染，best-effort，见 §1.3）和
   benchmark 的 LibreOffice 评分渲染（`evaluations/slides_bench/render.py:1-3`）。
2. 三个缺陷在 ToFu 原生链路上的答案是：
   - **背景/继承 drop shadow：不会。** 每个 autoshape、connector、页面背景都写
     `shp.shadow.inherit = False`（`lib/slides/export_pptx.py:399,547,581,1047`），
     用空 `<a:effectLst/>` 压掉 python-pptx 自带的 `<a:effectRef idx="2">`；只有页面
     YAML 显式写了 `shadow:` 才注入 `a:outerShdw`（`:395-396`、`:165-190`）。他们的
     缺陷正是漏了这一行。
   - **进度条填充色 = 轨道色：ToFu 也可能犯。** 百分比条不是内建组件
     （`lib/slides/components.py:16-18`），手绘 track+fill 两个 shape 时，
     `validate_deck` 与 layout QA 都不检查 shape-vs-shape 对比（实测见 §3.1）。
     原生 chart 路径有 3:1 调色板保证（`lib/slides/pptd.py:355`），手绘路径没有。
   - **层次弱：有明文规范 + VLM 评审项，但没有确定性数值门。** 主题字号阶为
     88/40/18/14（`lib/slides/theme_ops.py:71-82`），设计法禁止用卡片墙造层次
     （`lib/design_sys/bibles/_general.md:37-40,57`），VLM 检查 `typography`
     的字号层级（`lib/design_sys/visual_qa.py:61`）；确定性检查只有 14px 可读下限。
     注意 VLM 是**条件门**：未配置/不可用/未跑时只降级不拦截（§3.3）。
3. 自建管线绕过的是规范链路已经保证的东西：单一 PPTD 模型、主题/字体/度量、
   逐页 layout QA（Chromium 可用时）、VLM 视觉 QA（配置且可用时）+ 回滚 + 条件门、
   字体嵌入硬门、OOXML 包 QA、原子发布、断点恢复。**“45 页像素一致”只证明确定性，不证明正确性**；而且
   LibreOffice/Impress 不是 PowerPoint——ToFu 自己的文档记录了 LibreOffice 会
   重排 `normAutofit`、掩盖 PowerPoint 才暴露的溢出
   （`docs/modules/production.md:370-371`）。

## 1. 规范链路（验收项 1）

### 1.1 源格式与阶段

源格式是 **PPTD v2**：一个目录 = `deck.pptd` manifest + `pages/*.page`（YAML）+
`media/*`。几何为 `{W}×{H}px`，**1px = 1pt = 12700 EMU**
（`lib/slides/guide/PPTD_CHEATSHEET.md:1-8`、`lib/slides/pptd.py:44`、
`lib/slides/export_pptx.py:6-8`）。

`slides_workflow()`（`lib/slides/recipe.py:2639-2667`）逐 Stage 执行：

| # | Stage | 实现 | 作用 / 产物 |
|---|---|---|---|
| 1 | `research` | `_run_research` `recipe.py:115` | 证据卡；`material` 作为 AUTHORITATIVE 证据 |
| 2 | `outline` | `_run_outline` `recipe.py:629`，gate `_gate_outline` `:780` | 页面 brief、layout archetype、visual modality |
| 3 | `design` | `_run_design` `recipe.py:916` | 绑定一个主题，产出 `theme_tokens`（`theme_ops.build_theme_tokens` `theme_ops.py:57-95`） |
| 4 | `outline_gate` | `_run_outline_gate` `recipe.py:867` | 可选的人类确认；默认 no-op |
| 5 | `author` | `_run_author` `recipe.py:1135`，gate `_gate_author` `:1378` | 每页写一个 `pages/NN_*.page`（`recipe.py:1217`） |
| 6 | `assets` | `_run_assets` `recipe.py:1479` | 下载/落地图片，然后 `_write_manifest` 写 `deck.pptd`（`:1484`、`:1622-1641`） |
| 7 | `render` | `_run_render` `recipe.py:1643`，gate `:1661` | Chromium 逐页渲染 `preview/*.png`（`render_png.py`） |
| 8 | `layout_qa` | `_run_layout_qa` `recipe.py:1678`，gate `:1940` | 真实字体度量：溢出/碰撞/穿字/文字对比；可做零 LLM 重排 |
| 9 | `visual_qa` | `_run_visual_qa` `recipe.py:2152`，gate `:2604`、接线 `:2664` | VLM 逐页 + 整套评审；修复只有在 blocker/major 严格减少才采纳，否则回滚（`recipe.py:2426-2448`） |
| 10 | `export` | `_run_export` `recipe.py:2614-2621` | `export_pptx(..., require_embedded_fonts=True)`；私有候选 → 包 QA → 原子替换 |

`build_deck_from_topic`（`recipe.py:2693-2811`）把整张图跑完，返回 `pptx_path`、
`previews`、`qa`、`layout_qa`、`quality`、`package_validation`。断点状态在
`<workdir>/pipeline_state.json`（`recipe.py:2748`），每页还有按 prompt/model/round
哈希的 author cache（`docs/modules/production.md:305`）。

### 1.2 谁是权威，谁是生成物

| 对象 | 谁写 | 性质 |
|---|---|---|
| `pages/*.page` + manifest 里的 `theme` | author（LLM）与零 LLM 修复；`patch.py`/`theme_ops.py`/`author.edit_page` 的对话编辑也改这里 | **内容权威**：唯一的创作格式，渲染和导出都从它解析 |
| `deck.pptd` manifest | `produce_slides` 路径由 `_write_manifest` 生成（`recipe.py:1484,1622`）；编辑主题时由 `theme_ops.py` 重写 | **生成物，同时是下游唯一解析入口**（`parse_deck` `pptd.py:181`） |
| `preview/*.png` | Chromium（`render_png.py`） | 生成物 / 评审证据 |
| `*.pptx` | `export_pptx`（`export_pptx.py:1067`） | **交付物**，但可由 YAML 重建；不是编辑源 |
| `pipeline_state.json`、author/QA caches | `lib/production` substrate | 生成物，可重建；输入变化即失效 |
| PDF（交付物） | 无 | slide job 不产出；channel 预览 PDF 另见 §1.3 |

一句话：**权威在 PPTD YAML + 主题；PPTX 是对外的交付渲染，不是第二套源。**
HTML 预览与 PPTX 导出是同一模型的两种 rendering，规范禁止分叉语义
（`lib/slides/AGENTS.md:5-6,15-17`；`pptd.py:1-27`）。

### 1.3 PDF：交付物、channel 预览、benchmark 是三条不同路径

先纠正一个过宽的说法：**native slide job 的交付物只有 PPTX，没有 PDF 交付物**；
但“仓库里只有 benchmark 会产出 PDF”是错的。按 owner 分：

| 路径 | owner / 触发 | 输入 | 产物 | 性质与前置 |
|---|---|---|---|---|
| 原生 slide job | `_run_export` `lib/slides/recipe.py:2614-2621` | `deck.pptd` | `.pptx` | **交付物**；没有 PDF 步骤 |
| channel 预览副本 | `lib/channels/renditions.py`，发送时由 `outbox._prepare` 调用（`lib/channels/outbox.py:1178-1250`） | 与 pptx 同目录的 `deck.pptd`（**不读 pptx 字节**） | 每页 PNG + 由这些 PNG 合成的 PDF（PyMuPDF） | **预览副本**，仅大象 `dx`；best-effort；带 `renditionOf`；不对外上传 |
| benchmark | `evaluations/slides_bench/render.py:1-3,53-57` | 导出的 `.pptx` | PDF + 逐页 PNG | 评分渲染；LibreOffice，不是 PowerPoint |

channel 路径的准确条件（`lib/channels/renditions.py`）：

- 契约：`contracts/channels_v1.schema.json:30-48` 的 `x-dxAttachments` 把
  `renditionSources` 定为 docx/pptx/xlsx、`slideImageSources` 定为 pptx，并写明
  “today Tofu's slide renderer, for a pptx exported from a Tofu deck”。
- 源：pptx 旁边必须有一个**普通文件** `deck.pptd`，且 pptx 的 mtime ≥ manifest
  和所有 page 文件的 mtime（`renditions.py:55-77`）；否则 `DECK_CHANGED`
  （源在导出后改过）或 `NO_CONVERTER`，不发副本。
- 渲染：`render_previews(parse_deck(manifest), ...)`（Chromium，`renditions.py:120-133`），
  再用 PyMuPDF 把 PNG 合成 PDF（`:109-118`）。**不导入 pptx、不调用 Office**。
- 发送：只在 `channel == 'dx'` 且首次尝试时规划（`outbox.py:1200`）；副本作为原件
  之后的额外 part，记录 `renditionOf`；单个副本 ≥30 MiB 不发（`attachments.py:46`、
  `outbox.py:1228`）。
- 失败：`render()` 捕获异常返回 `Previews(reason=...)`，消息里注明“未附预览副本”，
  **原件照发**（`outbox.py:1213,1225`）。
- 质量边界：这是从 **deck 源**重渲染的预览，不是对已交付 pptx 的转换，也不是
  PowerPoint 渲染；源缺失/过期就没有 PDF。它不能当作“交付文件的 PDF 证明”。

实测（`probe.py` §[8]，一个 1 页 PPTD deck + 同名导出的 pptx）：

```text
[8] channel preview path (lib/channels/renditions.py)
  converter_for: ('slides', '')
  preview_plan: [{'name': 'MTR-Suite.pptx', 'preview': 'a PDF copy and one image per slide, rendered from its Tofu deck (deck.pptd) when it is sent'}]
  files: [('MTR-Suite.pdf', 'file', 33056), ('MTR-Suite-1.png', 'image', 34063)]
  pdf pages: 1  header: b'%PDF'
  after a page edit: ('', '它的 Tofu 幻灯片源文件在导出后改过，预览会与文件不符')
  no deck source: ('', 'Tofu 服务器上没有可用的文档转换器')
```

其他 PDF 生成点（`git grep -n "convert_to_pdf\|insert_pdf\|soffice\|libreoffice" -- lib routes`）：
`lib/knowledge/_ocr_worker.py`（图片→PDF，OCR）、`lib/paper/builds/pdf_translation.py`
（PDF 合并）、`lib/pdf_parser/render.py`（PDF 页提取）、`lib/channels/renditions.py`
（本节的 PNG→PDF）。产品代码里没有 soffice/LibreOffice。**是否还有 overlay/外部转换器，
本 checkout 无法证明；标为 unknown，而不是“只有 benchmark”。**

所以：PDF 交付应在 PPTX 通过验收后由调用方自行转换；若走 channel，得到的是
deck 源重渲染的预览副本，不是交付 PDF 的验收证据（见 §4）。

## 2. 规范入口与前置条件（验收项 2）

**没有 CLI。** `lib/slides/__init__.py` 只有 7 行、没有 `__main__`；
`git ls-files scripts | grep -i slide` 无结果。不要写不存在的脚本名。

规范入口只有两个：

### 2.1 产品内（模型工具）

`produce_slides`：

- schema：`lib/tools/produce.py:121-200`（`topic`、`style`、`lang`、`max_pages`、
  `size`、`creative_mode`、`model`、`template_id`、`material`、`review_outline`）
- handler：`lib/tasks_pkg/handlers/motion_video.py:455-553`
- 任务创建：`start_slides_job` `lib/slides/engine.py:170-236`
- worker：`run_slides_task` `lib/slides/engine.py:50-120`

### 2.2 程序化（同一条 recipe）

**已执行、无模型调用（可复制）**：把已有的 PPTD deck 渲染成 PPTX。

```bash
PYTHONPATH=$PWD .venv/bin/python3 - <<'PY'
from lib.slides.pptd import parse_deck
from lib.slides.export_pptx import export_pptx

deck = parse_deck('/absolute/path/to/deck/deck.pptd')
summary = export_pptx(deck, '/absolute/path/to/deck/out.pptx')
print(summary['bytes'], summary['packageValidation']['ok'])
PY
```

这是 `probe.py` 实际执行的调用（生产导出还会传 `require_embedded_fonts=True`，
`recipe.py:2621`；字体未 stage 时会失败）。

**topic→deck 的完整 recipe 调用形状（本任务未执行）**：需要真实 owner、文本模型路由、
可写 workdir，以及 Chromium。下面的 `PERSONAL_BRIEF` 是自包含字符串，不依赖外部文件：

```bash
PYTHONPATH=$PWD .venv/bin/python3 - <<'PY'
from lib.slides.recipe import build_deck_from_topic

PERSONAL_BRIEF = "MTR-Suite: paste the evidence the deck must be grounded in here."
result = build_deck_from_topic(
    'MTR-Suite interview deck',
    '/absolute/writable/workdir/mtr-suite',
    owner_user_id=1,          # replace with an owner that has a text model route
    max_pages=20,
    material=PERSONAL_BRIEF)
print(result['pptx_path'], result['pages'], result['quality'])
PY
```

本任务没有执行这一段（会花模型调用、需要 Chromium/视觉模型）；它是签名正确的调用
形状，不是已跑通的证据。已验证的是上面的 `parse_deck` + `export_pptx`（probe 执行）
以及 `build_deck_from_topic` 的签名与前置（代码阅读）。

`lib/slides/api.py:7-18` 是这一入口的公开 re-export（`build_deck_from_topic`）。
下载已完成的 deck：`GET /api/v1/slides/<task_id>/file`，MIME 是
`application/vnd.openxmlformats-officedocument.presentationml.presentation`
（`routes/api_v1/slides.py:59-94`）；逐页预览 `.../pages/<n>.png`（`:96`）。

### 2.3 前置条件（缺一即失败或降级）

| 前置 | 位置 | 说明 |
|---|---|---|
| 该解释器可 import `brotli`、`defusedxml`、`fontTools`、`pptx`、`yaml` | `lib/slides/readiness.py:73-79` | 任何缺一个都在花模型钱之前拒绝 |
| Playwright + 本解释器对应的 Chromium headless shell 能真正启动 | `readiness.py:86-142` | `ensure_slides_runtime_ready()` 缓存成功、不缓存失败；创建任务前和 worker 内各查一次（`engine.py:213`、`:70`） |
| 显式 owner（`user_id >= 1`） | `engine.py:59-61`、`:148-150` | 后台任务按 owner 铸 model-routing 组（`lib/production/owner_routing.py:31-60`） |
| 文本模型路由 | `recipe.py:2749-2753` | `owner_chat_route(owner_user_id, ...)`；`None` 只保留给脚本/测试的 legacy 直连 |
| 视觉模型 slot（可选） | `lib/design_sys/visual_qa.py:111-125` | 没有则 visual QA 不跑，进入 `artifact_quality.degraded`，不是假装通过 |
| 字体已 stage、能嵌入 | `recipe.py:2619-2621`、`export_pptx.py:1104-1184` | `require_embedded_fonts=True`；缺 family 直接失败，不静默替换 |
| 页数 3..20、尺寸三选一 | `lib/slides/contracts.py:14-22` | 越界在 admission 拒绝 |

## 3. 三个具体缺陷（验收项 3）

### 3.1 (a) 进度条填充色与轨道色相同

**ToFu 的答案：原生 chart 不会；手绘 track+fill 会，且没有确定性门拦住。**

- 百分比条不是内建语义组件。`COMPONENT_TYPES = ('metric', 'quote',
  'comparison', 'timeline', 'process', 'code')`（`components.py:16-18`）。
  要画“91.34% 的条”，只有两条路：
  1. **原生 chart**（`chartType: bar/column`）。默认系列色由
     `pptd.chart_series_palette` 排序，**保证达到 WCAG 1.4.11 非文本对比 3:1 的颜色排在前面**
     （`pptd.py:349-372`；`WCAG_NON_TEXT_CONTRAST = 3.0` 在 `:272`）。chart 没有“轨道”，
     背景是页面/面板，所以不存在 fill==track。
  2. **两个手绘 shape**（track + fill）。这条路没有任何对比校验。
- 实测（`probe.py`，当前代码）：

```text
[1] schema/semantic validation of the identical-fill page
  pages: 1
  validate_deck findings: []
[2] native export
  bytes: 31162
  package ok: True
[3] OOXML effect state per shape
  good-track       effectRef=2 effectLst=0 outerShdw=no srgb=D9DEE3
  good-fill        effectRef=2 effectLst=0 outerShdw=no srgb=D2602A
  bad-track        effectRef=2 effectLst=0 outerShdw=no srgb=D9DEE3
  bad-fill         effectRef=2 effectLst=0 outerShdw=no srgb=D9DEE3
[4] deterministic layout QA (Chromium, same renderer as preview)
  ran: True  ok: True  findings: 0
```

  `bad-fill` 与 `bad-track` 都是 `D9DEE3`；`validate_deck` 返回空；Chromium
  layout QA `ok: True`、0 findings；PPTX 正常导出。**确定性链路不会报错。**
- 为什么会漏：`validate_deck` 只查结构/类型/边界（`pptd.py:514-640`）；
  `layout_qa` 的对比检查只针对**文字**（`layout_qa.py:828-862`），
  非文本对比常量只被 chart palette 使用（`pptd.py:355-372`）。
- 兜底是 VLM，但它是**条件性**的，不是无条件保证：`visual_qa` 的 `contrast` 清单项
  明确写“文字与背景、**相邻色块之间**对比是否足够”（`visual_qa.py:60`）。
  - 配置/可用：需要 dispatcher 里有 vision slot（`visual_qa.py:111-125`），且
    Playwright 可用；否则 `_run_visual_qa` 直接返回 `{'ran': False, 'reason': ...}`
    （`recipe.py:2170-2173`）。
  - 门：`_gate_visual_qa` **只在 `remaining` 非空时**失败（`recipe.py:2604-2610`、
    接线 `:2664`）；`ran: False` 或单页 review 失败（`unreviewed`，`:2483`）不会阻止
    export，只会让 `build_deck_from_topic` 记一条 `quality.issues`、任务标
    `artifact_quality.degraded`（`recipe.py:2782-2789`；`engine.py:88-92`）。
  - 采样性：干净的一次评审不能证明没有缺陷；ToFu 只对“拒绝”做一次同输入复核
    （`recipe.py:2426-2448`）。

  把状态拆开看，避免把“配置了”当成“保证”：

  | 状态 | 判定 | 结果 |
  |---|---|---|
  | configured | dispatcher 有 vision slot（`visual_qa.py:111-125`） | 只表示“可能调用”，不保证可用 |
  | available | `visual_qa_available()`：Playwright + vision slot | 才进入评审 |
  | ran | `_run_visual_qa` 返回 `ran: True`（`recipe.py:2477-2486`） | 产生 findings / `unreviewed` |
  | degraded | `ran: False`、`unreviewed > 0`、`coherenceReviewed is False`（`recipe.py:2782-2789`） | `quality.issues` + `artifact_quality.degraded`；**不阻止 export** |
  | blocked | `remaining` 非空（unresolved major/blocker，`recipe.py:2604-2610`） | `_gate_visual_qa` 失败，不 export |

- **附加发现（对 ToFu 不利，必须说）**：16 个 curated 主题里，
  `$accent` 对 `$hairline` 的对比中位数 3.81:1，但**最低 1.23:1，7 个低于 3:1**：

```text
[6] curated themes: accent vs hairline (WCAG non-text = 3.0)
  warm-classroom           1.23:1
  editorial-ink            1.29:1
  pine-study               1.31:1
  themes=16 median=3.81 min=1.23 below3=7
```

  也就是说：即使作者“规矩地”用 `$accent` 填充、`$hairline` 轨道，在
  `warm-classroom`/`editorial-ink`/`pine-study` 上仍然会得到一条近乎不可见的条。
  **这不是他们管线的专利，ToFu 的主题调色板本身也有这个风险。**

### 3.2 (b) 默认继承 drop shadow

**ToFu 的答案：不会。默认无阴影；只有页面 YAML 显式写 `shadow:` 才有。**

- `_add_shape` 只在 `el.get('shadow')` 为真时调用 `_add_shadow`
  （`export_pptx.py:395-396`），随后**无条件** `shp.shadow.inherit = False`
  （`:399`）。同样处理 freeform（`:547`）、connector（`:581`）、页面背景矩形（`:1047`）。
- `_add_shadow` 把 YAML 的 `blur/offset/color` 注入 `<a:outerShdw>`
  （`export_pptx.py:165-190`）。
- 实测（`probe.py`，当前代码，同一页）：

```text
title            effectRef=- effectLst=absent outerShdw=no srgb=1C232B
good-track       effectRef=2 effectLst=0 outerShdw=no srgb=D9DEE3
good-fill        effectRef=2 effectLst=0 outerShdw=no srgb=D2602A
bad-track        effectRef=2 effectLst=0 outerShdw=no srgb=D9DEE3
bad-fill         effectRef=2 effectLst=0 outerShdw=no srgb=D9DEE3
shadowed-panel   effectRef=2 effectLst=1 outerShdw=yes srgb=FBFAF7
plain-panel      effectRef=2 effectLst=0 outerShdw=no srgb=FBFAF7
```

  每个 autoshape 都带 python-pptx 默认的 `effectRef=2`（主题阴影），但 ToFu
  写入了**空 `effectLst`（0 个子节点）**覆盖它；只有 `shadowed-panel` 有 1 个
  `outerShdw`。
- **反证**：同一个 python-pptx 版本，直接用 `add_shape`、不做任何 `inherit` 处理：

```text
[5] counterfactual: one raw python-pptx autoshape
  naive-bar        effectRef=2 effectLst=absent
```

  `effectRef=2` + 没有 `effectLst` → PowerPoint 应用主题阴影。**这正是他们
  `assemble.py` 的缺陷来源**：不是 ToFu 模板带的，是 python-pptx 默认样式 +
  没有关继承。
- 真实产物证据（pinned golden export，`tests/fixtures/golden_documents/.../deck.pptx`）：
  源页 `pages/01.page:44-49` 显式写 `shadow: {blur: 12, offset: [0,4],
  color: '#00000033'}`；导出后**整个 deck 只有 1 个 `outerShdw`**：

```text
[7] pinned golden export: authored shadow -> OOXML
  slide1 card: outerShdw blurRad=152400 dist=50800 dir=5400000
```

  152400 EMU = 12pt，50800 EMU = 4pt，5400000 = 90°，与 YAML 一一对应。
  该 fixture 是较早版本导出的 pinned 文档，因此不能拿它证明“当前每个 shape 都写了
  空 effectLst”；当前行为以上面的 fresh probe 为准。

### 3.3 (c) 层次弱 / generic hierarchy

**ToFu 的答案：有明文规范 + 明确的 VLM 评审项；没有确定性数值门。**

规范（不是“感觉”，是写进 prompt 的硬规则）：

- 主题字号阶：`title 40 / body 18 / caption 14 / bignum 88`
  （`theme_ops.py:71-82`），标题色 `$primary`、正文 `$ink`、说明 `$muted`、
  大数字 `$accent`。
- 设计法：层次来自**字号与字重比例，不靠增加颜色**
  （`_general.md:57`）；**禁止用圆角卡片墙造层次**，改用留白、细线、字号对比
  （`:37-40`）；**一页最多一次强调色**——“a number, a bar, a word”（`:51`）。
- 每页 author prompt 都注入同一段 binding theme（`themes.py:391-451`）：
  “THE one accent (use it at most once per page — a number, a bar, a word)”、
  “no rounded-rectangle card walls to build hierarchy (use whitespace, thin
  rules, size contrast)”，“no second accent color”（`:437-438`、`:441-449`）。
- 面试/复盘场景另有 bible：一页一个结论、清楚的 role/result 标签、一致页边距；
  **“Synthetic dashboards, generated screenshots and decorative charts must never
  impersonate work evidence”**，且每个结果要保留 baseline、time window、unit、
  measurement method（`career-interview.md:8-15,27-33`）。
- VLM 评审项直接覆盖层次：`typography`（“字号层级、对齐轴、间距、页边距”，
  `visual_qa.py:61`）、`deck-coherence`（“字体层级 … 仍有清晰节奏变化”，`:70`）、
  `ai-slop`（卡片墙、2×2 摆拍等，`:88`）。**仅当该阶段实际运行**时，unresolved
  major/blocker 才过不了 `_gate_visual_qa`（`recipe.py:2604-2610`）；未配置 vision
  slot 或 Playwright 不可用时只降级（§3.1）。

真实产物（pinned golden deck）的 run 字号只有一个很小的离散集合，说明标题/正文/
说明来自主题字号阶，而不是每页随手定值：

```text
$ # 统计 deck.pptx 里所有 a:rPr/a:defRPr/a:endParaRPr 的 sz
{32: 5, 18: 5, 14: 12, 13: 1}
```

确定性检查只有一条：**14px 投影可读下限**（`author.py:46-48`、`:177-196`）；
没有“标题/正文比例”“每页强调色数量”的数值门。`validate_deck` 允许任意
`fontSize`（>0 且 ≤400，`pptd.py:569-571`）。所以：**ToFu 也可能产出弱层次**，
区别是它有明文规范、有评审项，且**在 VLM 已配置且已跑完时** unresolved
major/blocker 会阻止 export；未配置/不可用时只降级。不是结构上免疫。

> 对 slide 31 的直接含义：91.34% 这种“仪表盘式”大数字条，如果缺少
> baseline / n / 口径，本身就不符合 `career-interview` bible 的证据纪律
> （`career-interview.md:8-15,27-31`）。先修证据框架，再修对比度。

## 4. 自建管线绕过了什么（验收项 4）

他们的链路：`assemble.py → build.py/python-pptx → Impress via verify.py →
assembly_pdf.py`，45 页像素一致。**这是一条完全平行的 writer，不是 ToFu 的
规范链路。**

| 规范链路保证 | 位置 | 自建管线必须自己承担 |
|---|---|---|
| PPTD 单一模型；HTML 预览与 PPTX 导出不分叉 | `lib/slides/AGENTS.md:5-6,15-17`、`pptd.py:1-27` | 自己定义源格式；预览与导出不会自动同源 |
| 主题绑定：一套 palette/字体/几何；一页一次强调色 | `recipe.py:916-965`、`themes.py:391-451` | 自己保证配色与强调色纪律；没有 token 解析 |
| 每页 schema/语义校验（elementId、bounds、shape、chart、table、字体 size） | `pptd.py:514-640`、`_gate_author` `recipe.py:1378` | 自己写校验；python-pptx 对非法几何/重复 id 不报错 |
| 真实字体度量的 layout QA（溢出、碰撞、穿字、文字对比；Chromium 可用时，否则降级） | `layout_qa.py:1-19`、`:927`、`recipe.py:1678,1940` | 自己测量；否则只能靠肉眼或 Impress |
| VLM 视觉 QA（可用时）+ 严格改进才采纳 + 回滚 + 条件门 | `recipe.py:2152,2170-2173,2426-2448,2604,2664`、`visual_qa.py:54-125` | 自己评审；没有“major/blocker 即阻止导出”的 gate，也没有可用性降级记录 |
| 字体嵌入硬门（CJK `a:ea`/`a:cs`、used/embedded/missing 三张清单） | `export_pptx.py:140-162,1104-1184`、`recipe.py:2619-2621` | 自己嵌入；python-pptx 不负责字体授权与子集 |
| OOXML 包 QA（ZIP/CRC、content types、关系、slide 顺序、chart 轴、裸 `normAutofit`） | `pptx_qa.py:32-199`、`export_pptx.py:1067-1087` | 自己验证；坏包可以“成功”写出 |
| 原子发布（私有候选 → 校验 → `os.replace`） | `export_pptx.py:1081-1087` | 自己保证不会留下半个文件 |
| 断点 / 逐页缓存 identity | `recipe.py:2748`、`production.md:305` | 自己保证可恢复、输入变化即失效 |

两个额外的、容易被忽略的点：

1. **Impress 不是 PowerPoint。** ToFu 文档明确记录：LibreOffice 打开时会重排
   `normAutofit`，从而掩盖 PowerPoint 才暴露的溢出；所以导出改为
   `noAutofit` + 已测量的 `fontScale`，并用 PowerPoint 的 reserve 做测量
   （`docs/modules/production.md:370-371`）。用 Impress 做“verify”会系统性地
   漏掉这一类问题。
2. **PDF 是降维。** 转成 PDF 后：文本/形状/表格变成绘制指令，失去可编辑性与
   OOXML 结构；`pptx_qa` 这类包级校验不再适用；字体子集与 CJK 回退被固化。
   channel 预览 PDF 同样是从 deck 源重渲染的预览，不是交付文件的转换。
   “像素一致”只证明这一步是确定性的，不证明内容、对比、层次或字体正确。

## 5. ToFu 自身的同类缺陷与最小修法（验收项 5）

如实列出，不为了显得比对方好而掩盖。**5.1–5.5 全部是未实现、未经 owner 批准的
提案**；当前代码里不存在这些阈值、组件或断言。下面的“最小修法”不能当作已交付能力。

### 5.1 没有 shape-vs-backdrop 的确定性对比门（同类缺陷，已实测）

- 现状：`graphics` 记录已经带解析后的 `fill`、`stroked`、`z`、`outer`
  （`layout_qa.py:340-376`），`_text_background` 也已经在算“下面那一层填充色”
  （`:458-473`），但 `_page_findings` 只把它用于**文字**对比（`:828-862`）。
  `probe.py` 证明：fill==track、无边框，layout QA 仍然 `ok: True`。
- 最小修法（约 10 行，复用现有测量，不加浏览器 JS、不加新超参）：
  在 `layout_qa._page_findings` 里，对每个 `visible && filled && opaque` 的
  shape，取它中心点下方 z 更低的最近填充 shape（无则取页面背景）；当
  **`not stroked` 且 `contrast_ratio(fill, backdrop) <= 1.05`** 时产出
  `fill_invisible`（blocker）。`1.05` 只覆盖 8-bit 取整，是“同一颜色”的
  判定，不是审美阈值；有边框的卡片不会误报。`WCAG_NON_TEXT_CONTRAST`
  （3:1）可以作为第二条 advisory，但**今天就会打到 7/16 个主题**（§3.1），
  blast radius 大，建议先改 palette 再上 3:1。

### 5.2 主题调色板本身可能给出近乎不可见的 accent/hairline

- 实测：16 个主题中 7 个 `$accent` vs `$hairline` < 3:1，最低 1.23:1。
- 最小修法：先修这 7 个主题的 `accent`/`hairline`（设计数据改动，不是代码）；
  或者在 `build_theme_tokens`（`theme_ops.py:57-95`）加一条 import-time 断言，
  但那会让现有 7 个主题直接不可用，属于 owner 决策，不应由 agent 擅自改。

### 5.3 没有 progress/百分比条语义组件

- 现状：`metric` 只放大数字（`components.py:62-100`），没有 bar；作者只能手绘
  track+fill，于是落进 5.1 的空档。
- 最小修法：给 `components.py` 增加 `progress`（`value` 0..1、可选 `label`），
  展开为 track=`$hairline`、fill=`$accent` 两个 shape，并在展开时断言二者
  ≥3:1；不满足则退回 `$muted`/`$primary` 中对比更高的一个。这样把错误
  消灭在源头上，而不是靠事后检测。

### 5.4 没有 PDF 交付物/验收

- 现状：`lib/slides`、`produce_slides`、slides 路由都没有 PDF 交付步骤；本 checkout
  中能产出该 deck PDF 的只有 channel 预览副本（从 `deck.pptd` 重渲染，
  `lib/channels/renditions.py`）和 benchmark 的 LibreOffice 评分渲染
  （`evaluations/slides_bench/render.py:1-3,53-57`）。channel 副本不能替代交付 PDF：
  它是 deck 源重渲染、best-effort、仅 `dx` 的预览。
- 影响：如果 owner 要求 PDF 交付，ToFu 规范链路没有“已验证的 PDF”可给；
  只能在 PPTX 通过全部门之后外部转换，并明确标注“PDF 未验收”。
  最小修法不是加一个 PDF writer，而是**把 PPTX 定义为交付物**；确有 PDF 需求时，
  用 benchmark 同一套 LibreOffice 版本转换，并把转换后的逐页 PNG 纳入人工/视觉
  复核（仍然不等于 PowerPoint 渲染证据）。

### 5.5 层次没有确定性数值门

- 现状：只有 14px 下限；比例、强调色数量、卡片墙都靠 prompt + VLM。
- 最小修法（如果 owner 要硬化）：在 layout QA 增加两条可计算规则——
  (a) 一页 `$accent` 填充/文字的 element 数 ≤ 1（主题 token 可解析，
  无需新测量）；(b) 标题字号 / 正文字号 ≥ 2.0（主题字号阶已给出 40/18）。
  两条都只用现有 `theme` + `records`，不引入新超参；但会改变现有 deck 的
  通过率，属于产品决策。

## 6. 复现（验收项 6）

### 6.1 一条命令

```bash
cd <repo root>
PYTHONPATH=$PWD .venv/bin/python3 \
  docs/evidence/slides-authoring-vs-export-20261127/probe.py
```

退出码 0。真实输出（2026-11-27，本 worktree）：

```text
scratch: /tmp/pptd-probe.2n3_tqgd

[1] schema/semantic validation of the identical-fill page
  pages: 1
  validate_deck findings: []

[2] native export
  bytes: 31162
  package ok: True

[3] OOXML effect state per shape
  title            effectRef=- effectLst=absent outerShdw=no srgb=1C232B
  good-track       effectRef=2 effectLst=0 outerShdw=no srgb=D9DEE3
  good-fill        effectRef=2 effectLst=0 outerShdw=no srgb=D2602A
  bad-track        effectRef=2 effectLst=0 outerShdw=no srgb=D9DEE3
  bad-fill         effectRef=2 effectLst=0 outerShdw=no srgb=D9DEE3
  shadowed-panel   effectRef=2 effectLst=1 outerShdw=yes srgb=FBFAF7
  plain-panel      effectRef=2 effectLst=0 outerShdw=no srgb=FBFAF7

[4] deterministic layout QA (Chromium, same renderer as preview)
  ran: True  ok: True  findings: 0

[5] counterfactual: one raw python-pptx autoshape
  naive-bar        effectRef=2 effectLst=absent

[6] curated themes: accent vs hairline (WCAG non-text = 3.0)
  warm-classroom           1.23:1
  editorial-ink            1.29:1
  pine-study               1.31:1
  themes=16 median=3.81 min=1.23 below3=7

[7] pinned golden export: authored shadow -> OOXML
  slide1 card: outerShdw blurRad=152400 dist=50800 dir=5400000

[8] channel preview path (lib/channels/renditions.py)
  converter_for: ('slides', '')
  preview_plan: [{'name': 'MTR-Suite.pptx', 'preview': 'a PDF copy and one image per slide, rendered from its Tofu deck (deck.pptd) when it is sent'}]
  files: [('MTR-Suite.pdf', 'file', 33056), ('MTR-Suite-1.png', 'image', 34063)]
  pdf pages: 1  header: b'%PDF'
  after a page edit: ('', '它的 Tofu 幻灯片源文件在导出后改过，预览会与文件不符')
  no deck source: ('', 'Tofu 服务器上没有可用的文档转换器')
```

`scratch:` 路径每次随机；其余输出逐字一致（`bytes` 随字体子集版本可能变化）。

### 6.2 其他核对命令

```bash
# slide job 没有 PDF 交付步骤（只查交付路径；channel 预览见 §1.3）
git grep -n -i "pdf" -- lib/slides routes/api_v1/slides.py lib/tools/produce.py
# 产品代码里的 PDF 生成点
git grep -n "convert_to_pdf\|insert_pdf\|soffice\|libreoffice" -- lib routes
# 没有 slides CLI
git ls-files scripts | grep -i slide   # 无输出
# 阶段表与入口
grep -n "def slides_workflow" -A 30 lib/slides/recipe.py
grep -n "def build_deck_from_topic" lib/slides/recipe.py
# 阴影开关
grep -rn "shadow.inherit = False" lib/slides/export_pptx.py
# 对比门只测文字
grep -rn "WCAG_NON_TEXT_CONTRAST" lib/slides
# golden deck 的实际字号分布（§3.3）
PYTHONPATH=$PWD .venv/bin/python3 - <<'PY'
import collections, zipfile
from lxml import etree
A='{http://schemas.openxmlformats.org/drawingml/2006/main}'
p='tests/fixtures/golden_documents/expected/synthetic-pptd-feature-tour/slides.export_pptx/deck.pptx'
c=collections.Counter()
with zipfile.ZipFile(p) as z:
    for n in z.namelist():
        if n.startswith('ppt/slides/slide') and n.endswith('.xml'):
            d=etree.fromstring(z.read(n))
            for t in ('rPr','defRPr','endParaRPr'):
                for e in d.iter(A+t):
                    if e.get('sz'): c[int(e.get('sz'))//100]+=1
print(dict(sorted(c.items(), reverse=True)))
PY
```

## 7. 边界（未核实项）

- 我没有跑完整 10 阶段 recipe：它需要 owner 的文本/视觉模型路由、图片生成和
  分钟级时间。§3 的结论来自**当前代码的确定性路径**（parse → validate →
  export → package QA → Chromium layout QA）与真实导出的 OOXML；visual QA 的
  行为引自代码与 `docs/modules/production.md`，没有现场调用 VLM。
- 我没有拿到 MTR-Suite 的 45 页 deck / `assemble.py` 源码，无法逐页复核他们的
  具体实现；本文只回答“规范链路是什么、会不会犯、绕过了什么”。
- 主题对比度按 sRGB hex 计算、忽略 alpha，与 `pptd.contrast_ratio`
  （`pptd.py:283`）一致；半透明填充会得到不同结论。
- golden fixture 是 pinned 的较早导出，只用于证明 `shadow:` → `outerShdw`
  的参数映射；当前导出器“每个 shape 空 effectLst”的行为由 fresh probe 证明。
- §5 的修法都是提案，**本次未改任何产品代码**；其中对比度/层次阈值和 `progress`
  组件既未实现，也未经 owner 批准。
- channel 预览路径由 `probe.py` §[8] 执行验证（合成 deck + 同名 pptx，真实产出 PDF/PNG），
  但没有经过一次真实大象发送/手机预览（本环境无该会话）；`lib/channels/AGENTS.md:53`
  所称的 `tests/channels/test_dx_attachments.py` 在本 checkout 中不存在，所以这条路径
  没有可执行的仓内测试证据。
- “没有其他 PDF 转换器”只是对**本 checkout 的产品代码**的检索结果（`lib/`、`routes/`
  内无 soffice/LibreOffice）；overlay、外部服务或其他分支是否存在转换器，未知。
