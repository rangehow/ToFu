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
    return name === 'checkout.js'
      ? 'const checkoutLinks = ' + JSON.stringify(checkout) + ';'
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
