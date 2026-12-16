/** Full-fidelity Element Inspector & Patch Collector for Slide Deck Studio.
 * Supports online editing of:
 * - Text (content, fontSize, color, align, bold, italic)
 * - Native Charts (chartType, title, categories, multi-series numeric grid)
 * - Native Tables (live editable spreadsheet cells, +Row, +Col)
 * - Shapes (shapeName, fill, border, opacity, inner label)
 * - Images (workspace src, fit, borderRadius, opacity, alt, Refine in Media Studio)
 * - Geometry bounds ([x, y, w, h]) for every element
 * - Inserting new elements (+Text, +Shape, +Table, +Chart), duplicating & deleting
 * - Speaker notes with live spoken-duration estimate
 *
 * Rendered declaratively via `lit-html` to preserve input focus and DOM identity across re-renders.
 */
import { html, keyed, nothing, safeLitRender, type TemplateResult } from "./lit-render";
import { t } from "../../../i18n";
import {
  estimateSpokenSeconds,
  safeColorOrToken,
  safeHex,
  type DeckManifest,
  type SlideElementManifest,
  type SlidePageManifest,
} from "./studio-types";

export function editableElements(page: SlidePageManifest | null): SlideElementManifest[] {
  if (!page?.elements) return [];
  return page.elements.filter((el) => Boolean(el.elementId));
}

function renderBoundsEditor(bounds?: number[]): TemplateResult {
  const b = Array.isArray(bounds) && bounds.length === 4 ? bounds : [0, 0, 0, 0];
  return html`<div class="slide-studio-field">
    <label class="slide-studio-label">${t("slideStudio.boundsLabel")}</label>
    <div class="slide-studio-bounds-grid">
      ${(["x", "y", "w", "h"] as const).map(
        (axis, idx) => html`<label class="slide-studio-mini-field">
          <span>${axis.toUpperCase()}</span>
          <input
            type="number"
            step="1"
            class="slide-studio-input"
            data-studio-bound=${axis}
            .value=${String(Math.round(Number(b[idx] || 0)))}
          />
        </label>`,
      )}
    </div>
  </div>`;
}

function renderChartEditor(sel: SlideElementManifest): TemplateResult {
  const ch = sel.chart || {};
  const ctype = String(ch.chartType || "column");
  const cats = Array.isArray(ch.categories) ? ch.categories.join(", ") : "";
  const seriesLines = Array.isArray(ch.series)
    ? ch.series.map((s) => `${s.name || "Series"}: ${(Array.isArray(s.values) ? s.values : []).join(", ")}`).join("\n")
    : "";
  const types = ["column", "bar", "line", "pie", "doughnut", "area", "radar"];
  return html`<div class="slide-studio-type-box">
    <div class="slide-studio-label">${t("slideStudio.chartEditor")}</div>
    <div class="slide-studio-style-row">
      <label class="slide-studio-mini-field">
        <span>${t("slideStudio.chartType")}</span>
        <select class="slide-studio-select" data-studio-chart-type .value=${ctype}>
          ${types.map((k) => html`<option value=${k} ?selected=${ctype === k}>${k}</option>`)}
        </select>
      </label>
      <label class="slide-studio-mini-field">
        <span>${t("slideStudio.chartTitle")}</span>
        <input type="text" class="slide-studio-input" data-studio-chart-title .value=${String(ch.title || "")} />
      </label>
    </div>
    <div class="slide-studio-field">
      <label class="slide-studio-label">${t("slideStudio.chartCategories")}</label>
      <input type="text" class="slide-studio-input" data-studio-chart-cats .value=${cats} />
    </div>
    <div class="slide-studio-field">
      <label class="slide-studio-label">${t("slideStudio.chartSeries")}</label>
      <textarea class="slide-studio-textarea" rows="4" data-studio-chart-series .value=${seriesLines}></textarea>
    </div>
  </div>`;
}

