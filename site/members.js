// Serve behind the merchant's authenticated gateway. No tokens in URLs or storage.
(() => {
  const notice = document.getElementById('notice');
  const list = document.getElementById('workflows');
  const reload = document.getElementById('reload');
  let current;

  function clear() {
    current?.abort();
    list.replaceChildren();
    notice.textContent = '';
    reload.disabled = false;
  }

  function card({title, prompt}) {
    if (typeof title !== 'string' || typeof prompt !== 'string') throw new TypeError();
    const item = document.createElement('article');
    const head = document.createElement('div');
    const name = document.createElement('h2');
    const copy = document.createElement('button');
    const text = document.createElement('p');
    name.textContent = title;
    text.textContent = prompt;
    copy.type = 'button';
    copy.textContent = '复制任务';
    copy.addEventListener('click', async () => {
      try {
        await navigator.clipboard.writeText(prompt);
        copy.textContent = '已复制';
      } catch {
        if (!text.isConnected) return;
        window.getSelection()?.selectAllChildren(text);
        copy.textContent = '请手动复制';
      }
    });
    head.append(name, copy);
    item.append(head, text);
    return item;
  }

  async function load() {
    clear();
    if (location.protocol !== 'https:' && location.hostname !== 'localhost') {
      notice.textContent = '请从商家提供的安全会员入口打开此页。';
      return;
    }
    current = new AbortController();
    const {signal} = current;
    reload.disabled = true;
    notice.textContent = '正在核对订阅…';
    try {
      const response = await fetch('/api/v4/licensing/workflows', {
        credentials: 'same-origin', mode: 'same-origin', cache: 'no-store', redirect: 'error', signal,
      });
      if (signal.aborted) return;
      if (!response.ok) {
        notice.textContent = ({
          401: '请先通过商家提供的入口登录，再重新检查。',
          403: '当前账号没有有效订阅。已购买请在原订单渠道核对绑定账号。',
          404: '此站点未开通会员任务库。',
        })[response.status] || '暂时无法核对订阅，请稍后重试。';
        return;
      }
      const {data} = await response.json();
      if (signal.aborted) return;
      const items = data.workflows.map(card);
      list.replaceChildren(...items);
      notice.textContent = '版本 ' + data.revision + ' · ' + items.length + ' 个任务';
    } catch {
      if (!signal.aborted) notice.textContent = '无法加载任务库。请检查网络或重新登录。';
    } finally {
      if (!signal.aborted) reload.disabled = false;
    }
  }
  reload.addEventListener('click', load);
  window.addEventListener('pagehide', clear);
  window.addEventListener('pageshow', event => { if (event.persisted) load(); });
  load();
})();
