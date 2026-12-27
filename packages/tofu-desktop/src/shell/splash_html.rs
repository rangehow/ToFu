use super::*;

pub fn render_splash_html(lang: DesktopLang, version: &str, csrf_token: &str) -> String {
    let zh = lang.is_zh();
    let subtitle = if zh {
        "正在准备本地工作台"
    } else {
        "Preparing local workspace"
    };
    let step_0 = if zh {
        "准备本地运行环境"
    } else {
        "Preparing local runtime"
    };
    let step_1 = if zh {
        "初始化本地存储引擎"
    } else {
        "Initializing storage engine"
    };
    let step_2 = if zh {
        "启动本地服务"
    } else {
        "Starting local server"
    };
    let step_3 = if zh {
        "打开工作台"
    } else {
        "Opening workspace"
    };
    let ready_msg = if zh {
        "工作台已就绪，正在进入…"
    } else {
        "Workspace ready — opening now…"
    };
    let open_now_btn = if zh { "立即打开" } else { "Open Workspace" };
    let offline_msg = if zh {
        "本地服务连接已断开，正在尝试恢复或自动进入工作台…"
    } else {
        "Startup service connection lost — retrying or reopening the workspace…"
    };
    let retry_btn = if zh { "重试启动" } else { "Retry Startup" };
    let auto_port_btn = if zh {
        "自动切换空闲端口启动"
    } else {
        "Auto-Switch Free Port & Start"
    };
    let copy_diag_btn = if zh {
        "复制诊断信息"
    } else {
        "Copy Diagnostics"
    };
    let copied_label = if zh {
        "已复制到剪贴板"
    } else {
        "Copied to clipboard"
    };
    let tech_details_label = if zh {
        "技术详情与日志路径"
    } else {
        "Technical Details & Logs"
    };
    let close_btn = if zh { "关闭" } else { "Close" };
    let footer_hint = if zh {
        "本地私密运行 · 系统托盘可随时打开或退出"
    } else {
        "Running privately on your device · Accessible from the system tray"
    };

    let version_text = if version.trim().is_empty() {
        String::new()
    } else {
        format!("v{} · ", html_escape(version.trim()))
    };
    let safe_token = html_escape(csrf_token);
    let safe_lang = lang.html_lang();

    format!(
        r##"<!doctype html>
<html lang="{safe_lang}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="theme-color" content="#F1EADC" media="(prefers-color-scheme: light)">
<meta name="theme-color" content="#1C1B18" media="(prefers-color-scheme: dark)">
<title>Tofu</title>
<link rel="icon" type="image/svg+xml" href="/favicon.svg">
<style>
:root {{
  color-scheme: light;
  --bg: #F7F1E6;
  --chrome-edge: #DED2B9;
  --surface: #FFFEFA;
  --surface-muted: #F1EADC;
  --border: #DED2B9;
  --border-subtle: rgba(44, 38, 29, 0.10);
  --ink: #2C261D;
  --muted: #6A5F4C;
  --faint: #8E7F69;
  --accent: #8F5126;
  --accent-hover: #7A441F;
  --accent-soft: rgba(143, 81, 38, 0.10);
  --on-accent: #FFFEFA;
  --ok: #3B6B32;
  --ok-soft: rgba(59, 107, 50, 0.10);
  --warn-bg: rgba(143, 81, 38, 0.08);
  --warn-border: rgba(143, 81, 38, 0.22);
  --warn-ink: #7A441F;
  --err-bg: rgba(158, 72, 56, 0.07);
  --err-border: rgba(158, 72, 56, 0.24);
  --err-ink: #9E4838;
  --track: #E8DEC9;
  --code-bg: #F1EADC;
  --btn-sec-bg: #EFE7D7;
  --btn-sec-hover: #E5DAC4;
}}
@media (prefers-color-scheme: dark) {{
  :root {{
    color-scheme: dark;
    --bg: #1C1B18;
    --chrome-edge: rgba(240, 231, 216, 0.10);
    --surface: #24221F;
    --surface-muted: #2A2723;
    --border: rgba(240, 231, 216, 0.14);
    --border-subtle: rgba(240, 231, 216, 0.09);
    --ink: #F0E7D8;
    --muted: #B9AE9C;
    --faint: #8A7F6E;
    --accent: #D9C3A1;
    --accent-hover: #EED7B5;
    --accent-soft: rgba(217, 195, 161, 0.14);
    --on-accent: #1C1B18;
    --ok: #86D896;
    --ok-soft: rgba(134, 216, 150, 0.12);
    --warn-bg: rgba(226, 193, 139, 0.10);
    --warn-border: rgba(226, 193, 139, 0.26);
    --warn-ink: #E2C18B;
    --err-bg: rgba(228, 161, 147, 0.09);
    --err-border: rgba(228, 161, 147, 0.28);
    --err-ink: #E4A193;
    --track: #302D28;
    --code-bg: #181714;
    --btn-sec-bg: #2E2B26;
    --btn-sec-hover: #38342E;
  }}
}}
* {{ box-sizing: border-box; }}
html, body {{ margin: 0; padding: 0; height: 100%; overflow: hidden; }}
body {{
  min-height: 100vh;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: space-between;
  padding: 22px 26px 16px;
  background: radial-gradient(ellipse 90% 65% at 50% 0%, var(--accent-soft), transparent 72%), var(--bg);
  border-top: 1px solid var(--chrome-edge);
  color: var(--ink);
  font: 13px/1.5 "Plus Jakarta Sans", "Inter", "PingFang SC", "Microsoft YaHei UI", "Segoe UI", system-ui, -apple-system, sans-serif;
  -webkit-font-smoothing: antialiased;
  text-rendering: optimizeLegibility;
  user-select: none;
}}
body.is-error {{ overflow-y: auto; user-select: text; }}
.shell {{
  width: 100%;
  max-width: 372px;
  display: flex;
  flex-direction: column;
  flex: 1;
  justify-content: center;
}}
.hero {{
  display: flex;
  flex-direction: column;
  align-items: center;
  text-align: center;
  margin-bottom: 18px;
}}
.logo-wrap {{
  width: 52px;
  height: 52px;
  border-radius: 14px;
  background: var(--surface);
  border: 1px solid var(--border-subtle);
  box-shadow: 0 4px 14px rgba(44, 38, 29, 0.09);
  display: grid;
  place-items: center;
  margin-bottom: 12px;
}}
.logo-wrap svg {{
  width: 34px;
  height: 34px;
  animation: floatCube 2.8s ease-in-out infinite;
}}
@media (prefers-color-scheme: dark) {{
  .logo-wrap {{
    box-shadow: 0 6px 18px rgba(0, 0, 0, 0.36);
  }}
}}
body.is-error .logo-wrap svg,
body.is-ready .logo-wrap svg {{ animation: none; }}
@keyframes floatCube {{
  0%, 100% {{ transform: translateY(0px); }}
  50% {{ transform: translateY(-2.5px); }}
}}
@media (prefers-reduced-motion: reduce) {{
  .logo-wrap svg, .bar-fill::after, .step.active .dot {{ animation: none !important; }}
}}
.subtitle {{
  margin: 0;
  font-size: 14.5px;
  font-weight: 620;
  letter-spacing: -0.015em;
  color: var(--ink);
}}
.bar {{
  position: relative;
  height: 3px;
  border-radius: 999px;
  background: var(--track);
  overflow: hidden;
  margin-bottom: 14px;
}}
.bar-fill {{
  position: relative;
  height: 100%;
  width: 18%;
  border-radius: 999px;
  background: var(--accent);
  transition: width 0.42s cubic-bezier(0.22, 1, 0.36, 1), background 0.25s ease;
  overflow: hidden;
}}
.bar-fill::after {{
  content: "";
  position: absolute;
  inset: 0;
  background: linear-gradient(90deg, transparent, rgba(255,255,255,0.45), transparent);
  transform: translateX(-100%);
  animation: sheen 1.6s ease-in-out infinite;
}}
body.is-ready .bar-fill {{
  width: 100% !important;
  background: var(--ok);
}}
body.is-error .bar-fill {{
  background: var(--err-ink);
}}
@keyframes sheen {{
  100% {{ transform: translateX(100%); }}
}}
.pill {{
  display: none;
  align-items: center;
  justify-content: center;
  gap: 6px;
  padding: 6px 11px;
  margin-bottom: 12px;
  border-radius: 9px;
  font-size: 11.5px;
  font-weight: 550;
  background: var(--warn-bg);
  border: 1px solid var(--warn-border);
  color: var(--warn-ink);
  text-align: center;
}}
.pill.visible {{ display: flex; }}
.steps {{
  list-style: none;
  margin: 0;
  padding: 11px 14px;
  border-radius: 12px;
  background: var(--surface);
  border: 1px solid var(--border-subtle);
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 8px 12px;
}}
.step {{
  display: flex;
  align-items: center;
  gap: 7px;
  font-size: 12px;
  color: var(--faint);
  min-width: 0;
  transition: color 0.18s ease;
}}
.step > span:last-child {{
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}}
.step .dot {{
  width: 16px;
  height: 16px;
  border-radius: 999px;
  border: 1.5px solid var(--border);
  display: grid;
  place-items: center;
  flex-shrink: 0;
  font-size: 9.5px;
  font-weight: 700;
  transition: all 0.2s ease;
}}
.step.active {{
  color: var(--ink);
  font-weight: 560;
}}
.step.active .dot {{
  border-color: var(--accent);
  background: var(--accent-soft);
  color: var(--accent);
  animation: dotPulse 1.2s ease-in-out infinite;
}}
@keyframes dotPulse {{
  0%, 100% {{ transform: scale(1); opacity: 1; }}
  50% {{ transform: scale(0.86); opacity: 0.55; }}
}}
.step.done {{
  color: var(--muted);
}}
.step.done .dot {{
  border-color: var(--ok);
  background: var(--ok-soft);
  color: var(--ok);
}}
.detail-line {{
  margin: 10px 2px 0;
  min-height: 17px;
  font-size: 11.5px;
  color: var(--muted);
  text-align: center;
  font-variant-numeric: tabular-nums;
  word-break: break-word;
}}
.detail-elapsed {{
  color: var(--faint);
}}
body.is-ready .detail-line, body.is-error .detail-line {{ display: none; }}
.ready-panel, .error-panel {{
  display: none;
}}
body.is-ready .steps {{ display: none; }}
body.is-ready .ready-panel {{ display: block; }}
body.is-error .steps, body.is-error .bar {{ display: none; }}
body.is-error .error-panel {{ display: block; }}
.ready-box {{
  padding: 16px;
  border-radius: 14px;
  background: var(--surface);
  border: 1px solid var(--border-subtle);
  display: flex;
  flex-direction: column;
  gap: 12px;
  text-align: center;
}}
.ready-box p {{
  margin: 0;
  font-size: 13px;
  font-weight: 580;
  color: var(--ok);
}}
.error-card {{
  padding: 14px 16px;
  border-radius: 14px;
  background: var(--err-bg);
  border: 1px solid var(--err-border);
  margin-bottom: 12px;
}}
.error-card h2 {{
  margin: 0 0 6px;
  font-size: 14.5px;
  font-weight: 680;
  color: var(--err-ink);
}}
.error-card p {{
  margin: 0;
  font-size: 12.5px;
  color: var(--ink);
}}
.error-card .hint {{
  margin-top: 6px;
  font-size: 11.5px;
  color: var(--muted);
}}
.actions {{
  display: flex;
  flex-direction: column;
  gap: 8px;
}}
.actions-row {{
  display: flex;
  gap: 8px;
}}
button, a.btn {{
  appearance: none;
  border: 0;
  border-radius: 10px;
  height: 38px;
  padding: 0 14px;
  font: inherit;
  font-weight: 600;
  font-size: 13px;
  cursor: pointer;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  text-decoration: none;
  transition: background 0.15s ease, opacity 0.15s ease, transform 0.08s ease;
}}
button:active, a.btn:active {{ transform: scale(0.99); }}
.btn-primary {{
  width: 100%;
  background: var(--accent);
  color: var(--on-accent);
}}
.btn-primary:hover {{ background: var(--accent-hover); }}
.btn-secondary {{
  flex: 1;
  background: var(--btn-sec-bg);
  color: var(--ink);
}}
.btn-secondary:hover {{ background: var(--btn-sec-hover); }}
details {{
  margin-top: 12px;
  border-radius: 10px;
  background: var(--code-bg);
  border: 1px solid var(--border-subtle);
  padding: 8px 12px;
}}
summary {{
  cursor: pointer;
  font-size: 12px;
  font-weight: 560;
  color: var(--muted);
  user-select: none;
}}
pre {{
  margin: 8px 0 0;
  font: 11px/1.45 "JetBrains Mono", ui-monospace, "Cascadia Mono", Menlo, Consolas, monospace;
  color: var(--ink);
  white-space: pre-wrap;
  word-break: break-word;
  max-height: 140px;
  overflow: auto;
}}
.footer {{
  margin-top: 18px;
  font-size: 11px;
  color: var(--faint);
  text-align: center;
}}
</style>
</head>
<body>
<main class="shell">
  <div class="hero">
    <div class="logo-wrap" aria-hidden="true">{EMBEDDED_FAVICON_SVG}</div>
    <p class="subtitle" id="subtitle">{subtitle}</p>
  </div>

  <div class="bar"><div class="bar-fill" id="bar-fill"></div></div>
  <div class="pill" id="port-pill" role="status"></div>

  <ol class="steps" id="steps">
    <li class="step active" data-step="0"><span class="dot">•</span><span>{step_0}</span></li>
    <li class="step" data-step="1"><span class="dot"></span><span>{step_1}</span></li>
    <li class="step" data-step="2"><span class="dot"></span><span>{step_2}</span></li>
    <li class="step" data-step="3"><span class="dot"></span><span>{step_3}</span></li>
  </ol>
  <p class="detail-line" id="detail-line"><span id="detail-text"></span><span class="detail-elapsed" id="detail-elapsed"></span></p>

  <section class="ready-panel" id="ready-panel">
    <div class="ready-box">
      <p id="ready-msg">{ready_msg}</p>
      <a class="btn btn-primary" id="open-link" href="#">{open_now_btn}</a>
    </div>
  </section>

  <section class="error-panel" id="error-panel">
    <div class="error-card">
      <h2 id="err-title"></h2>
      <p id="err-explanation"></p>
      <p class="hint" id="err-hint"></p>
    </div>
    <div class="actions">
      <button class="btn-primary" id="btn-auto-port" style="display:none" type="button">{auto_port_btn}</button>
      <button class="btn-primary" id="btn-retry" type="button">{retry_btn}</button>
      <div class="actions-row">
        <button class="btn-secondary" id="btn-copy" type="button">{copy_diag_btn}</button>
        <button class="btn-secondary" id="btn-quit" type="button">{close_btn}</button>
      </div>
    </div>
    <details>
      <summary>{tech_details_label}</summary>
      <pre id="err-diag"></pre>
    </details>
  </section>
</main>
<footer class="footer">{version_text}{footer_hint}</footer>
<script>
(function () {{
  const TOKEN = "{safe_token}";
  const READY_MSG = {ready_msg_js};
  const OPEN_NOW_LABEL = {open_now_label};
  const COPY_LABEL = {copy_diag_js};
  const COPIED_LABEL = {copied_js};
  const SUBTITLE_DEFAULT = {subtitle_js};
  const OFFLINE_MSG = {offline_msg_js};
  const ZH_UI = (document.documentElement.lang || "").toLowerCase().indexOf("zh") === 0;
  const pct = [22, 48, 76, 94];
  let lastDiag = "";
  let navigated = false;
  let lastPhase = "";
  let phaseStartedAt = Date.now();
  let lastTargetUrl = "";
  let failCount = 0;

  const barFill = document.getElementById("bar-fill");
  const portPill = document.getElementById("port-pill");
  const subtitleEl = document.getElementById("subtitle");
  const detailText = document.getElementById("detail-text");
  const detailElapsed = document.getElementById("detail-elapsed");
  const steps = Array.from(document.querySelectorAll(".step"));
  const readyMsg = document.getElementById("ready-msg");
  const openLink = document.getElementById("open-link");
  const errTitle = document.getElementById("err-title");
  const errExp = document.getElementById("err-explanation");
  const errHint = document.getElementById("err-hint");
  const errDiag = document.getElementById("err-diag");
  const btnAutoPort = document.getElementById("btn-auto-port");
  const btnRetry = document.getElementById("btn-retry");
  const btnCopy = document.getElementById("btn-copy");
  const btnQuit = document.getElementById("btn-quit");

  async function sendAction(action) {{
    btnRetry.disabled = true;
    btnAutoPort.disabled = true;
    try {{
      await fetch("/api/action", {{
        method: "POST",
        headers: {{
          "Content-Type": "application/json",
          "X-Tofu-Splash-Token": TOKEN
        }},
        body: JSON.stringify({{ action }})
      }});
      if (action === "quit") {{
        window.close();
      }}
    }} catch (_) {{}}
    setTimeout(() => {{
      btnRetry.disabled = false;
      btnAutoPort.disabled = false;
    }}, 800);
  }}

  btnRetry.addEventListener("click", () => sendAction("retry"));
  btnAutoPort.addEventListener("click", () => sendAction("auto-port"));
  btnQuit.addEventListener("click", () => sendAction("quit"));
  btnCopy.addEventListener("click", async () => {{
    if (!lastDiag) return;
    try {{
      await navigator.clipboard.writeText(lastDiag);
    }} catch (_) {{
      const ta = document.createElement("textarea");
      ta.value = lastDiag;
      document.body.appendChild(ta);
      ta.select();
      document.execCommand("copy");
      ta.remove();
    }}
    btnCopy.textContent = COPIED_LABEL;
    setTimeout(() => {{ btnCopy.textContent = COPY_LABEL; }}, 1800);
  }});

  function updateElapsed() {{
    if (lastPhase !== "starting") return;
    const secs = Math.max(0, Math.floor((Date.now() - phaseStartedAt) / 1000));
    detailElapsed.textContent = secs >= 2
      ? (ZH_UI ? " · 已等待 " + secs + " 秒" : " · " + secs + "s elapsed")
      : "";
  }}
  setInterval(updateElapsed, 500);

  function render(state) {{
    if (state.portNotice) {{
      portPill.textContent = state.portNotice;
      portPill.classList.add("visible");
    }} else {{
      portPill.classList.remove("visible");
    }}

    if (state.phase === "starting") {{
      if (lastPhase !== "starting") {{
        phaseStartedAt = Date.now();
        lastPhase = "starting";
      }}
      document.body.classList.remove("is-ready", "is-error");
      subtitleEl.textContent = SUBTITLE_DEFAULT;
      detailText.textContent = state.detail || "";
      updateElapsed();
      const cur = Math.max(0, Math.min(3, Number(state.step || 0)));
      barFill.style.width = pct[cur] + "%";
      steps.forEach((el, idx) => {{
        el.classList.toggle("done", idx < cur);
        el.classList.toggle("active", idx === cur);
        const dot = el.querySelector(".dot");
        dot.textContent = idx < cur ? "✓" : (idx === cur ? "•" : "");
      }});
      return;
    }}

    if (state.phase === "ready") {{
      lastPhase = "ready";
      detailElapsed.textContent = "";
      document.body.classList.remove("is-error");
      document.body.classList.add("is-ready");
      if (state.targetUrl) {{
        lastTargetUrl = state.targetUrl;
        openLink.href = state.targetUrl;
      }}
      readyMsg.textContent = READY_MSG;
      subtitleEl.textContent = READY_MSG;
      if (!navigated && state.targetUrl) {{
        navigated = true;
        setTimeout(() => {{ window.location.replace(state.targetUrl); }}, 180);
        setTimeout(() => {{
          // If this document is still alive seconds later, cross-origin
          // navigation from an --app window was blocked or diverted to a
          // separate tab/window. Close the orphan splash window if possible,
          // and leave a working "Open Workspace" link instead of a dead page.
          try {{ window.close(); }} catch (_) {{}}
          document.body.classList.add("is-ready");
          subtitleEl.textContent = READY_MSG;
          openLink.textContent = OPEN_NOW_LABEL;
        }}, 3000);
      }}
      return;
    }}

    if (state.phase === "error") {{
      lastPhase = "error";
      detailElapsed.textContent = "";
      document.body.classList.remove("is-ready");
      document.body.classList.add("is-error");
      errTitle.textContent = state.errorTitle || "";
      errExp.textContent = state.errorExplanation || "";
      errHint.textContent = state.errorHint || "";
      lastDiag = state.diagnostics || state.errorRaw || "";
      errDiag.textContent = lastDiag;
      if (state.canAutoPort) {{
        btnAutoPort.style.display = "inline-flex";
        btnRetry.className = "btn-secondary";
      }} else {{
        btnAutoPort.style.display = "none";
        btnRetry.className = "btn-primary";
      }}
    }}
  }}

  async function poll() {{
    const ctrl = new AbortController();
    const timer = setTimeout(() => {{ ctrl.abort(); }}, 3000);
    let delay = 220;
    try {{
      const res = await fetch("/status.json", {{ cache: "no-store", signal: ctrl.signal }});
      if (res.ok) {{
        const data = await res.json();
        failCount = 0;
        render(data);
        if (data.phase === "ready") {{
          return;
        }}
      }} else {{
        failCount += 1;
      }}
    }} catch (_) {{
      failCount += 1;
    }} finally {{
      clearTimeout(timer);
    }}
    if (failCount >= 30) {{
      if (lastTargetUrl) {{
        window.location.replace(lastTargetUrl);
        return;
      }}
      detailText.textContent = OFFLINE_MSG;
      detailElapsed.textContent = "";
      delay = 1500;
    }} else if (failCount > 10) {{
      delay = 1000;
    }}
    setTimeout(poll, delay);
  }}
  window.addEventListener("pageshow", (ev) => {{
    if (ev.persisted && lastTargetUrl) {{
      window.location.replace(lastTargetUrl);
    }}
  }});
  poll();
}})();
</script>
</body>
</html>"##,
        ready_msg_js = serde_json::to_string(ready_msg).unwrap_or_else(|_| "\"\"".into()),
        open_now_label = serde_json::to_string(open_now_btn).unwrap_or_else(|_| "\"\"".into()),
        copy_diag_js = serde_json::to_string(copy_diag_btn).unwrap_or_else(|_| "\"\"".into()),
        copied_js = serde_json::to_string(copied_label).unwrap_or_else(|_| "\"\"".into()),
        subtitle_js = serde_json::to_string(subtitle).unwrap_or_else(|_| "\"\"".into()),
        offline_msg_js = serde_json::to_string(offline_msg).unwrap_or_else(|_| "\"\"".into()),
    )
}