function renderTableEditor(sel: SlideElementManifest, draftRows?: string[][] | null): TemplateResult {
  const rows = Array.isArray(draftRows) && draftRows.length
    ? draftRows
    : Array.isArray(sel.table?.rows) && sel.table!.rows!.length
      ? sel.table!.rows!
      : [
          [t("slideStudio.tableDefaultHeader", { n: 1 }), t("slideStudio.tableDefaultHeader", { n: 2 })],
          [t("slideStudio.tableDefaultValue", { n: 1 }), t("slideStudio.tableDefaultValue", { n: 2 })],
        ];
  return html`<div class="slide-studio-type-box">
    <div class="slide-studio-table-head">
      <span class="slide-studio-label">${t("slideStudio.tableEditor")}</span>
      <span class="slide-studio-table-btns">
        <button type="button" class="cinema-btn cinema-btn-secondary slide-mini-btn" data-studio-action="table-add-row">${t("slideStudio.addRow")}</button>
        <button type="button" class="cinema-btn cinema-btn-secondary slide-mini-btn" data-studio-action="table-add-col">${t("slideStudio.addCol")}</button>
      </span>
    </div>
    <div class="slide-studio-table-scroll">
      <table class="slide-studio-table-grid" data-studio-table-grid>
        <tbody>
          ${rows.map(
            (row, rIdx) => html`<tr data-studio-table-row=${rIdx}>
              ${row.map(
                (cell, cIdx) => html`<td>
                  <input
                    type="text"
                    class="slide-studio-table-cell"
                    data-table-r=${rIdx}
                    data-table-c=${cIdx}
                    .value=${String(cell ?? "")}
                  />
                </td>`,
              )}
            </tr>`,
          )}
        </tbody>
      </table>
    </div>
  </div>`;
}

function renderShapeEditor(sel: SlideElementManifest): TemplateResult {
  const sh = sel.shape || {};
  const shapeName = String(sh.shapeName || "roundRect");
  const shapes = ["roundRect", "rect", "ellipse", "diamond", "rightArrow", "chevron"];
  return html`<div class="slide-studio-type-box">
    <div class="slide-studio-label">${t("slideStudio.shapeEditor")}</div>
    <div class="slide-studio-style-row">
      <label class="slide-studio-mini-field">
        <span>${t("slideStudio.shapeKindLabel")}</span>
        <select class="slide-studio-select" data-studio-shape-name .value=${shapeName}>
          ${shapes.map((s) => html`<option value=${s} ?selected=${shapeName === s}>${s}</option>`)}
        </select>
      </label>
      <label class="slide-studio-mini-field">
        <span>${t("slideStudio.shapeFill")}</span>
        <input type="text" class="slide-studio-input" data-studio-shape-fill .value=${String(sh.fill || "")} placeholder="$primary" />
      </label>
      <label class="slide-studio-mini-field">
        <span>${t("slideStudio.shapeBorder")}</span>
        <input type="text" class="slide-studio-input" data-studio-shape-border .value=${String(sh.border || "")} placeholder="$hairline" />
      </label>
      <label class="slide-studio-mini-field">
        <span>${t("slideStudio.opacity")}</span>
        <input type="number" min="0" max="1" step="0.05" class="slide-studio-input" data-studio-shape-opacity .value=${String(sh.opacity ?? 1)} />
      </label>
    </div>
    <div class="slide-studio-field">
      <label class="slide-studio-label">${t("slideStudio.textContent")}</label>
      <input type="text" class="slide-studio-input" data-studio-shape-text .value=${String(sh.text || "")} />
    </div>
  </div>`;
}

function renderImageEditor(sel: SlideElementManifest, busy: boolean): TemplateResult {
  const im = sel.image || {};
  const fit = String(im.fit || "cover");
  return html`<div class="slide-studio-type-box">
    <div class="slide-studio-label">${t("slideStudio.imageEditor")}</div>
    <div class="slide-studio-field">
      <label class="slide-studio-label">${t("slideStudio.imageSrc")}</label>
      <input type="text" class="slide-studio-input" data-studio-img-src .value=${String(im.src || "")} />
    </div>
    <div class="slide-studio-style-row">
      <label class="slide-studio-mini-field">
        <span>${t("slideStudio.imageFit")}</span>
        <select class="slide-studio-select" data-studio-img-fit .value=${fit}>
          ${(["cover", "contain", "fill"] as const).map((k) => html`<option value=${k} ?selected=${fit === k}>${k}</option>`)}
        </select>
      </label>
      <label class="slide-studio-mini-field">
        <span>${t("slideStudio.imageRadiusLabel")}</span>
        <input type="number" min="0" max="120" step="2" class="slide-studio-input" data-studio-img-radius .value=${String(im.borderRadius ?? 0)} />
      </label>
      <label class="slide-studio-mini-field">
        <span>${t("slideStudio.opacity")}</span>
        <input type="number" min="0" max="1" step="0.05" class="slide-studio-input" data-studio-img-opacity .value=${String(im.opacity ?? 1)} />
      </label>
    </div>
    <div class="slide-studio-el-actions">
      <button
        type="button"
        class="cinema-btn cinema-btn-secondary slide-mini-btn"
        data-studio-action="refine-image-in-media"
        ?disabled=${busy || !String(im.src || "").trim()}
      >${t("slideStudio.refineInMediaStudio")}</button>
    </div>
  </div>`;
}

