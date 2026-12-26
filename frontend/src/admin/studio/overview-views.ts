/**
 * Blocked/login panel, Ed25519 Key Vault, Executive KPIs, Smart Radar,
 * and Analytics Charts views for the ToFu Studio Admin Console.
 */
import { canSign, isAuthorizedIssuerMode } from '../preflight';
import { subscriptionLedger } from '../subscriptions';
import {
  buildRenewalReminderMessage,
  buildSmartInsights,
  buildSparklineValues,
  buildTrendSeries,
  buildTrialConversionMessage,
  computeFinancialSummary,
  formatMoney,
} from '../analytics';
import { createDonutChart, createSparklineSvg, createTrendChart } from '../charts';
import { createButton, createDisclosureSummary } from '../../ui';
import { copyTextToClipboard as copyText } from '../../core/clipboard';
import {
  GITHUB_VARIABLES_URL,
  type AdminOverview,
  type StudioConsoleContext,
} from './types';

export function renderBlockedPanel(ctx: StudioConsoleContext): void {
  const { doc, container, ports, state, el } = ctx;
  const shell = el('div', 'sc-auth-shell');
  const panel = el('section', 'sc-card sc-card--brass');
  const isPrivateNeeded = state.blockedCode === 'license_private_issuer_required';
  const isUnauthorized = state.blockedCode === 'unauthorized';
  const authCanSignIn = (isPrivateNeeded || isUnauthorized) && Boolean(ports.login);
  const isOpenUnlockable = isPrivateNeeded && state.authState?.mode === 'open' && !state.authState.env_locked;
  const needsSetup = isOpenUnlockable && (!state.authState?.owner_password_configured || state.authState.owner_password_invalid);
  const canInlineLogin = authCanSignIn && !needsSetup && !(isPrivateNeeded && state.authState?.env_locked && state.authState.mode === 'open');

  panel.append(
    el('span', 'sc-eyebrow', 'TOFU STUDIO · COMMERCIAL COMMAND CENTER'),
    el('h2', 'sc-title', canInlineLogin || needsSetup ? '管理员登录 · 进入商业运营中心' : 'ToFu Studio · 暂停签发'),
    el('p', 'sc-card-desc', state.blocked),
  );

  if (state.setupNotice) {
    const banner = el('div', `sc-notice sc-notice--${state.setupNotice.tone}`, state.setupNotice.text);
    banner.setAttribute('role', 'status');
    panel.append(banner);
  }

  const buildCredForm = (submitLabel: string, thenEnablePrivate: boolean) => {
    const form = el('form', 'sc-setup-form');
    const addInput = (name: string, label: string, type: string, value = '', placeholder = '') => {
      const wrap = el('label', 'sc-field');
      wrap.append(el('span', 'sc-field-label', label));
      const input = el('input', 'settings-input');
      input.name = name;
      input.type = type;
      input.value = value;
      input.placeholder = placeholder;
      input.required = true;
      wrap.append(input);
      return wrap;
    };
    form.append(
      addInput('owner_email', '管理员邮箱', 'email', state.authState?.owner_email || '', 'you@example.com'),
      addInput('owner_password', '管理员密码（至少 8 位）', 'password', '', '输入新密码'),
      addInput('owner_confirm', '确认密码', 'password', '', '再次输入密码'),
    );
    const row = el('div', 'sc-btn-row');
    const saveBtn = el('button', 'btn btn-primary', state.setupBusy ? '处理中…' : submitLabel);
    saveBtn.type = 'submit';
    saveBtn.disabled = state.setupBusy;
    saveBtn.dataset.studioSaveCredentials = 'true';
    row.append(saveBtn);
    form.append(row);
    form.addEventListener('submit', event => {
      event.preventDefault();
      void ctx.handleSaveCredentials(form, thenEnablePrivate);
    });
    return form;
  };

  if (canInlineLogin) {
    const loginForm = el('form', 'sc-setup-form');
    const emailWrap = el('label', 'sc-field');
    emailWrap.append(el('span', 'sc-field-label', '管理员邮箱'));
    const emailInput = el('input', 'settings-input');
    emailInput.name = 'login_email';
    emailInput.type = 'email';
    emailInput.autocomplete = 'username';
    emailInput.value = state.authState?.owner_email || '';
    emailInput.placeholder = 'you@example.com';
    emailInput.required = true;
    emailWrap.append(emailInput);

    const pwWrap = el('label', 'sc-field');
    pwWrap.append(el('span', 'sc-field-label', '管理员密码'));
    const pwInput = el('input', 'settings-input');
    pwInput.name = 'login_password';
    pwInput.type = 'password';
    pwInput.autocomplete = 'current-password';
    pwInput.placeholder = '输入管理员密码';
    pwInput.required = true;
    pwWrap.append(pwInput);

    const submitLabel = isOpenUnlockable ? '登录并开启私有签发台' : '登录进入签发台';
    const btnRow = el('div', 'sc-btn-row');
    const submitBtn = el('button', 'btn btn-primary', state.setupBusy ? '登录中…' : submitLabel);
    submitBtn.type = 'submit';
    submitBtn.disabled = state.setupBusy;
    submitBtn.dataset.studioInlineLogin = 'true';
    const retry = createButton({ label: '重新检查', disabled: state.busy || state.setupBusy, onClick: () => { void ctx.recheck(); } }, doc);
    retry.classList.add('btn', 'btn-secondary', 'btn-sm');
    btnRow.append(submitBtn, retry);

    loginForm.append(emailWrap, pwWrap, btnRow);
    loginForm.addEventListener('submit', event => {
      event.preventDefault();
      void ctx.handleInlineLogin(loginForm);
    });
    panel.append(loginForm);
  } else {
    const actionRow = el('div', 'sc-btn-row');
    if (isUnauthorized) {
      const loginBtn = el('button', 'btn btn-primary', '前往登录管理员账号');
      loginBtn.type = 'button';
      loginBtn.disabled = state.busy;
      loginBtn.dataset.studioGoLogin = 'true';
      loginBtn.addEventListener('click', ctx.goToLogin);
      actionRow.append(loginBtn);
    }
    const retry = createButton({ label: '重新检查', disabled: state.busy || state.setupBusy, onClick: () => { void ctx.recheck(); } }, doc);
    retry.classList.add('btn', 'btn-secondary', 'btn-sm');
    actionRow.append(retry);
    panel.append(actionRow);
  }

  if (isOpenUnlockable && ports.setOwnerCredentials) {
    if (needsSetup) {
      panel.append(
        el('p', 'sc-card-desc', '请先设置一个本机管理员邮箱与密码，保存后会自动登录并开启签发台：'),
        buildCredForm('保存密码并进入签发台', true),
      );
    } else {
      const resetFold = el('details', 'sc-fold');
      resetFold.append(
        createDisclosureSummary(doc, '忘记管理员密码？点这里直接重设密码'),
        buildCredForm('重设管理员密码', false),
      );
      panel.append(resetFold);
    }
  }

  shell.append(panel);
  container.append(shell);
}

