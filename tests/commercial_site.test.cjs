const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { JSDOM } = require('jsdom');

function page(t, file = 'index.html', search = '', checkout = {}) {
  const read = name => fs.readFileSync(path.join(__dirname, '../site', name), 'utf8');
  const { window } = new JSDOM(read(file), { url: 'https://shop.example/site/' + file + search, runScripts: 'outside-only' });
  t.after(() => window.close());
  const doc = window.document;
  window.HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  window.HTMLDialogElement.prototype.close = function () { this.open = false; };
  const js = Array.from(doc.scripts, script => {
    if (!script.src) return script.textContent;
    const name = path.basename(script.src);
    return name === 'checkout.js' && checkout !== null
      ? 'const checkoutLinks = ' + JSON.stringify(checkout) + '; const afdianProfile = "https://ifdian.net/a/rangehow_tofu";'
      : read(name);
  }).join('\n');
  window.eval(js);
  return doc;
}

test('Pro opens a reviewable request, no payment or invented success without a matching hosted offer', async t => {
  const doc = page(t);
  doc.querySelector('#langZh').click();
  doc.querySelector('[data-offer="early"]').click();
  assert.ok(doc.querySelector('dialog').open);
  assert.match(doc.querySelector('#requestText').value, /¥199/);
  const draft = new URL(doc.querySelector('#requestMail').href);
  assert.equal(draft.pathname, 'rangehow@foxmail.com');
  assert.equal(draft.searchParams.get('body'), doc.querySelector('#requestText').value);
  assert.equal(doc.querySelector('#pay').hasAttribute('href'), false);
  doc.querySelector('#copyRequest').click();
  await Promise.resolve();
  assert.match(doc.querySelector('#copyStatus').textContent, /手动/);
});

test('hosted links are restricted to the exact product and currency, never supplied by the visitor', t => {
  const doc = page(t, 'index.html', '?pay=https://untrusted.example', {
    early: { CNY: 'https://store.example/annual', USD: 'javascript:alert(1)' },
  });
  doc.querySelector('#langZh').click();
  doc.querySelector('[data-offer="early"]').click();
  assert.equal(doc.querySelector('#pay').href, 'https://store.example/annual');
  const product = doc.querySelector('#product');
  product.value = 'monthly';
  product.dispatchEvent(new doc.defaultView.Event('change'));
  assert.equal(doc.querySelector('#pay').hasAttribute('href'), false);
  doc.querySelector('dialog').close();
  doc.querySelector('#curUsd').click();
  doc.querySelector('[data-offer="early"]').click();
  assert.equal(doc.querySelector('#pay').hasAttribute('href'), false);
  assert.match(doc.querySelector('#requestText').value, /\$99/);
});

test('department pricing survives currency, discounts, printable brief and pilot handoff', t => {
  const doc = page(t);
  doc.querySelector('#langZh').click();
  doc.querySelector('[data-calc-seats="100"]').click();
  assert.equal(doc.querySelector('#calcTotal').textContent, '¥49,800');
  doc.querySelector('[data-calc-years="3"]').click();
  assert.equal(doc.querySelector('#calcTotal').textContent, '¥126,990');
  const brief = page(t, 'lab-brief.html', new URL(doc.querySelector('#brief').href).search);
  assert.equal(brief.querySelector('#calcTotal').textContent, '¥126,990');
  brief.querySelector('[data-offer="pilot"]').click();
  assert.match(brief.querySelector('#requestText').value, /14 天/);
  assert.match(brief.querySelector('#requestText').value, /100 席/);
  doc.querySelector('#curUsd').click();
  assert.equal(doc.querySelector('#calcTotal').textContent, '$18,360');
  doc.querySelector('[data-calc-seats="50"]').click();
  assert.equal(doc.querySelector('#calcTotal').textContent, '$13,069');
});

test('both languages have visible copy for all deployment options', t => {
  const doc = page(t);
  assert.equal(doc.querySelector('.en .zh, .zh .en'), null);
});

test('store configuration with embedded credentials or insecure transport stays disabled', t => {
  for (const link of ['https://admin:token@shop.example/', 'http://shop.example/', 'invalid']) {
    const doc = page(t, 'index.html', '?lang=zh', { early: { CNY: link } });
    doc.querySelector('[data-offer="early"]').click();
    assert.equal(doc.querySelector('#pay').hasAttribute('href'), false);
  }
});

test('calculation demo flags unsupported numbers and updates on edits and language changes', t => {
  const doc = page(t, 'index.html', '?lang=zh');
  const result = doc.querySelector('#result');
  const evidence = doc.querySelector('#evidence');
  const edit = value => {
    result.value = value;
    result.dispatchEvent(new doc.defaultView.Event('input', { bubbles: true }));
  };
  assert.match(evidence.textContent, /请修正草稿.*3\.5/);
  edit('88.0');
  assert.match(evidence.textContent, /与草稿一致/);
  doc.querySelector('#langEn').click();
  assert.match(evidence.textContent, /Matches the draft/);
  edit('101');
  assert.equal(doc.querySelector('#calculation').textContent, '');
  assert.match(evidence.textContent, /Enter 0 to 100/);
  const link = doc.querySelector('footer [data-brief-link]');
  assert.equal(new URL(link.href).searchParams.get('lang'), 'en');
});

