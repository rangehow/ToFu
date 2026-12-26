use super::*;

pub fn render_join_html(
    lang: DesktopLang,
    version: &str,
    target: &ParsedJoinTarget,
    csrf_token: &str,
) -> String {
    let zh = lang.is_zh();
    let heading = if zh {
        "将本机融入服务器资源网络"
    } else {
        "Join Server Resource Network"
    };
    let subtitle = if zh {
        "确认后，本机将作为节点自动上报硬件与工具链，与该服务器无缝协同。"
    } else {
        "Once confirmed, this computer joins the server's Resource Fabric and shares its hardware & toolchains."
    };
    let target_label = if zh {
        "目标服务器"
    } else {
        "Target Home Server"
    };
    let preset_heading = if zh {
        "能力授权档位"
    } else {
        "Capability Preset"
    };
    let preset_full_title = if zh {
        "完整协同（推荐）"
    } else {
        "Full Collaboration (recommended)"
    };
    let preset_full_desc = if zh {
        "允许读写授权目录、执行命令、桌面控制与网络中继。"
    } else {
        "Allow file edits, commands, desktop GUI control, and network egress."
    };
    let preset_dev_title = if zh {
        "开发者模式（读 + 写 + 执行）"
    } else {
        "Developer (read + write + exec)"
    };
    let preset_dev_desc = if zh {
        "允许读写授权目录和运行构建/命令，不开启桌面 GUI 与网络中继。"
    } else {
        "Allow reading/editing shared folders and running commands without GUI or egress."
    };
    let preset_ro_title = if zh { "仅只读" } else { "Read-Only" };
    let preset_ro_desc = if zh {
        "仅允许浏览授权目录与读取系统信息，拒绝所有写入与执行。"
    } else {
        "Only allow inspecting shared folders and system info; refuse writes and commands."
    };
    let share_label = if zh {
        "共享目录路径（可选）"
    } else {
        "Shared Folder Path (optional)"
    };
    let share_placeholder = if zh {
        "例如 ~/Projects（留空则稍后在托盘配置）"
    } else {
        "e.g. ~/Projects (leave blank to configure later in tray)"
    };
    let warn_perm_prefix = if zh {
        "权限未能自动写入："
    } else {
        "Permissions were not applied automatically: "
    };
    let warn_auto_prefix = if zh {
        "开机自启未能自动启用："
    } else {
        "Login autostart was not enabled: "
    };
    let warn_share_prefix = if zh {
        "共享目录未能自动添加："
    } else {
        "Shared folder was not added: "
    };
    let auto_title = if zh {
        "开机自动上线"
    } else {
        "Start automatically at login"
    };
    let auto_desc = if zh {
        "系统启动后在托盘静默重连，保持本机与服务器始终作为一个整体。"
    } else {
        "Reconnect quietly in the system tray on boot so this machine stays seamlessly connected."
    };
    let bg_title = if zh {
        "立即保持后台常驻"
    } else {
        "Keep background service active"
    };
    let bg_desc = if zh {
        "若后台节点尚未启动，自动在系统托盘拉起连接。"
    } else {
        "Ensure the background node stays running in your system tray."
    };
    let join_btn = if zh {
        "立即融入资源网络"
    } else {
        "Join Resource Network"
    };
    let joining_btn = if zh {
        "正在配对连接…"
    } else {
        "Connecting…"
    };
    let cancel_btn = if zh { "取消" } else { "Cancel" };
    let done_btn = if zh {
        "完成并关闭"
    } else {
        "Done & Close"
    };
    let retry_btn = if zh { "重试连接" } else { "Retry" };
    let fp_label = if zh {
        "设备核对指纹"
    } else {
        "Device Fingerprint"
    };
    let joined_title = if zh {
        "已发起接入，等待服务器确认"
    } else {
        "Connected — Confirm on Server"
    };
    let joined_hint = if zh {
        "请回到刚才打开的服务器页面核对上方指纹并点击「确认」，随后本机即刻融入资源网络。"
    } else {
        "Return to your server browser tab, verify this fingerprint, and click Confirm to finish."
    };
    let via_note = if target.via_candidates.is_empty() {
        String::new()
    } else {
        let joined = html_escape(&target.via_candidates.join(", "));
        if zh {
            format!("<div class=\"server-via\">直连候选：{joined}</div>")
        } else {
            format!("<div class=\"server-via\">Direct route: {joined}</div>")
        }
    };
    let safe_server = html_escape(&target.server_url);
    let safe_token = html_escape(csrf_token);
    let safe_lang = lang.html_lang();
    let version_text = if version.trim().is_empty() {
        String::new()
    } else {
        format!("v{} · ", html_escape(version.trim()))
    };
    let footer_hint = if zh {
        "单次有效配对 · 随时可在系统托盘退出或调整权限"
    } else {
        "One-time pairing · Adjust permissions or leave anytime from the tray"
    };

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
  --surface: #FFFEFA;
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
  --err-bg: rgba(158, 72, 56, 0.08);
  --err-border: rgba(158, 72, 56, 0.24);
  --err-ink: #9E4838;
  --btn-sec-bg: #EFE7D7;
  --btn-sec-hover: #E5DAC4;
}}
@media (prefers-color-scheme: dark) {{
  :root {{
    color-scheme: dark;
    --bg: #1C1B18;
    --surface: #24221F;
    --border: rgba(240, 231, 216, 0.14);
    --border-subtle: rgba(240, 231, 216, 0.09);
    --ink: #F0E7D8;
    --muted: #B9AE9C;
    --faint: #8E8372;
    --accent: #D9C3A1;
    --accent-hover: #E8D7BC;
    --accent-soft: rgba(217, 195, 161, 0.12);
    --on-accent: #1C1B18;
    --ok: #88B87E;
    --ok-soft: rgba(136, 184, 126, 0.12);
    --err-bg: rgba(226, 134, 118, 0.10);
    --err-border: rgba(226, 134, 118, 0.26);
    --err-ink: #E6A092;
    --btn-sec-bg: rgba(240, 231, 216, 0.08);
    --btn-sec-hover: rgba(240, 231, 216, 0.14);
  }}
}}
* {{ box-sizing: border-box; }}
html, body {{
  margin: 0;
  min-height: 100vh;
  background: var(--bg);
  color: var(--ink);
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC",
    "Microsoft YaHei UI", "Hiragino Sans GB", sans-serif;
  -webkit-font-smoothing: antialiased;
}}
body {{
  display: flex;
  flex-direction: column;
  justify-content: space-between;
  padding: 18px 24px 14px;
  border-top: 1px solid var(--border);
}}
.shell {{
  width: 100%;
  max-width: 420px;
  margin: auto;
  display: flex;
  flex-direction: column;
  gap: 13px;
}}
.brand {{
  display: flex;
  flex-direction: column;
  align-items: center;
  text-align: center;
  gap: 8px;
}}
.logo {{
  width: 40px;
  height: 40px;
  border-radius: 10px;
  overflow: hidden;
  border: 1px solid var(--border-subtle);
}}
.logo svg {{ width: 100%; height: 100%; display: block; }}
h1 {{
  margin: 0;
  font-size: 16px;
  font-weight: 600;
  letter-spacing: -0.01em;
}}
.subtitle {{
  margin: 0;
  font-size: 12.5px;
  line-height: 1.5;
  color: var(--muted);
}}
.server-box {{
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 10px 12px;
}}
.server-label {{
  font-size: 11px;
  color: var(--faint);
  margin-bottom: 3px;
}}
.server-url {{
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 12.5px;
  font-weight: 600;
  word-break: break-all;
}}
.server-via {{
  margin-top: 4px;
  font-size: 11px;
  color: var(--muted);
  word-break: break-all;
}}
.options {{
  display: flex;
  flex-direction: column;
  gap: 10px;
}}
.opt {{
  display: flex;
  align-items: flex-start;
  gap: 10px;
  padding: 9px 11px;
  border-radius: 10px;
  border: 1px solid var(--border-subtle);
  background: var(--surface);
  cursor: pointer;
}}
.opt input {{
  margin: 3px 0 0;
  accent-color: var(--accent);
  width: 15px;
  height: 15px;
  flex: none;
}}
.opt-title {{
  font-size: 13px;
  font-weight: 500;
  line-height: 1.35;
}}
.opt-desc {{
  margin-top: 2px;
  font-size: 11.5px;
  line-height: 1.45;
  color: var(--muted);
}}
.actions {{
  display: flex;
  flex-direction: column;
  gap: 8px;
}}
button {{
  border: none;
  border-radius: 8px;
  padding: 10px 14px;
  font-size: 13px;
  font-weight: 500;
  cursor: pointer;
  transition: background .15s ease, opacity .15s ease;
  font-family: inherit;
}}
button:disabled {{ opacity: 0.6; cursor: wait; }}
.btn-primary {{
  background: var(--accent);
  color: var(--on-accent);
}}
.btn-primary:hover:not(:disabled) {{ background: var(--accent-hover); }}
.btn-secondary {{
  background: var(--btn-sec-bg);
  color: var(--ink);
}}
.btn-secondary:hover:not(:disabled) {{ background: var(--btn-sec-hover); }}
.status-panel {{
  display: none;
  flex-direction: column;
  gap: 12px;
}}
.status-panel.active {{ display: flex; }}
.err-box {{
  background: var(--err-bg);
  border: 1px solid var(--err-border);
  border-radius: 10px;
  padding: 12px 13px;
  font-size: 12.5px;
  line-height: 1.5;
  color: var(--err-ink);
}}
.warn-box {{
  background: var(--err-bg);
  border: 1px solid var(--err-border);
  border-radius: 10px;
  padding: 10px 12px;
  font-size: 12px;
  line-height: 1.45;
  color: var(--err-ink);
  text-align: left;
  width: 100%;
}}
.preset-group {{
  display: flex;
  flex-direction: column;
  gap: 6px;
}}
.field-label {{
  font-size: 11.5px;
  font-weight: 600;
  color: var(--muted);
}}
.text-input {{
  width: 100%;
  border-radius: 8px;
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--ink);
  padding: 8px 10px;
  font-size: 12.5px;
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
}}
.ok-card {{
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 12px;
  padding: 16px 14px;
  text-align: center;
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 8px;
}}
.ok-badge {{
  width: 34px;
  height: 34px;
  border-radius: 50%;
  background: var(--ok-soft);
  color: var(--ok);
  display: flex;
  align-items: center;
  justify-content: center;
  font-size: 17px;
  font-weight: 700;
}}
.fp-label {{
  font-size: 11px;
  color: var(--faint);
  margin-top: 2px;
}}
.fp-code {{
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 20px;
  font-weight: 700;
  letter-spacing: 0.08em;
  padding: 6px 14px;
  border-radius: 8px;
  background: var(--accent-soft);
  color: var(--accent);
}}
.ok-hint {{
  margin: 0;
  font-size: 12.5px;
  line-height: 1.5;
  color: var(--muted);
}}
.footer {{
  margin-top: 14px;
  text-align: center;
  font-size: 11px;
  color: var(--faint);
}}
</style>
</head>
<body>
<main class="shell">
  <header class="brand">
    <div class="logo" aria-hidden="true">{EMBEDDED_FAVICON_SVG}</div>
    <h1>{heading}</h1>
    <p class="subtitle">{subtitle}</p>
  </header>

  <section class="server-box">
    <div class="server-label">{target_label}</div>
    <div class="server-url">{safe_server}</div>
    {via_note}
  </section>

  <section id="confirm-panel" class="status-panel active">
    <div class="options">
      <div class="preset-group">
        <div class="field-label">{preset_heading}</div>
        <label class="opt">
          <input name="opt-preset" type="radio" value="full" checked>
          <div>
            <div class="opt-title">{preset_full_title}</div>
            <div class="opt-desc">{preset_full_desc}</div>
          </div>
        </label>
        <label class="opt">
          <input name="opt-preset" type="radio" value="developer">
          <div>
            <div class="opt-title">{preset_dev_title}</div>
            <div class="opt-desc">{preset_dev_desc}</div>
          </div>
        </label>
        <label class="opt">
          <input name="opt-preset" type="radio" value="read_only">
          <div>
            <div class="opt-title">{preset_ro_title}</div>
            <div class="opt-desc">{preset_ro_desc}</div>
          </div>
        </label>
      </div>
      <div class="preset-group">
        <label class="field-label" for="opt-share-folder">{share_label}</label>
        <input id="opt-share-folder" class="text-input" type="text" placeholder="{share_placeholder}">
      </div>
      <label class="opt">
        <input id="opt-autostart" type="checkbox" checked>
        <div>
          <div class="opt-title">{auto_title}</div>
          <div class="opt-desc">{auto_desc}</div>
        </div>
      </label>
      <label class="opt">
        <input id="opt-bg" type="checkbox" checked>
        <div>
          <div class="opt-title">{bg_title}</div>
          <div class="opt-desc">{bg_desc}</div>
        </div>
      </label>
    </div>
    <div id="err-box" class="err-box" style="display:none"></div>
    <div class="actions">
      <button id="btn-join" class="btn-primary" type="button">{join_btn}</button>
      <button id="btn-cancel" class="btn-secondary" type="button">{cancel_btn}</button>
    </div>
  </section>

  <section id="joined-panel" class="status-panel">
    <div class="ok-card">
      <div class="ok-badge" aria-hidden="true">&#x2713;</div>
      <div style="font-size:14px;font-weight:600">{joined_title}</div>
      <div class="fp-label" id="fp-label">{fp_label}</div>
      <div class="fp-code" id="fp-code"></div>
      <p class="ok-hint">{joined_hint}</p>
      <div id="joined-warnings" class="warn-box" style="display:none"></div>
    </div>
    <div class="actions">
      <button id="btn-done" class="btn-primary" type="button">{done_btn}</button>
    </div>
  </section>