export function renderKeyVaultCard(ctx: StudioConsoleContext, data: AdminOverview): HTMLElement {
  const { doc, state, el } = ctx;
  const keyCard = el('section', canSign(data) ? 'sc-card' : 'sc-card sc-card--brass');
  const keyHead = el('div', 'sc-card-head');
  const keyCopy = el('div');
  keyCopy.append(
    el('h3', 'sc-card-title', data.issuer ? 'Ed25519 签名密钥库 & GitHub 发布公钥' : '第 1 步 · 初始化 Ed25519 商业发码密钥库'),
    el(
      'p',
      'sc-card-desc',
      data.issuer
        ? `当前签发密钥 ID：${data.issuer.key_id} · ${canSign(data) ? '本机签发就绪 · 复制公钥值粘进 GitHub 变量即可自动打商业安装包' : '签发已暂停，请先查看顶部开售检查'}`
        : '首次使用请点右侧「一键初始化密钥」—— 零命令行，私钥仅存于本机 0600 权限文件。',
    ),
  );
  const keyActions = el('div', 'sc-btn-row');
  if (!data.issuer) {
    const initBtn = el('button', 'btn btn-primary', '一键初始化 Ed25519 签名密钥');
    initBtn.type = 'button';
    initBtn.disabled = state.busy || !isAuthorizedIssuerMode(data.preflight?.auth_mode) || data.preflight?.issuer !== 'missing';
    initBtn.dataset.studioInitKey = 'true';
    initBtn.addEventListener('click', () => { void ctx.handleInitKey(false); });
    keyActions.append(initBtn);
  } else {
    const rawPubKeys = data.trusted_public_keys.join(',');
    const copyRawPub = el('button', 'btn btn-primary btn-sm', '复制公钥值（粘贴到 GitHub）');
    copyRawPub.type = 'button';
    copyRawPub.dataset.copyRawPubkey = 'true';
    copyRawPub.addEventListener('click', () => {
      void copyText(rawPubKeys).then(ok => ctx.setNotice(ok ? 'ok' : 'error', ok ? '已复制纯公钥值，可直接粘贴到 GitHub 仓库变量的 Value 框。' : '剪贴板不可用，请手动复制。'));
    });
    const copyVarName = el('button', 'btn btn-secondary btn-sm', '复制变量名');
    copyVarName.type = 'button';
    copyVarName.dataset.copyVarName = 'true';
    copyVarName.addEventListener('click', () => {
      void copyText('TOFU_DISTRIBUTION_PUBLIC_KEYS').then(ok => ctx.setNotice(ok ? 'ok' : 'error', ok ? '已复制变量名 TOFU_DISTRIBUTION_PUBLIC_KEYS。' : '剪贴板不可用，请手动复制。'));
    });
    const openGitHub = ctx.externalLink(GITHUB_VARIABLES_URL, '去 GitHub 粘贴公钥 ↗');
    const copyPub = el('button', 'btn btn-secondary btn-sm', '复制完整环境变量');
    copyPub.type = 'button';
    copyPub.addEventListener('click', () => {
      void copyText(`TOFU_DISTRIBUTION_PUBLIC_KEYS=${rawPubKeys}`).then(ctx.copied);
    });
    const rotateBtn = el('button', 'btn btn-secondary btn-sm', '安全轮换密钥');
    rotateBtn.type = 'button';
    rotateBtn.disabled = state.busy;
    rotateBtn.addEventListener('click', () => {
      const warning = el('p', 'sc-card-desc',
        '轮换会替换当前私钥。请先加密备份 licensing 目录，并确认能把最新公钥更新到 GitHub 变量后重新打包。仅补登记公钥无需轮换。');
      const cancel = createButton({ label: '取消轮换', onClick: ctx.render }, doc);
      const confirm = createButton({ label: '已备份，确认轮换', onClick: () => { void ctx.handleInitKey(true); } }, doc);
      cancel.classList.add('btn', 'btn-secondary', 'btn-sm');
      confirm.classList.add('btn', 'btn-primary', 'btn-sm');
      keyActions.replaceChildren(warning, cancel, confirm);
      cancel.focus();
    });
    if (canSign(data)) keyActions.append(copyRawPub, copyVarName, openGitHub, copyPub, rotateBtn);
    else if (data.preflight?.issuer === 'untrusted') {
      const restore = createButton({ label: '重新登记当前公钥', disabled: state.busy, onClick: () => { void ctx.handleInitKey(false); } }, doc);
      restore.classList.add('btn', 'btn-primary');
      keyActions.append(restore);
    }
  }
  keyHead.append(keyCopy, keyActions);
  keyCard.append(keyHead);
  if (canSign(data)) {
    const pubBox = el('code', 'sc-key-preview', `TOFU_DISTRIBUTION_PUBLIC_KEYS=${data.trusted_public_keys.join(',')}`);
    keyCard.append(pubBox);
  }
  return keyCard;
}