export function renderSlideInspectorPanel(args: {
  panel: HTMLElement;
  manifest: DeckManifest;
  page: SlidePageManifest | null;
  selectedElementId: string;
  busy: boolean;
  draftTableRows?: string[][] | null;
  onSelectElement(eid: string): void;
}): string {
  const { panel, manifest, page, busy, draftTableRows } = args;
  const isEditable = manifest.editable === true;
  if (!isEditable) {
    safeLitRender(
      html`<div class="slide-studio-readonly-note">
        <strong>${t("slideStudio.readonlyTitle")}</strong>
        <p>${t("slideStudio.readonlyDesc")}</p>
      </div>`,
      panel,
    );
    return "";
  }

  const elements = editableElements(page);
  let selectedId = args.selectedElementId;
  if (!selectedId || !elements.some((e) => e.elementId === selectedId)) {
    const firstText = elements.find((e) => typeof e.text === "string" && e.text.trim().length > 0);
    selectedId = String(firstText?.elementId || elements[0]?.elementId || "");
  }
  const sel = elements.find((e) => e.elementId === selectedId) || null;
  const selStyle = sel?.style || {};
  const colorVal = safeColorOrToken(selStyle.color) || "";
  const fontSizeVal = typeof selStyle.fontSize === "number" ? String(selStyle.fontSize) : "";
  const isBold = selStyle.bold === true;
  const isItalic = selStyle.italic === true;
  const alignVal = String(selStyle.align || "left");
  const etype = String(sel?.elementType || "");

  const notesText = String(page?.notes || "");
  const estSec = estimateSpokenSeconds(notesText);
  const pageKey = String(page?.page ?? "0");

  let bodyEditor: unknown = nothing;
  if (sel) {
    let typeSpecific: TemplateResult | typeof nothing = nothing;
    if (etype === "text" || (etype !== "shape" && etype !== "chart" && etype !== "table" && etype !== "image" && typeof sel.text === "string")) {
      typeSpecific = html`
        <div class="slide-studio-field">
          <label class="slide-studio-label">${t("slideStudio.textContent")}</label>
          <textarea class="slide-studio-textarea" rows="4" data-studio-el-text .value=${String(sel.text || "")}></textarea>
        </div>
        <div class="slide-studio-style-row">
          <label class="slide-studio-mini-field">
            <span>${t("slideStudio.fontSize")}</span>
            <input
              type="number"
              min="10"
              max="120"
              step="1"
              class="slide-studio-input"
              data-studio-el-size
              .value=${fontSizeVal}
              placeholder=${t("slideStudio.fontSizeAutoPlaceholder")}
            />
          </label>
          <label class="slide-studio-mini-field">
            <span>${t("slideStudio.color")}</span>
            <input type="text" class="slide-studio-input" data-studio-el-color .value=${colorVal} placeholder="$ink" />
          </label>
          <label class="slide-studio-mini-field">
            <span>${t("slideStudio.align")}</span>
            <select class="slide-studio-select" data-studio-el-align .value=${alignVal}>
              <option value="left" ?selected=${alignVal === "left"}>${t("slideStudio.alignLeft")}</option>
              <option value="center" ?selected=${alignVal === "center"}>${t("slideStudio.alignCenter")}</option>
              <option value="right" ?selected=${alignVal === "right"}>${t("slideStudio.alignRight")}</option>
            </select>
          </label>
          <label class="slide-studio-check">
            <input type="checkbox" data-studio-el-bold .checked=${isBold} />
            <span>${t("slideStudio.bold")}</span>
          </label>
          <label class="slide-studio-check">
            <input type="checkbox" data-studio-el-italic .checked=${isItalic} />
            <span>${t("slideStudio.italic")}</span>
          </label>
        </div>
      `;
    } else if (etype === "chart") {
      typeSpecific = renderChartEditor(sel);
    } else if (etype === "table") {
      typeSpecific = renderTableEditor(sel, draftTableRows);
    } else if (etype === "shape") {
      typeSpecific = renderShapeEditor(sel);
    } else if (etype === "image") {
      typeSpecific = renderImageEditor(sel, busy);
    }

    bodyEditor = keyed(
      `${pageKey}:${selectedId}:${etype}`,
      html`
        ${typeSpecific}
        ${renderBoundsEditor(sel.bounds)}
        <div class="slide-studio-el-actions">
          <button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="duplicate-el" ?disabled=${busy}>${t("slideStudio.duplicateEl")}</button>
          <button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="delete-el" ?disabled=${busy}>${t("slideStudio.deleteEl")}</button>
        </div>
      `,
    );
  }

  safeLitRender(
    html`
      <div class="slide-studio-add-bar">
        <span class="slide-studio-label">${t("slideStudio.addElementLabel")}</span>
        <div class="slide-studio-add-btns">
          <button type="button" class="cinema-btn cinema-btn-secondary slide-mini-btn" data-studio-action="add-el" data-el-type="text" ?disabled=${busy}>${t("slideStudio.addText")}</button>
          <button type="button" class="cinema-btn cinema-btn-secondary slide-mini-btn" data-studio-action="add-el" data-el-type="shape" ?disabled=${busy}>${t("slideStudio.addShape")}</button>
          <button type="button" class="cinema-btn cinema-btn-secondary slide-mini-btn" data-studio-action="add-el" data-el-type="table" ?disabled=${busy}>${t("slideStudio.addTable")}</button>
          <button type="button" class="cinema-btn cinema-btn-secondary slide-mini-btn" data-studio-action="add-el" data-el-type="chart" ?disabled=${busy}>${t("slideStudio.addChart")}</button>
        </div>
      </div>

      <div class="slide-studio-field">
        <label class="slide-studio-label">${t("slideStudio.selectElement")}</label>
        <select
          class="slide-studio-select"
          data-studio-el-select
          .value=${selectedId}
          @change=${(ev: Event) => args.onSelectElement((ev.currentTarget as HTMLSelectElement).value)}
        >
          ${elements.length
            ? elements.map((el) => {
                const eid = String(el.elementId || "");
                const preview = (el.text || el.chart?.title || "").trim().replace(/\s+/g, " ").slice(0, 26);
                const label = `[${el.elementType || "el"}] ${eid}${preview ? ` — ${preview}` : ""}`;
                return html`<option value=${eid} ?selected=${eid === selectedId}>${label}</option>`;
              })
            : html`<option value="">${t("slideStudio.noElements")}</option>`}
        </select>
      </div>

      ${bodyEditor}

      ${keyed(
        pageKey,
        html`<div class="slide-studio-field slide-studio-notes-field">
          <label class="slide-studio-label">${t("slideStudio.notesLabel")}</label>
          <textarea
            class="slide-studio-textarea"
            rows="3"
            data-studio-notes
            placeholder=${t("slideStudio.notesPlaceholder")}
            .value=${notesText}
            @input=${(ev: Event) => {
              const raw = (ev.currentTarget as HTMLTextAreaElement).value.trim();
              const paceEl = panel.querySelector<HTMLElement>("[data-studio-notes-pace]");
              if (paceEl) {
                paceEl.textContent = t("slideStudio.notesPaceHint", {
                  chars: String(raw.length),
                  sec: String(estimateSpokenSeconds(raw)),
                });
              }
            }}
          ></textarea>
          <span class="slide-studio-notes-pace" data-studio-notes-pace>${t("slideStudio.notesPaceHint", { chars: String(notesText.trim().length), sec: String(estSec) })}</span>
        </div>`,
      )}

      <div class="slide-studio-save-bar">
        <button type="button" class="cinema-btn cinema-btn-primary" data-studio-action="save-page" ?disabled=${busy}>${t("slideStudio.savePage")}</button>
        <button type="button" class="cinema-btn cinema-btn-secondary" data-studio-action="ai-rewrite-page">${t("slideStudio.aiRewritePage")}</button>
      </div>
    `,
    panel,
  );

  return selectedId;
}

