// Classic scripts keep the published directory usable without a bundler, even offline.
(() => {
  const root = document.documentElement;
  const byId = id => document.getElementById(id);
  const all = selector => document.querySelectorAll(selector);
  const options = new URLSearchParams(location.search);
  const valid = (name, allowed, fallback) => allowed.includes(options.get(name)) ? options.get(name) : fallback;
  let lang = valid('lang', ['zh', 'en'], navigator.language.toLowerCase().startsWith('zh') ? 'zh' : 'en');
  let currency = valid('currency', ['CNY', 'USD'], lang === 'zh' ? 'CNY' : 'USD');
  const pro = offers.plans.find(plan => plan.tier === 'pro');
  const lab = offers.plans.find(plan => plan.tier === 'lab');
  const terms = offers.lab;
  let seats = Number(valid('seats', ['10','25','50','100'], String(lab.seats)));
  let years = Number(valid('years', Object.keys(terms.discountPercent), '1'));
  const tr = (zh, en) => lang === 'zh' ? zh : en;
  const cash = amount => (currency === 'CNY' ? '¥' : '$') + amount.toLocaleString('en-US');
  const price = (plan, term) => plan['price' + (currency === 'CNY' ? 'Cny' : 'Usd') + term];
  const mark = (button, active) => {
    button.classList.toggle('active', active);
    button.setAttribute('aria-pressed', String(active));
  };

  function quote() {
    const annual = seats === terms.departmentSeats ? terms.departmentAnnual[currency]
      : price(lab, 'Yearly') + Math.max(0, seats - lab.seats) * terms.extraSeat[currency];
    const discount = terms.discountPercent[years];
    const total = Math.round(annual * years * (100 - discount) / 100);
    const cost = cash(Math.round(total / (seats * years * 12)));
    const summary = tr(`${seats} 席 · ${years} 年 · 约 ${cost}/人/月`, `${seats} seats · ${years} yr · ~${cost}/seat/mo`);
    const detail = tr(`年费 ${cash(annual)} × ${years} 年`, `${cash(annual)} per year × ${years}`)
      + (discount ? tr(` · 减免 ${discount}%`, ` · ${discount}% off`) : '');
    return { total: cash(total), summary, detail };
  }

  function products() {
    const q = quote();
    const items = {
      early: [tr('Pro 早鸟年卡', 'Pro early bird'), cash(currency === 'CNY' ? pro.earlyBirdCny : pro.earlyBirdUsd), tr('365 天', '365 days')],
      monthly: [tr('Pro 月卡', 'Pro monthly'), cash(price(pro, 'Monthly')), tr('30 天', '30 days')],
      annual: [tr('Pro 标准年卡', 'Pro annual'), cash(price(pro, 'Yearly')), tr('365 天', '365 days')],
    };
    if (currency === 'CNY') items.student = [tr('Pro 学生年卡', 'Pro student'), cash(offers.studentCny), tr('365 天 · 需核验资格', '365 days · verification required')];
    items.pilot = [tr('课题组试用', 'Lab pilot'), cash(0), tr('25 席 · 14 天', '25 seats · 14 days')];
    items.lab = [tr('课题组预算估算', 'Research Lab estimate'), q.total, q.summary];
    items.team = [tr('团队私有部署', 'Private team deployment'), tr(cash(offers.teamAnnualFrom[currency]) + ' 起', 'From ' + cash(offers.teamAnnualFrom[currency])), tr('年费 · 按范围报价', 'Annual · subject to scope')];
    return items;
  }

  const dialog = document.createElement('dialog');
  dialog.setAttribute('aria-labelledby', 'orderTitle');
  dialog.innerHTML = `
    <form method="dialog"><button id="dismiss" class="btn" value="cancel">×</button></form>
    <div class="order-mark">TOFU STUDIO</div>
    <h2 id="orderTitle"></h2>
    <label for="product" id="productLabel"></label>
    <select id="product"></select>
    <div class="order-total"><strong id="orderPrice"></strong><span id="orderTerm"></span></div>
    <p id="fulfillment"></p>
    <a class="btn btn-primary" id="pay" hidden target="_blank" rel="noopener noreferrer"></a>
    <a class="btn btn-dark" id="creatorProfile" hidden target="_blank" rel="noopener noreferrer"></a>
    <label id="textLabel" for="requestText"></label>
    <textarea id="requestText" rows="5" readonly></textarea>
    <div class="order-actions">
      <a class="btn btn-primary" id="requestMail"></a>
      <button type="button" class="btn btn-ghost" id="copyRequest"></button>
    </div>
    <p id="copyStatus" role="status"></p>`;
  document.body.append(dialog);
  const select = byId('product');
  const text = byId('requestText');

  function updateOrder() {
    const id = select.value;
    const [name, amount, term] = products()[id];
    const subject = 'ToFu · ' + name + ' · ' + currency;
    const lines = [name + ' · ' + term + ' · ' + amount + ' ' + currency];
    const isLab = id === 'pilot' || id === 'lab';
    if (isLab) {
      const q = quote();
      if (id === 'pilot') lines.push(tr('试用后计划', 'After pilot') + ' · ' + q.summary + ' · ' + q.total);
      lines.push(q.detail, tr('请确认部署条件、试用验收与正式报价。', 'Please confirm deployment, pilot acceptance and a formal quote.'));
    } else if (id === 'team') {
      lines.push(tr('希望讨论内网部署、接入范围及验收条件。', 'Please discuss deployment, integration scope and acceptance.'));
    } else {
      lines.push(tr('请确认适配版本、支付方式、授权交付和退款条件。', 'Please confirm compatibility, payment, delivery and refund terms.'));
    }
    lines.push(tr('使用场景及系统环境（选填）____', 'Use case and operating system (optional) ____'));
    text.value = lines.join('\n');
    byId('orderPrice').textContent = amount;
    byId('orderTerm').textContent = term;
    const pay = byId('pay');
    pay.hidden = true;
    pay.removeAttribute('href');
    let afdianItem = false;
    if (['early', 'monthly', 'annual'].includes(id)) {
      const link = checkoutLinks[id]?.[currency];
      if (link && URL.canParse(link)) {
        const url = new URL(link);
        const profilePage = /(^|\.)(?:ifdian\.net|afdian\.net|afdian\.com)\.?$/i.test(url.hostname)
          && /^\/a(?:\/|$)/i.test(url.pathname);
        if (url.protocol === 'https:' && !url.username && !url.password && !profilePage) {
          pay.href = url.href;
          afdianItem = url.hostname === 'ifdian.net' && url.pathname.startsWith('/item/');
          pay.textContent = afdianItem
            ? tr('去爱发电核对商品', 'Review item on Afdian') + ' ↗'
            : tr('前往店铺付款', 'Continue to checkout') + ' ↗ ' + url.hostname;
          pay.hidden = false;
        }
      }
    }
    byId('fulfillment').textContent = isLab || id === 'team'
      ? tr('这是预算参考。试用无自动续费，部署范围和采购条件由双方确认。', 'Budget estimate only. Pilots do not renew automatically. Confirm scope before purchase.')
      : tr('自备模型或订阅。请先核对系统与商业发行版。核款后发送离线授权码，有效期从签发日算起。', 'Bring your own model. Check your commercial build before purchase. License time starts at issuance after payment verification.');
    if (afdianItem) {
      byId('fulfillment').textContent = tr(
        `自备模型。请核对爱发电商品为「${name}」${amount} / ${term}，仅购买 1 份。信息不符请先邮件咨询。商家核款后通过原订单渠道发送激活码，签发日起算。普通赞助不会开通 Pro。`,
        `Bring your own model. Check that the listing matches ${name} at ${amount} for ${term}. Buy one item only. Email us first if anything differs. After payment verification the seller sends your code through the original order channel. The term starts at issuance. Donations do not activate Pro.`);
    }
    const profile = byId('creatorProfile');
    profile.hidden = true;
    profile.removeAttribute('href');
    if (pay.hidden && currency === 'CNY' && id === 'early' && typeof afdianProfile === 'string'
        && /^https:\/\/ifdian\.net\/a\/[A-Za-z0-9_-]+$/.test(afdianProfile)) {
      profile.href = afdianProfile;
      profile.textContent = tr('去爱发电查看', 'View creator on Afdian') + ' ↗';
      profile.hidden = false;
      byId('fulfillment').textContent += tr(
        ' 仅购买明确标注上述名称、价格与期限的商品。普通赞助不会开通 Pro。若未上架，请先邮件咨询。',
        ' Only buy a listing matching this product, price and term. General donations do not activate Pro. If unlisted, email us first.');
    }
    byId('requestMail').href = 'mailto:' + offers.contact + '?subject=' + encodeURIComponent(subject) + '&body=' + encodeURIComponent(text.value);
    byId('copyStatus').textContent = tr('打开邮件后由你发送，请勿附带密钥或客户资料。', 'Review and send in your mail app. Omit keys and confidential files.');
  }

  function openOrder(id) {
    byId('dismiss').setAttribute('aria-label', tr('关闭', 'Close'));
    byId('orderTitle').textContent = tr('确认方案', 'Review your selection');
    byId('productLabel').textContent = tr('方案与期限', 'Plan and term');
    byId('textLabel').textContent = tr('询价草稿 · ', 'Inquiry draft · ') + offers.contact;
    byId('requestMail').textContent = tr('打开邮件询价', 'Open email draft');
    byId('copyRequest').textContent = tr('复制需求', 'Copy request');
    select.replaceChildren(...Object.entries(products()).map(([key, [name, amount]]) => new Option(name + ' · ' + amount, key)));
    select.value = id;
    updateOrder();
    dialog.showModal();
    select.focus();
  }
  select.addEventListener('change', updateOrder);
  all('[data-offer]').forEach(btn => btn.addEventListener('click', () => openOrder(btn.dataset.offer)));
  byId('copyRequest').addEventListener('click', async () => {
    const value = text.value;
    try {
      await navigator.clipboard.writeText(value);
      if (value === text.value) byId('copyStatus').textContent = tr('已复制，可发给商务联系人。', 'Copied. Send it to the contact above.');
    } catch {
      text.select();
      byId('copyStatus').textContent = tr('请手动复制已选中的内容。', 'Please copy the selected text manually.');
    }
  });

  function render() {
    root.lang = lang === 'zh' ? 'zh-CN' : 'en';
    root.dataset.lang = lang;
    root.dataset.currency = currency.toLowerCase();
    document.title = byId('brief') ? tr('ToFu · 从资料到客户汇报', 'ToFu · From sources to client presentations') : tr('ToFu · 课题组预算说明', 'ToFu · Lab budget brief');
    mark(byId('langZh'), lang === 'zh');
    mark(byId('langEn'), lang === 'en');
    mark(byId('curCny'), currency === 'CNY');
    mark(byId('curUsd'), currency === 'USD');
    all('[data-calc-seats]').forEach(b => mark(b, Number(b.dataset.calcSeats) === seats));
    all('[data-calc-years]').forEach(b => mark(b, Number(b.dataset.calcYears) === years));
    const q = quote();
    byId('calcTotal').textContent = q.total;
    byId('calcMeta').textContent = q.summary;
    byId('calcDetail').textContent = q.detail;
    const items = products();
    all('[data-price]').forEach(el => {
      const id = el.dataset.price;
      el.textContent = id === 'base' ? cash(price(lab, 'Yearly')) : id === 'dept' ? cash(terms.departmentAnnual[currency]) : items[id]?.[1] || '';
    });
    all('[data-contact]').forEach(el => {
      el.textContent = offers.contact;
      el.href = 'mailto:' + offers.contact;
    });
    all('[data-brief-link]').forEach(el => {
      el.href = './lab-brief.html?' + new URLSearchParams({ lang, currency, seats, years });
    });
    if (byId('back')) byId('back').href = './index.html?' + new URLSearchParams({ lang, currency, seats, years }) + '#labCalc';
  }

  byId('langZh').onclick = () => { lang = 'zh'; currency = 'CNY'; render(); };
  byId('langEn').onclick = () => { lang = 'en'; currency = 'USD'; render(); };
  byId('curCny').onclick = () => { currency = 'CNY'; render(); };
  byId('curUsd').onclick = () => { currency = 'USD'; render(); };
  all('[data-calc-seats]').forEach(b => b.onclick = () => { seats = Number(b.dataset.calcSeats); render(); });
  all('[data-calc-years]').forEach(b => b.onclick = () => { years = Number(b.dataset.calcYears); render(); });
  render();
})();