export function renderExecutiveKpis(ctx: StudioConsoleContext, parent: HTMLElement, data: AdminOverview): void {
  const { doc, el } = ctx;
  const fin = computeFinancialSummary(data);
  const kpiRow = el('div', 'sc-kpi-grid');

  const cnyCard = el('div', 'sc-kpi sc-kpi--brass');
  const cnyTop = el('div', 'sc-kpi-top');
  cnyTop.append(
    el('span', 'sc-kpi-label', `CNY 净收款 · ${fin.cny.paidCount} 单`),
    createSparklineSvg(doc, buildSparklineValues(data, 'cny'), '#dca858'),
  );
  const cnySubText =
    (fin.cny.refundedMinor > 0n ? `已退款 ${formatMoney('CNY', fin.cny.refundedMinor)} · ` : '')
    + (fin.cny.missingCostCount > 0
      ? `${fin.cny.missingCostCount} 单未录入成本`
      : `扣除已录成本后 ${formatMoney('CNY', fin.cny.profitMinor)}`);
  cnyCard.append(
    cnyTop,
    el('strong', 'sc-kpi-value', formatMoney('CNY', fin.cny.netMinor)),
    el('small', 'sc-kpi-sub', cnySubText),
  );

  const usdCard = el('div', 'sc-kpi');
  const usdTop = el('div', 'sc-kpi-top');
  usdTop.append(
    el('span', 'sc-kpi-label', `USD 净收款 · ${fin.usd.paidCount} 单`),
    createSparklineSvg(doc, buildSparklineValues(data, 'usd'), '#6ea8fe'),
  );
  const usdSubText =
    (fin.usd.refundedMinor > 0n ? `已退款 ${formatMoney('USD', fin.usd.refundedMinor)} · ` : '')
    + (fin.usd.missingCostCount > 0
      ? `${fin.usd.missingCostCount} 单未录入成本`
      : `扣除已录成本后 ${formatMoney('USD', fin.usd.profitMinor)}`);
  usdCard.append(
    usdTop,
    el('strong', 'sc-kpi-value', formatMoney('USD', fin.usd.netMinor)),
    el('small', 'sc-kpi-sub', usdSubText),
  );

  const activeCard = el('div', 'sc-kpi');
  const activeTotal = data.stats.active_pro + data.stats.active_lab + data.stats.active_enterprise;
  const activeTop = el('div', 'sc-kpi-top');
  activeTop.append(
    el('span', 'sc-kpi-label', `有效授权 · 在用 ${fin.totalActiveSeats} 席`),
    el('span', 'sc-badge ' + (fin.expiringSoonCount > 0 ? 'sc-badge--warn' : 'sc-badge--ok'),
      fin.expiringSoonCount > 0 ? `${fin.expiringSoonCount} 份30天内到期` : '续期健康'),
  );
  const mixBar = el('div', 'sc-mini-progress');
  const mixDenom = Math.max(activeTotal, 1);
  for (const [cnt, color] of [
    [data.stats.active_pro, '#dca858'],
    [data.stats.active_lab, '#45c493'],
    [data.stats.active_enterprise, '#6ea8fe'],
  ] as const) {
    if (cnt <= 0) continue;
    const seg = el('span');
    seg.style.width = `${(cnt / mixDenom) * 100}%`;
    seg.style.background = color;
    mixBar.append(seg);
  }
  activeCard.append(
    activeTop,
    el('strong', 'sc-kpi-value', String(activeTotal)),
    mixBar,
    el('small', 'sc-kpi-sub', `Pro ${data.stats.active_pro} · Lab ${data.stats.active_lab} · 企业 ${data.stats.active_enterprise}`),
  );

  const opsCard = el('div', 'sc-kpi');
  const opsTop = el('div', 'sc-kpi-top');
  opsTop.append(
    el('span', 'sc-kpi-label', '累计签发 / 已吊销'),
    el('span', 'sc-badge ' + (fin.pendingDeliveryCount > 0 ? 'sc-badge--revoked' : 'sc-badge--ok'),
      fin.pendingDeliveryCount > 0 ? `${fin.pendingDeliveryCount} 单待发货` : `交付率 ${fin.deliveryRatePct}%`),
  );
  opsCard.append(
    opsTop,
    el('strong', 'sc-kpi-value', `${data.stats.total_issued} / ${data.stats.revoked_count}`),
    el('small', 'sc-kpi-sub', `活跃试用 ${fin.activeTrialCount} 份 · 已到期 ${fin.lapsedCount} 份（含试用与未售）`),
  );

  kpiRow.append(cnyCard, usdCard, activeCard, opsCard);
  parent.append(
    kpiRow,
    el('p', 'sc-card-desc', '收款仅统计签发时经核实的订单，分币种精确核算，不虚构未售库存。净收款已减全额退款，不含税费。'),
  );
}