/** Collect all dirty element & notes mutations from the live inspector DOM. */
export function collectInspectorOps(
  modal: HTMLElement,
  page: SlidePageManifest | null,
  selectedElementId: string,
): { ops: Record<string, unknown>[]; notesChanged: boolean; notesValue: string } {
  const elements = editableElements(page);
  const sel = elements.find((e) => e.elementId === selectedElementId) || null;
  const ops: Record<string, unknown>[] = [];
  const etype = String(sel?.elementType || "");

  if (sel?.elementId) {
    // 1. Bounds diff (applies to every element type)
    const bx = modal.querySelector<HTMLInputElement>('[data-studio-bound="x"]');
    const by = modal.querySelector<HTMLInputElement>('[data-studio-bound="y"]');
    const bw = modal.querySelector<HTMLInputElement>('[data-studio-bound="w"]');
    const bh = modal.querySelector<HTMLInputElement>('[data-studio-bound="h"]');
    if (bx && by && bw && bh) {
      const nextB = [Number(bx.value), Number(by.value), Number(bw.value), Number(bh.value)];
      const prevB = Array.isArray(sel.bounds) && sel.bounds.length === 4 ? sel.bounds : [0, 0, 0, 0];
      const valid = nextB.every((n) => Number.isFinite(n)) && nextB[2] > 0 && nextB[3] > 0;
      const changed = nextB.some((v, idx) => Math.abs(v - Math.round(Number(prevB[idx] || 0))) >= 1);
      if (valid && changed) {
        ops.push({ op: "set_bounds", target: sel.elementId, bounds: nextB });
      }
    }

    // 2. Type-specific diffs
    if (etype === "text" || modal.querySelector("[data-studio-el-text]")) {
      const textEl = modal.querySelector<HTMLTextAreaElement>("[data-studio-el-text]");
      const sizeEl = modal.querySelector<HTMLInputElement>("[data-studio-el-size]");
      const colorEl = modal.querySelector<HTMLInputElement>("[data-studio-el-color]");
      const alignEl = modal.querySelector<HTMLSelectElement>("[data-studio-el-align]");
      const boldEl = modal.querySelector<HTMLInputElement>("[data-studio-el-bold]");
      const italicEl = modal.querySelector<HTMLInputElement>("[data-studio-el-italic]");
      if (textEl && textEl.value !== String(sel.text || "")) {
        ops.push({ op: "set_text", target: sel.elementId, text: textEl.value });
      }
      const stylePatch: Record<string, unknown> = {};
      const prev = sel.style || {};
      if (sizeEl && sizeEl.value.trim()) {
        const fs = Number(sizeEl.value.trim());
        if (Number.isFinite(fs) && fs >= 8 && fs <= 144 && fs !== prev.fontSize) {
          stylePatch.fontSize = fs;
        }
      }
      if (colorEl) {
        const col = safeColorOrToken(colorEl.value);
        if (col && col !== safeColorOrToken(prev.color)) {
          stylePatch.color = col;
        }
      }
      if (alignEl && alignEl.value && alignEl.value !== (prev.align || "left")) {
        stylePatch.align = alignEl.value;
      }
      if (boldEl && boldEl.checked !== Boolean(prev.bold)) {
        stylePatch.bold = boldEl.checked;
      }
      if (italicEl && italicEl.checked !== Boolean(prev.italic)) {
        stylePatch.italic = italicEl.checked;
      }
      if (Object.keys(stylePatch).length > 0) {
        ops.push({ op: "set_style", target: sel.elementId, props: stylePatch });
      }
    } else if (etype === "chart") {
      const ct = modal.querySelector<HTMLSelectElement>("[data-studio-chart-type]")?.value || "column";
      const title = modal.querySelector<HTMLInputElement>("[data-studio-chart-title]")?.value || "";
      const catsRaw = modal.querySelector<HTMLInputElement>("[data-studio-chart-cats]")?.value || "";
      const seriesRaw = modal.querySelector<HTMLTextAreaElement>("[data-studio-chart-series]")?.value || "";
      const categories = catsRaw.split(",").map((s) => s.trim()).filter(Boolean);
      const series = seriesRaw
        .split(/\r?\n/)
        .map((line) => line.trim())
        .filter(Boolean)
        .map((line, idx) => {
          const sep = line.includes("：") ? "：" : ":";
          const [namePart, valsPart] = line.includes(sep) ? line.split(sep, 2) : [`Series ${idx + 1}`, line];
          const values = (valsPart || "")
            .split(",")
            .map((n) => Number(n.trim()))
            .filter((n) => Number.isFinite(n));
          return { name: namePart.trim() || `Series ${idx + 1}`, values };
        })
        .filter((s) => s.values.length > 0);
      const prev = sel.chart || {};
      const prevSer = JSON.stringify(prev.series || []);
      const nextSer = JSON.stringify(series);
      const prevCats = JSON.stringify(prev.categories || []);
      const nextCats = JSON.stringify(categories);
      if (ct !== (prev.chartType || "column") || title !== (prev.title || "") || prevCats !== nextCats || prevSer !== nextSer) {
        ops.push({
          op: "set_chart",
          target: sel.elementId,
          chart: { chartType: ct, title, categories, series },
        });
      }
    } else if (etype === "table") {
      const tableEl = modal.querySelector<HTMLTableElement>("[data-studio-table-grid]");
      if (tableEl) {
        const nextRows: string[][] = [];
        tableEl.querySelectorAll<HTMLTableRowElement>("tbody tr").forEach((tr) => {
          const rowVals: string[] = [];
          tr.querySelectorAll<HTMLInputElement>("input[data-table-r]").forEach((inp) => {
            rowVals.push(inp.value);
          });
          if (rowVals.length) nextRows.push(rowVals);
        });
        if (nextRows.length && JSON.stringify(nextRows) !== JSON.stringify(sel.table?.rows || [])) {
          ops.push({ op: "set_table", target: sel.elementId, rows: nextRows });
        }
      }
    } else if (etype === "shape") {
      const sn = modal.querySelector<HTMLSelectElement>("[data-studio-shape-name]")?.value || "";
      const fill = safeColorOrToken(modal.querySelector<HTMLInputElement>("[data-studio-shape-fill]")?.value);
      const border = modal.querySelector<HTMLInputElement>("[data-studio-shape-border]")?.value.trim() || "";
      const opVal = Number(modal.querySelector<HTMLInputElement>("[data-studio-shape-opacity]")?.value || "1");
      const txt = modal.querySelector<HTMLInputElement>("[data-studio-shape-text]")?.value ?? "";
      const prev = sel.shape || {};
      const shapePatch: Record<string, unknown> = {};
      if (sn && sn !== (prev.shapeName || "roundRect")) shapePatch.shapeName = sn;
      if (fill && fill !== (prev.fill || "")) shapePatch.fill = fill;
      if (border !== (prev.border || "")) shapePatch.border = safeColorOrToken(border) || border;
      if (Number.isFinite(opVal) && Math.abs(opVal - (prev.opacity ?? 1)) > 0.005) shapePatch.opacity = opVal;
      if (txt !== (prev.text || "")) shapePatch.text = txt;
      if (Object.keys(shapePatch).length > 0) {
        ops.push({ op: "set_shape", target: sel.elementId, shape: shapePatch });
      }
    } else if (etype === "image") {
      const src = modal.querySelector<HTMLInputElement>("[data-studio-img-src]")?.value.trim() || "";
      const fit = modal.querySelector<HTMLSelectElement>("[data-studio-img-fit]")?.value || "cover";
      const radius = Number(modal.querySelector<HTMLInputElement>("[data-studio-img-radius]")?.value || "0");
      const opVal = Number(modal.querySelector<HTMLInputElement>("[data-studio-img-opacity]")?.value || "1");
      const prev = sel.image || {};
      const imgPatch: Record<string, unknown> = {};
      if (src && src !== (prev.src || "")) imgPatch.src = src;
      if (fit !== (prev.fit || "cover")) imgPatch.fit = fit;
      if (Number.isFinite(radius) && Math.abs(radius - (prev.borderRadius ?? 0)) >= 0.5) imgPatch.borderRadius = radius;
      if (Number.isFinite(opVal) && Math.abs(opVal - (prev.opacity ?? 1)) > 0.005) imgPatch.opacity = opVal;
      if (Object.keys(imgPatch).length > 0) {
        ops.push({ op: "set_image", target: sel.elementId, image: imgPatch });
      }
    }
  }

  const notesEl = modal.querySelector<HTMLTextAreaElement>("[data-studio-notes]");
  const notesValue = notesEl ? notesEl.value : String(page?.notes || "");
  const notesChanged = Boolean(notesEl) && notesValue !== String(page?.notes || "");
  return { ops, notesChanged, notesValue };
}

export function renderThemeSwatchDotsTemplate(colors?: Record<string, string>): TemplateResult {
  const pal = colors || {};
  return html`${(["bg", "accent", "ink"] as const).map((k) => {
    const hex = safeHex(pal[k]);
    return hex ? html`<span class="slides-swatch-dot" style=${`background:${hex}`}></span>` : nothing;
  })}`;
}

export function renderThemeSwatchDots(colors?: Record<string, string>): string {
  const pal = colors || {};
  return ["bg", "accent", "ink"]
    .map((k) => {
      const hex = safeHex(pal[k]);
      return hex ? `<span class="slides-swatch-dot" style="background:${hex}"></span>` : "";
    })
    .join("");
}