</main>
<footer class="footer">{version_text}{footer_hint}</footer>
<script>
(function () {{
  const TOKEN = "{safe_token}";
  const JOIN_LABEL = {join_btn_js};
  const JOINING_LABEL = {joining_btn_js};
  const RETRY_LABEL = {retry_btn_js};
  const WARN_PERM = {warn_perm_js};
  const WARN_AUTO = {warn_auto_js};
  const WARN_SHARE = {warn_share_js};
  const confirmPanel = document.getElementById("confirm-panel");
  const joinedPanel = document.getElementById("joined-panel");
  const errBox = document.getElementById("err-box");
  const warnBox = document.getElementById("joined-warnings");
  const btnJoin = document.getElementById("btn-join");
  const btnCancel = document.getElementById("btn-cancel");
  const btnDone = document.getElementById("btn-done");
  const fpLabel = document.getElementById("fp-label");
  const fpCode = document.getElementById("fp-code");
  let polling = false;
  let wantAutostart = true;

  async function postAction(payload) {{
    await fetch("/action", {{
      method: "POST",
      headers: {{ "Content-Type": "application/json", "X-Tofu-Token": TOKEN }},
      body: JSON.stringify(payload)
    }});
  }}

  async function closeWindow() {{
    try {{ await postAction({{ action: "close" }}); }} catch (_) {{}}
    window.close();
  }}

  btnCancel.addEventListener("click", closeWindow);
  btnDone.addEventListener("click", closeWindow);
  btnJoin.addEventListener("click", async () => {{
    btnJoin.disabled = true;
    btnJoin.textContent = JOINING_LABEL;
    errBox.style.display = "none";
    const chosen = document.querySelector('input[name="opt-preset"]:checked');
    const preset = chosen ? chosen.value : "full";
    const shareFolder = (document.getElementById("opt-share-folder").value || "").trim();
    wantAutostart = document.getElementById("opt-autostart").checked;
    try {{
      await postAction({{
        action: "join",
        preset: preset,
        fullPermissions: preset === "full",
        shareFolder: shareFolder,
        autostart: wantAutostart,
        startBackground: document.getElementById("opt-bg").checked
      }});
      if (!polling) {{
        polling = true;
        poll();
      }}
    }} catch (_) {{
      btnJoin.disabled = false;
      btnJoin.textContent = RETRY_LABEL;
    }}
  }});

  async function poll() {{
    try {{
      const res = await fetch("/status", {{ cache: "no-store" }});
      if (!res.ok) return;
      const st = await res.json();
      if (st.phase === "joined") {{
        confirmPanel.classList.remove("active");
        joinedPanel.classList.add("active");
        const r = st.result || {{}};
        const fp = r.fingerprint || "";
        if (fp) {{
          fpLabel.style.display = "";
          fpCode.style.display = "";
          fpCode.textContent = fp;
        }} else {{
          fpLabel.style.display = "none";
          fpCode.style.display = "none";
        }}
        const warnings = [];
        if (r.permissionsApplied === false) {{
          warnings.push(WARN_PERM + (r.permissionsNote || "unknown error"));
        }}
        if (r.shareRootApplied === false) {{
          warnings.push(WARN_SHARE + (r.shareRootNote || "invalid directory"));
        }}
        if (wantAutostart && r.autostartApplied === false) {{
          warnings.push(WARN_AUTO + (r.autostartNote || "unavailable"));
        }}
        if (warnings.length > 0) {{
          warnBox.textContent = warnings.join("\n");
          warnBox.style.display = "";
        }} else {{
          warnBox.style.display = "none";
        }}
        polling = false;
        return;
      }}
      if (st.phase === "error") {{
        btnJoin.disabled = false;
        btnJoin.textContent = RETRY_LABEL;
        errBox.textContent = st.error || "Pairing failed";
        errBox.style.display = "";
        polling = false;
        return;
      }}
      if (st.phase === "joining") {{
        btnJoin.disabled = true;
        btnJoin.textContent = JOINING_LABEL;
      }} else {{
        btnJoin.disabled = false;
        btnJoin.textContent = JOIN_LABEL;
      }}
    }} catch (_) {{}}
    setTimeout(poll, 220);
  }}
}})();
</script>
</body>
</html>"##,
        join_btn_js = serde_json::to_string(join_btn).unwrap_or_else(|_| "\"Join\"".into()),
        joining_btn_js =
            serde_json::to_string(joining_btn).unwrap_or_else(|_| "\"Connecting\"".into()),
        retry_btn_js = serde_json::to_string(retry_btn).unwrap_or_else(|_| "\"Retry\"".into()),
        warn_perm_js =
            serde_json::to_string(warn_perm_prefix).unwrap_or_else(|_| "\"Permissions: \"".into()),
        warn_auto_js =
            serde_json::to_string(warn_auto_prefix).unwrap_or_else(|_| "\"Autostart: \"".into()),
        warn_share_js = serde_json::to_string(warn_share_prefix)
            .unwrap_or_else(|_| "\"Shared folder: \"".into()),
    )
}