export function renderSmartRadar(ctx: StudioConsoleContext, parent: HTMLElement, data: AdminOverview): void {
  const { state, el } = ctx;
  const insights = buildSmartInsights(data);
  const radar = el('section', 'sc-radar');
  radar.dataset.smartRadar = 'true';
  const head = el('div', 'sc-card-head');
  const left = el('div');
  left.append(
    el('h3', 'sc-card-title', '智能经营雷达 · 管理者行动清单'),
    el('p', 'sc-card-desc', '系统实时扫描台账中的待发货、30天内续费窗口、试用转化与流失风险，按优先级排序。'),
  );
  head.append(left);
  if (insights.length > 0) {
    head.append(el('span', 'sc-badge sc-badge--brass', `${insights.length} 项待关注`));
  } else {
    head.append(el('span', 'sc-badge sc-badge--ok', '全部健康'));
  }
  radar.append(head);

  if (insights.length === 0) {
    if (data.issued.length === 0) {
      const emptyGrid = el('div', 'sc-radar-grid');
      for (const [badge, title, desc, targetTab] of [
        ['里程碑 1', '初始化密钥并同步公钥到 GitHub', '一次配置完成，之后所有 GitHub 自动打出的桌面安装包都会启用商业验签。', 'deploy'],
        ['里程碑 2', '用下方快捷按钮发出第 1 份授权码', '收到微信/支付宝或海外 MoR 首单后，3 秒出码并一键复制中/英文发货话术。', 'issuer'],
        ['里程碑 3', '持续追踪客户续费与渠道转化', '有数据后这里会自动亮起待发货提醒、30天续费预警与 14 天试用转化跟进。', 'customers'],
      ] as const) {
        const card = el('div', 'sc-insight-card sc-insight-card--info');
        card.append(
          el('span', 'sc-badge sc-badge--info', badge),
          el('h4', 'sc-insight-title', title),
          el('p', 'sc-insight-desc', desc),
        );
        if (targetTab !== 'issuer') {
          const btn = el('button', 'btn btn-secondary btn-sm', targetTab === 'deploy' ? '去发布与安全中心' : '查看客户档案');
          btn.type = 'button';
          btn.style.width = 'fit-content';
          btn.addEventListener('click', () => {
            state.activeSubTab = targetTab;
            ctx.render();
          });
          card.append(btn);
        }
        emptyGrid.append(card);
      }
      radar.append(emptyGrid);
    } else {
      const calm = el('div', 'sc-notice sc-notice--ok', '今日运营状态极佳：无待发订单、无 30 天内到期风险、无未处理异常。');
      radar.append(calm);
    }
    parent.append(radar);
    return;
  }

  const grid = el('div', 'sc-radar-grid');
  const ledger = subscriptionLedger(data);
  for (const item of insights) {
    const card = el('div', `sc-insight-card sc-insight-card--${item.severity}`);
    const badgeTone = item.severity === 'urgent'
      ? 'revoked'
      : item.severity === 'opportunity'
        ? 'brass'
        : item.severity === 'warning'
          ? 'warn'
          : 'info';
    card.append(
      el('span', `sc-badge sc-badge--${badgeTone}`, item.badge),
      el('h4', 'sc-insight-title', item.title),
      el('p', 'sc-insight-desc', item.detail),
    );
    const actions = el('div', 'sc-btn-row');
    const primary = el('button', item.severity === 'urgent' ? 'btn btn-primary btn-sm' : 'btn btn-secondary btn-sm', item.actionLabel);
    primary.type = 'button';
    primary.dataset.radarAction = item.id;
    primary.addEventListener('click', () => {
      if (item.actionKind === 'filter_pending') {
        state.filter = 'pending';
        state.activeSubTab = 'orders';
        ctx.render();
      } else if (item.actionKind === 'filter_lapsed') {
        state.filter = 'lapsed';
        state.activeSubTab = 'orders';
        ctx.render();
      } else if (item.actionKind === 'open_deploy') {
        state.activeSubTab = 'deploy';
        ctx.render();
      } else if (item.actionKind === 'copy_renewal' && item.targetRecord) {
        const row = ledger.rows.find(r => r.record.license_id === item.targetRecord!.license_id);
        void copyText(buildRenewalReminderMessage(item.targetRecord, row?.state.remaining, 'zh')).then(ctx.copied);
      } else if (item.actionKind === 'copy_trial' && item.targetRecord) {
        const row = ledger.rows.find(r => r.record.license_id === item.targetRecord!.license_id);
        void copyText(buildTrialConversionMessage(item.targetRecord, row?.state.remaining)).then(ctx.copied);
      }
    });
    actions.append(primary);

    if (item.secondaryActionLabel) {
      const sec = el('button', 'btn btn-secondary btn-sm', item.secondaryActionLabel);
      sec.type = 'button';
      sec.addEventListener('click', () => {
        state.filter = item.actionKind === 'copy_renewal' ? 'expiringSoon' : 'trial';
        state.activeSubTab = 'orders';
        ctx.render();
      });
      actions.append(sec);
    } else if (item.targetRecord && item.actionKind === 'filter_pending') {
      const inspect = el('button', 'btn btn-secondary btn-sm', '直接处理首单');
      inspect.type = 'button';
      inspect.addEventListener('click', () => {
        state.drawerOrderId = item.targetRecord!.license_id;
        state.drawerCustomerId = null;
        state.drawerOutreach = 'delivery_zh';
        ctx.render();
      });
      actions.append(inspect);
    }
    card.append(actions);
    grid.append(card);
  }
  radar.append(grid);
  parent.append(radar);
}

