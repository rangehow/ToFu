/* ═══════════════════════════════════════════════════════════
   trading/reconcile.js — Target Portfolio vs Actual Holdings
   real-time reconciliation & adoption tracking (REDESIGN.md §2)

   Three invariants:
   1. AN EMPTY PLAN MUST EXPLAIN ITSELF via `skipped[]` gates.
   2. ADOPTION CAPTURE TAKES REAL FILL NUMBERS (actual_price, actual_shares)
      via an inline fill capture panel so slippage (bps) is measurable.
   3. PRICES ARE LABELLED AS ESTIMATES whenever not live intraday quotes.
   ═══════════════════════════════════════════════════════════ */
(function (F) {
  "use strict";

  var $ = F._$;

  var GATE_LABEL = {
    deadband: "免交易带",
    min_ticket: "低于最小票",
    min_ticket_after_lot: "取整后低于最小票",
    in_flight: "有在途份额",
    below_one_lot: "不足一手",
    price_missing: "无可用价格",
  };

  var DRIFT_STATUS_LABEL = {
    aligned: "已对齐",
    underweight: "低配",
    overweight: "超配",
    untargeted: "未设目标",
    unpriced: "缺价格",
  };

  var ACTION_STATUS_LABEL = {
    done: "已执行",
    skipped: "已跳过",
    expired: "已过期",
    pending: "待处理",
  };

  F._reconcile = { plan: null, adoption: null, activeFillSymbol: null };

  // ── Theme switcher synced with host localStorage('claude_ui_theme') ──
  F.cycleTheme = function () {
    var order = ["tofu", "light", "dark"];
    var cur = document.documentElement.getAttribute("data-theme") || "tofu";
    var next = order[(order.indexOf(cur) + 1) % order.length];
    document.documentElement.setAttribute("data-theme", next);
    try { localStorage.setItem("claude_ui_theme", next); } catch (e) {}
    var names = { tofu: "豆腐纸感", light: "浅色主题", dark: "深色主题" };
    if (F.toast) F.toast("已切换为" + (names[next] || next), "info");
  };

  // ── Summary Strip ────────────────────────────────────────

  function renderSummary(plan, adoption) {
    var host = $("recSummaryStrip");
    if (!host || !plan) return;
    var rateText = adoption && adoption.follow_through_rate != null
      ? F.fmtNum(adoption.follow_through_rate, 1) + "%"
      : "--";
    var slipText = adoption && adoption.avg_slippage_bps != null
      ? (adoption.avg_slippage_bps >= 0 ? "+" : "") + F.fmtNum(adoption.avg_slippage_bps, 1) + " bps"
      : "暂无成交滑点";
    var cashDrift = plan.cash_drift_pct || 0;
    host.innerHTML =
      '<div class="rec-stat-card">' +
        '<div class="rec-stat-label">总权益（估算）</div>' +
        '<div class="rec-stat-value">¥' + F.fmtNum(plan.total_equity) + "</div>" +
        '<div class="rec-stat-sub">持仓 ¥' + F.fmtNum(plan.holdings_value) + " · 现金 ¥" + F.fmtNum(plan.cash) + "</div>" +
      "</div>" +
      '<div class="rec-stat-card">' +
        '<div class="rec-stat-label">实际现金 vs 目标现金</div>' +
        '<div class="rec-stat-value">' + F.fmtNum(plan.actual_cash_weight, 1) + "% / " + F.fmtNum(plan.implied_cash_weight, 1) + "%</div>" +
        '<div class="rec-stat-sub">现金偏离 ' + (cashDrift >= 0 ? "+" : "") + F.fmtNum(cashDrift, 1) + "%</div>" +
      "</div>" +
      '<div class="rec-stat-card">' +
        '<div class="rec-stat-label">已批准目标仓位</div>' +
        '<div class="rec-stat-value">' + F.fmtNum(plan.approved_weight_sum, 1) + "%</div>" +
        '<div class="rec-stat-sub">今日建议操作 ' + ((plan.actions && plan.actions.length) || 0) + " 笔</div>" +
      "</div>" +
      '<div class="rec-stat-card">' +
        '<div class="rec-stat-label">建议采纳率 / 均滑点</div>' +
        '<div class="rec-stat-value">' + rateText + "</div>" +
        '<div class="rec-stat-sub">' + F.escHtml(slipText) + "</div>" +
      "</div>";
  }

  // ── Plan & Drift Table ───────────────────────────────────

  F.loadReconcile = function () {
    var host = $("recPlanBody");
    if (!host) return;
    host.innerHTML = '<div class="rec-loading">正在按当前持仓重新计算…</div>';

    return F.api("/reconcile/plan")
      .then(function (data) {
        F._reconcile.plan = data;
        F._reconcile.activeFillSymbol = null;
        renderSummary(data, F._reconcile.adoption);
        renderPlan(data);
        renderDriftTable(data);
        return data;
      })
      .catch(function (e) {
        console.warn("[Reconcile] plan load failed:", e && e.message);
        host.innerHTML =
          '<div class="rec-empty"><div class="rec-empty-title">无法获取计划</div>' +
          '<div class="rec-empty-note">' +
          F.escHtml((e && e.message) || "请求失败") +
          "</div></div>";
      });
  };

  function renderPlan(data) {
    var host = $("recPlanBody");
    if (!host) return;

    var actions = (data && data.actions) || [];
    var skipped = (data && data.skipped) || [];
    var html = "";

    if (data && data.is_estimate) {
      html +=
        '<div class="rec-estimate-banner" id="recEstimateBanner">' +
        '<span class="rec-estimate-icon">≈</span>' +
        F.escHtml(data.estimate_note || "估算（基于上一交易日收盘/净值），非实时") +
        "</div>";
    }

    if (actions.length) {
      html += '<div class="rec-section-title">今日建议操作（先卖后买 · 按偏离度排序）</div>';
      html += '<div class="rec-action-list">';
      actions.forEach(function (a) {
        html += renderAction(a, data.plan_date);
      });
      html += "</div>";
    } else {
      var noTargets = !(data && data.approved_weight_sum > 0);
      html +=
        '<div class="rec-empty"><div class="rec-empty-title">' +
        (noTargets ? "请先设定并批准目标组合" : "今天无需操作") +
        '</div><div class="rec-empty-note">' +
        (noTargets
          ? "在下方「目标组合」中添加标的权重并批准后，系统将根据你的实际持仓与可用现金实时计算调仓清单。"
          : "当前持仓与目标的偏离都没有超过阈值。漏看几天也没关系 —— 这个清单每次打开都会用最新持仓重算。") +
        "</div></div>";
    }

    if (skipped.length) {
      html += '<details class="rec-skipped" id="recSkippedBlock">';
      html +=
        '<summary class="rec-skipped-summary">为什么其它标的没有出现（' +
        skipped.length +
        "）</summary>";
      html += '<ul class="rec-skipped-list">';
      skipped.forEach(function (s) {
        var label = GATE_LABEL[s.gate] || s.gate || "未知";
        html +=
          '<li class="rec-skipped-item" data-gate="' +
          F.escHtml(s.gate || "") +
          '"><span class="rec-skipped-symbol">' +
          F.escHtml(s.symbol || "") +
          '</span><span class="rec-skipped-gate">' +
          F.escHtml(label) +
          '</span><span class="rec-skipped-note">' +
          F.escHtml(s.note || "") +
          "</span></li>";
      });
      html += "</ul></details>";
    }

    host.innerHTML = html;
  }

  function renderAction(a, planDate) {
    var sideCls = a.side === "buy" ? "buy" : "sell";
    var sideText = a.side === "buy" ? "买入" : "卖出";
    var isEditing = F._reconcile.activeFillSymbol === a.symbol;
    var symEsc = F.escHtml(a.symbol);
    var dateEsc = F.escHtml(planDate || "");
    return (
      '<div class="rec-action-card" data-symbol="' + symEsc + '" data-side="' + F.escHtml(a.side) + '">' +
        '<div class="rec-action">' +
          '<div class="rec-action-main">' +
            '<div class="rec-action-head">' +
              '<span class="rec-side ' + sideCls + '">' + sideText + "</span>" +
              '<span class="rec-symbol">' + symEsc + "</span>" +
              (a.asset_name && a.asset_name !== a.symbol
                ? '<span class="rec-asset-name">' + F.escHtml(a.asset_name) + "</span>"
                : "") +
            "</div>" +
            '<div class="rec-action-detail">' +
              F.fmtNum(a.shares, 0) + " 份 · ¥" + F.fmtNum(a.amount) +
              '<span class="rec-price">（估算价 ¥' + F.fmtNum(a.price, 4) + "）</span>" +
            "</div>" +
            '<div class="rec-action-reason">' + F.escHtml(a.reason || "") + "</div>" +
          "</div>" +
          '<div class="rec-action-actions">' +
            '<button type="button" class="btn-done" onclick="TradingApp.openFillCapture(\'' + symEsc + '\')">已执行</button>' +
            '<button type="button" class="btn-skip" onclick="TradingApp.markAction(\'' + dateEsc + "','" + symEsc + "','skipped')\">跳过</button>" +
          "</div>" +
        "</div>" +
        (isEditing
          ? '<form class="rec-fill-form" onsubmit="TradingApp.submitFillCapture(event,\'' + dateEsc + "','" + symEsc + '\')">' +
              '<div class="rec-fill-field"><label>实际成交价 (¥)</label>' +
                '<input type="number" step="0.0001" min="0.0001" name="actual_price" value="' + F.escHtml(String(a.price || "")) + '" required></div>' +
              '<div class="rec-fill-field"><label>实际成交份数</label>' +
                '<input type="number" step="1" min="0.0001" name="actual_shares" value="' + F.escHtml(String(a.shares || "")) + '" required></div>' +
              '<div class="rec-fill-field"><label>备注（可选）</label>' +
                '<input type="text" name="note" placeholder="如：盘中分批成交"></div>' +
              '<button type="submit" class="btn btn-sm btn-primary">确认记录成交</button>' +
              '<button type="button" class="btn btn-sm btn-outline" onclick="TradingApp.openFillCapture(null)">取消</button>' +
            "</form>"
          : "") +
      "</div>"
    );
  }

  function renderDriftTable(data) {
    var host = $("recDriftBody");
    if (!host) return;
    var rows = (data && data.positions) || [];
    if (!rows.length) {
      host.innerHTML =
        '<div class="rec-empty"><div class="rec-empty-title">暂无持仓或目标对比数据</div>' +
        '<div class="rec-empty-note">录入持仓并批准目标组合后，这里会展示每个标的的实际占比、目标占比和偏离度。</div></div>';
      return;
    }
    var html =
      '<div class="table-wrap"><table class="data-table" id="recDriftTable"><thead><tr>' +
      "<th>标的</th><th>当前市值</th><th>实际占比</th><th>目标占比</th><th>偏离</th><th>状态</th>" +
      "</tr></thead><tbody>";
    rows.forEach(function (r) {
      var driftSign = r.drift_pct > 0 ? "+" : "";
      var label = DRIFT_STATUS_LABEL[r.status] || r.status;
      html +=
        "<tr>" +
        '<td data-label="标的" class="cell-primary"><span class="rec-symbol">' + F.escHtml(r.symbol) + "</span>" +
          (r.asset_name && r.asset_name !== r.symbol ? ' <span class="rec-asset-name">' + F.escHtml(r.asset_name) + "</span>" : "") +
        "</td>" +
        '<td data-label="当前市值">¥' + F.fmtNum(r.market_value) + "</td>" +
        '<td data-label="实际占比">' + F.fmtNum(r.current_weight_pct, 1) + "%</td>" +
        '<td data-label="目标占比">' + F.fmtNum(r.target_weight_pct, 1) + "%</td>" +
        '<td data-label="偏离">' + driftSign + F.fmtNum(r.drift_pct, 1) + "%</td>" +
        '<td data-label="状态"><span class="rec-drift-pill rec-drift-pill--' + F.escHtml(r.status) + '">' + F.escHtml(label) + "</span></td>" +
        "</tr>";
    });
    html += "</tbody></table></div>";
    host.innerHTML = html;
  }

  // ── Adoption capture (inline numeric form, zero window.prompt) ──

  F.openFillCapture = function (symbol) {
    F._reconcile.activeFillSymbol = symbol || null;
    if (F._reconcile.plan) renderPlan(F._reconcile.plan);
  };

  F.submitFillCapture = function (event, planDate, symbol) {
    if (event && event.preventDefault) event.preventDefault();
    var form = event && event.target;
    var px = form && form.elements && form.elements.actual_price ? parseFloat(form.elements.actual_price.value) : 0;
    var sh = form && form.elements && form.elements.actual_shares ? parseFloat(form.elements.actual_shares.value) : 0;
    var note = form && form.elements && form.elements.note ? String(form.elements.note.value || "").trim() : "";
    return F.markAction(planDate, symbol, "done", {
      actual_price: px,
      actual_shares: sh,
      note: note,
    });
  };

  F.markAction = function (planDate, symbol, status, fill) {
    var plan = F._reconcile.plan || {};
    var advised = ((plan.actions || []).filter(function (a) {
      return a.symbol === symbol;
    })[0]) || {};

    var body = {
      status: status,
      side: advised.side || "",
      advised_price: advised.price || 0,
      advised_shares: advised.shares || 0,
      advised_amount: advised.amount || 0,
    };

    if (status === "done") {
      body.actual_price = (fill && fill.actual_price) || advised.price || 0;
      body.actual_shares = (fill && fill.actual_shares) || advised.shares || 0;
      if (fill && fill.note) body.note = fill.note;
    }

    return F.api(
      "/reconcile/action/" + encodeURIComponent(planDate) + "/" +
        encodeURIComponent(symbol) + "/status",
      { method: "POST", body: body }
    )
      .then(function (resp) {
        F._reconcile.activeFillSymbol = null;
        if (resp && resp.adoption) {
          F._reconcile.adoption = resp.adoption;
          renderAdoption(resp.adoption);
        }
        F.toast(status === "done" ? "已记录真实成交与滑点" : "已记录跳过", "success");
        return Promise.all([F.loadReconcile(), F.loadAdoption()]);
      })
      .catch(function (e) {
        console.warn("[Reconcile] status write failed:", e && e.message);
        F.toast("记录失败：" + ((e && e.message) || "未知错误"), "error");
      });
  };

  // ── Targets: AI proposes or owner defines, owner approves ──

  F.toggleTargetForm = function () {
    var form = $("recTargetForm");
    if (!form) return;
    var show = form.style.display === "none" || !form.style.display;
    form.style.display = show ? "grid" : "none";
    if (show) {
      var sym = $("recTargetSymbol");
      if (sym) sym.focus();
    }
  };

  F.submitTargetForm = function (event) {
    if (event && event.preventDefault) event.preventDefault();
    var symEl = $("recTargetSymbol");
    var nameEl = $("recTargetName");
    var weightEl = $("recTargetWeight");
    var reasonEl = $("recTargetRationale");
    var approveEl = $("recTargetApproved");
    var symbol = symEl ? String(symEl.value || "").trim().toUpperCase() : "";
    var weight = weightEl ? parseFloat(weightEl.value) : NaN;
    if (!symbol || isNaN(weight) || weight < 0 || weight > 100) {
      F.toast("请填写有效的标的代码和 0-100% 目标占比", "error");
      return;
    }
    return F.api("/reconcile/target", {
      method: "POST",
      body: {
        symbol: symbol,
        asset_name: nameEl ? String(nameEl.value || "").trim() : "",
        target_weight: weight,
        rationale: reasonEl ? String(reasonEl.value || "").trim() : "",
        approved: approveEl ? Boolean(approveEl.checked) : true,
        proposed_by: "owner",
      },
    })
      .then(function () {
        if (symEl) symEl.value = "";
        if (nameEl) nameEl.value = "";
        if (weightEl) weightEl.value = "";
        if (reasonEl) reasonEl.value = "";
        var form = $("recTargetForm");
        if (form) form.style.display = "none";
        F.toast("已保存目标配置 " + symbol, "success");
        return Promise.all([F.loadTargets(), F.loadReconcile()]);
      })
      .catch(function (e) {
        F.toast("保存失败：" + ((e && e.message) || "未知错误"), "error");
      });
  };

  F.loadTargets = function () {
    var host = $("recTargetBody");
    if (!host) return;
    host.innerHTML = '<div class="rec-loading">加载中…</div>';

    return F.api("/reconcile/target")
      .then(function (data) {
        var targets = (data && data.targets) || [];
        if (!targets.length) {
          host.innerHTML =
            '<div class="rec-empty"><div class="rec-empty-title">还没有目标组合</div>' +
            '<div class="rec-empty-note">目标组合决定了对账基准。点右上角「+ 设定目标」手动添加，或让 AI 提议后由你批准生效。</div></div>';
          return;
        }
        var html = '<div class="rec-target-list">';
        targets.forEach(function (t) {
          var pending = !t.approved;
          var symEsc = F.escHtml(t.symbol);
          html +=
            '<div class="rec-target' + (pending ? " pending" : "") + '" data-symbol="' + symEsc + '">' +
              '<div class="rec-target-main">' +
                '<span class="rec-symbol">' + symEsc + "</span>" +
                (t.asset_name && t.asset_name !== t.symbol
                  ? '<span class="rec-asset-name">' + F.escHtml(t.asset_name) + "</span>"
                  : "") +
                '<span class="rec-target-weight">' + F.fmtNum(t.target_weight, 1) + "%</span>" +
                (pending ? '<span class="rec-badge-pending">待批准</span>' : "") +
              "</div>" +
              (t.rationale ? '<div class="rec-target-reason">' + F.escHtml(t.rationale) + "</div>" : "") +
              '<div class="rec-target-btns">' +
                (pending
                  ? '<button type="button" class="btn-approve" onclick="TradingApp.approveTarget(\'' + symEsc + '\')">批准</button>'
                  : "") +
                '<button type="button" class="btn-remove-target" onclick="TradingApp.deleteTarget(\'' + symEsc + '\')">移除</button>' +
              "</div>" +
            "</div>";
        });
        html += "</div>";
        html +=
          '<div class="rec-target-summary">已批准合计 ' +
          F.fmtNum(data.approved_weight_sum, 1) + "% · 隐含现金 " +
          F.fmtNum(data.implied_cash_weight, 1) + "%</div>";
        host.innerHTML = html;
      })
      .catch(function (e) {
        console.warn("[Reconcile] target load failed:", e && e.message);
        host.innerHTML =
          '<div class="rec-empty"><div class="rec-empty-title">无法获取目标组合</div></div>';
      });
  };

  F.approveTarget = function (symbol) {
    return F.api(
      "/reconcile/target/" + encodeURIComponent(symbol) + "/approve",
      { method: "POST", body: {} }
    )
      .then(function () {
        F.toast("已批准 " + symbol, "success");
        return Promise.all([F.loadTargets(), F.loadReconcile()]);
      })
      .catch(function (e) {
        console.warn("[Reconcile] approve failed:", e && e.message);
        F.toast("批准失败：" + ((e && e.message) || "未知错误"), "error");
      });
  };

  F.deleteTarget = function (symbol) {
    return F.api(
      "/reconcile/target/" + encodeURIComponent(symbol),
      { method: "DELETE" }
    )
      .then(function () {
        F.toast("已移除目标 " + symbol, "info");
        return Promise.all([F.loadTargets(), F.loadReconcile()]);
      })
      .catch(function (e) {
        F.toast("移除失败：" + ((e && e.message) || "未知错误"), "error");
      });
  };

  // ── Adoption stats & history ledger ──────────────────────

  function renderAdoption(data) {
    var host = $("recAdoptionBody");
    if (host) {
      var rate = data && data.follow_through_rate;
      var slip = data && data.avg_slippage_bps;
      host.innerHTML =
        '<div class="rec-adoption">' +
        '<span class="rec-adoption-rate">' +
        (rate == null ? "--" : F.fmtNum(rate, 1) + "%") +
        "</span>" +
        '<span class="rec-adoption-label">采纳率（' +
        ((data && data.done) || 0) + "/" + ((data && data.total) || 0) + "）</span>" +
        (slip != null
          ? '<span class="rec-adoption-slip">滑点 ' + (slip >= 0 ? "+" : "") + F.fmtNum(slip, 1) + " bps</span>"
          : "") +
        "</div>";
    }
    var histHost = $("recHistoryBody");
    if (histHost) {
      var recent = (data && data.recent) || [];
      if (!recent.length) {
        histHost.innerHTML =
          '<div class="rec-empty"><div class="rec-empty-title">暂无执行记录</div>' +
          '<div class="rec-empty-note">点击建议操作的「已执行」或「跳过」后，真实采纳率与滑点统计会自动沉淀在这里。</div></div>';
      } else {
        var html =
          '<div class="table-wrap"><table class="data-table"><thead><tr>' +
          "<th>日期</th><th>标的</th><th>方向</th><th>状态</th><th>建议价 / 成交价</th><th>滑点</th>" +
          "</tr></thead><tbody>";
        recent.forEach(function (item) {
          var stLabel = ACTION_STATUS_LABEL[item.status] || item.status;
          var sideLabel = item.side === "buy" ? "买入" : item.side === "sell" ? "卖出" : "--";
          var pxText = "¥" + F.fmtNum(item.advised_price, 4) +
            (item.actual_price != null ? " → ¥" + F.fmtNum(item.actual_price, 4) : "");
          var slipText = item.slippage_bps != null
            ? (item.slippage_bps >= 0 ? "+" : "") + F.fmtNum(item.slippage_bps, 1) + " bps"
            : "--";
          html +=
            "<tr>" +
            '<td data-label="日期">' + F.escHtml(item.plan_date) + "</td>" +
            '<td data-label="标的" class="cell-primary"><span class="rec-symbol">' + F.escHtml(item.symbol) + "</span></td>" +
            '<td data-label="方向">' + F.escHtml(sideLabel) + "</td>" +
            '<td data-label="状态">' + F.escHtml(stLabel) + "</td>" +
            '<td data-label="建议价 / 成交价">' + F.escHtml(pxText) + "</td>" +
            '<td data-label="滑点">' + F.escHtml(slipText) + "</td>" +
            "</tr>";
        });
        html += "</tbody></table></div>";
        histHost.innerHTML = html;
      }
    }
    if (F._reconcile.plan) renderSummary(F._reconcile.plan, data);
  }

  F.loadAdoption = function () {
    return F.api("/reconcile/adoption")
      .then(function (data) {
        F._reconcile.adoption = data;
        renderAdoption(data);
        return data;
      })
      .catch(function (e) {
        console.debug("[Reconcile] adoption stats unavailable:", e && e.message);
      });
  };

  F.loadReconcilePage = function () {
    return Promise.all([
      F.loadReconcile(),
      F.loadTargets(),
      F.loadAdoption(),
    ]);
  };
})(window.TradingApp);