test('the published early bird offer links only to the supplied CNY item and requires order verification', t => {
  for (const lang of ['zh', 'en']) {
    const doc = page(t, 'index.html', '?lang=' + lang + '&currency=CNY&pay=https://evil.example&paid=1', null);
    doc.querySelector('.hero-cta [data-offer="early"]').click();
    const pay = doc.querySelector('#pay');
    assert.equal(pay.href, 'https://ifdian.net/item/95719e2cf9e611f1b31a525400c8052f');
    assert.equal(pay.hidden, false);
    assert.equal(pay.target, '_blank');
    assert.equal(pay.rel, 'noopener noreferrer');
    assert.match(pay.textContent, lang === 'zh' ? /爱发电/ : /Afdian/);
    assert.equal(doc.querySelector('#orderPrice').textContent, '¥199');
    assert.match(doc.querySelector('#orderTerm').textContent, /365/);
    assert.match(doc.querySelector('#fulfillment').textContent, lang === 'zh' ? /核款/ : /payment verification/);
    assert.equal(doc.querySelector('#creatorProfile').hasAttribute('href'), false);
    const product = doc.querySelector('#product');
    for (const id of ['monthly', 'annual', 'student', 'pilot', 'lab', 'team']) {
      product.value = id;
      product.dispatchEvent(new doc.defaultView.Event('change'));
      assert.equal(pay.hasAttribute('href'), false);
      assert.equal(pay.hidden, true);
    }
    doc.querySelector('dialog').close();
    doc.querySelector('#curUsd').click();
    doc.querySelector('[data-offer="early"]').click();
    assert.equal(pay.hasAttribute('href'), false);
    assert.equal(doc.querySelector('#creatorProfile').hasAttribute('href'), false);
  }
});

test('without an item, the creator profile is a contact option only for CNY early bird', t => {
  const doc = page(t, 'index.html', '?lang=zh&currency=CNY&profile=https://evil.example', {});
  doc.querySelector('.hero-cta [data-offer="early"]').click();
  const profile = doc.querySelector('#creatorProfile');
  assert.equal(profile.href, 'https://ifdian.net/a/rangehow_tofu');
  assert.equal(profile.hidden, false);
  assert.equal(profile.rel, 'noopener noreferrer');
  assert.match(doc.querySelector('#fulfillment').textContent, /普通赞助.*不.*开通/);
  assert.equal(doc.querySelector('#pay').hasAttribute('href'), false);
  const product = doc.querySelector('#product');
  product.value = 'monthly';
  product.dispatchEvent(new doc.defaultView.Event('change'));
  assert.equal(profile.hasAttribute('href'), false);
  doc.querySelector('dialog').close();
  doc.querySelector('#curUsd').click();
  doc.querySelector('[data-offer="early"]').click();
  assert.equal(profile.hidden, true);
  assert.equal(profile.hasAttribute('href'), false);
});

test('the creator homepage cannot be configured as a product checkout', t => {
  const doc = page(t, 'index.html', '?lang=zh', {early: {CNY:'https://ifdian.net/a/rangehow_tofu?tab=shop'}});
  doc.querySelector('[data-offer="early"]').click();
  assert.equal(doc.querySelector('#pay').hasAttribute('href'), false);
});

test('the report brief uses current inputs, drops invalid data and contains no customer material', t => {
  const doc = page(t, 'index.html', '?lang=zh');
  const brief = doc.querySelector('#downloadBrief');
  const body = () => decodeURIComponent(brief.href.split(',').slice(1).join(','));
  assert.match(body(), /81\.2.*84\.7/);
  assert.match(body(), /3\.5 个百分点/);
  const result = doc.querySelector('#result');
  result.value = '80.1';
  result.dispatchEvent(new doc.defaultView.Event('input', {bubbles:true}));
  assert.match(body(), /-1\.1 个百分点/);
  result.value = '';
  result.dispatchEvent(new doc.defaultView.Event('input', {bubbles:true}));
  assert.equal(brief.hasAttribute('href'), false);
});

test('member page only renders authenticated server replies as text and forgets them on navigation', async t => {
  const read = name => fs.readFileSync(path.join(__dirname, '../site', name), 'utf8');
  const {window} = new JSDOM(read('members.html'), {url:'https://member.example/members.html?license=evil', runScripts:'outside-only'});
  t.after(() => window.close());
  let resolve;
  window.fetch = (path, options) => {
    assert.equal(path, '/api/v4/licensing/workflows');
    assert.equal(options.cache, 'no-store');
    assert.equal(options.credentials, 'same-origin');
    return new Promise(done => {resolve = done;});
  };
  window.eval(read('members.js'));
  const doc = window.document;
  const flush = () => new Promise(done => setImmediate(done));
  resolve({ok:false, status:403});
  await flush();
  assert.match(doc.querySelector('#notice').textContent,/订阅/);
  assert.equal(doc.querySelector('#workflows').children.length,0);
  doc.querySelector('#reload').click();
  const data = {revision:'r1', workflows:[{title:'<img src=bad>',prompt:'Check figures'}]};
  resolve({ok:true, json: async () => ({data})});
  await flush();
  assert.equal(doc.querySelector('img'), null);
  assert.match(doc.querySelector('#workflows').textContent,/Check figures/);
  window.dispatchEvent(new window.Event('pagehide'));
  assert.equal(doc.querySelector('#workflows').children.length,0);
  doc.querySelector('#reload').click();
  window.dispatchEvent(new window.Event('pagehide'));
  resolve({ok:true, json:async () => ({data})});
  await flush();
  assert.equal(doc.querySelector('#workflows').children.length,0);
});

test('published sample contains the editable deck, original data and preview independent of the calculator', t => {
  const doc = page(t);
  const files = Array.from(doc.querySelectorAll('.sample-files [download], .sample-files img'),
    node => node.getAttribute('href') || node.getAttribute('src'));
  assert.deepEqual(files, ['./example/client-review.png','./example/client-review.pptx','./example/results.csv']);
  for (const file of files) assert.ok(fs.statSync(path.join(__dirname,'../site',file)).size);
});