export function renderChartsPanel(ctx: StudioConsoleContext, parent: HTMLElement, data: AdminOverview): void {
  const { doc, state, el } = ctx;
  const fin = computeFinancialSummary(data);
  const grid = el('div', 'sc-charts-grid');

  const trendCard = el('section', 'sc-card');
  const trendHead = el('div', 'sc-card-head');
  const trendLeft = el('div');
  trendLeft.append(
    el('h3', 'sc-card-title', '收款与增长趋势'),
    el('p', 'sc-card-desc', '悬停柱体查看区间明细，直观把握推广节奏与放量节点。'),
  );
  const controls = el('div', 'sc-btn-row');
  for (const [m, label] of [['cny', 'CNY'], ['usd', 'USD'], ['count', '发码量']] as const) {
    const b = el('button', 'btn btn-sm ' + (state.trendMetric === m ? 'btn-primary' : 'btn-secondary'), label);
    b.type = 'button';
    b.dataset.trendMetric = m;
    b.addEventListener('click', () => {
      state.trendMetric = m;
      ctx.render();
    });
    controls.append(b);
  }
  for (const [r, label] of [['30d', '30天'], ['90d', '90天'], ['all', '全部']] as const) {
    const b = el('button', 'btn btn-sm ' + (state.trendRange === r ? 'btn-primary' : 'btn-secondary'), label);
    b.type = 'button';
    b.dataset.trendRange = r;
    b.addEventListener('click', () => {
      state.trendRange = r;
      ctx.render();
    });
    controls.append(b);
  }
  trendHead.append(trendLeft, controls);
  const series = buildTrendSeries(data, state.trendRange, state.trendMetric);
  const accent = state.trendMetric === 'cny' ? '#dca858' : state.trendMetric === 'usd' ? '#6ea8fe' : '#45c493';
  const chart = createTrendChart(
    doc,
    series,
    bucket => state.trendMetric === 'cny'
      ? formatMoney('CNY', bucket.minor)
      : state.trendMetric === 'usd'
        ? formatMoney('USD', bucket.minor)
        : `${bucket.count} 份`,
    accent,
  );
  trendCard.append(trendHead, chart);

  const mixCard = el('section', 'sc-card');
  mixCard.append(
    el('h3', 'sc-card-title', '版本结构与收款渠道占比'),
    el('p', 'sc-card-desc', '一眼识别主力收入档位与最有效获客渠道。'),
  );
  const slices = fin.tierBreakdown.map(t => ({
    label: t.label,
    value: t.activeCount,
    color: t.color,
    sublabel: `${t.activeCount} 份 · ${t.activeSeats} 席`,
  }));
  const donut = createDonutChart(doc, slices, String(fin.totalActiveSeats), '在用总席位');
  mixCard.append(donut);

  const channelBars = el('div', 'sc-channel-bars');
  if (fin.channelBreakdown.length === 0) {
    channelBars.append(el('p', 'sc-card-desc', '签发订单后，系统将自动归类微信/支付宝、海外 MoR 与课题组对公渠道占比。'));
  } else {
    const maxCh = Math.max(...fin.channelBreakdown.map(c => c.count), 1);
    for (const ch of fin.channelBreakdown.slice(0, 5)) {
      const row = el('div', 'sc-channel-row');
      const moneyParts = [
        ch.cnyNetMinor > 0n ? formatMoney('CNY', ch.cnyNetMinor) : '',
        ch.usdNetMinor > 0n ? formatMoney('USD', ch.usdNetMinor) : '',
      ].filter(Boolean).join(' + ');
      const headRow = el('div', 'sc-channel-head');
      headRow.append(
        el('span', '', ch.label),
        el('span', '', `${ch.count} 笔${moneyParts ? ` · ${moneyParts}` : ''}`),
      );
      const track = el('div', 'sc-channel-track');
      const fill = el('div', 'sc-channel-fill');
      fill.style.width = `${Math.max(8, (ch.count / maxCh) * 100)}%`;
      fill.style.background = ch.color;
      track.append(fill);
      row.append(headRow, track);
      channelBars.append(row);
    }
  }
  mixCard.append(channelBars);

  grid.append(trendCard, mixCard);
  parent.append(grid);
}
