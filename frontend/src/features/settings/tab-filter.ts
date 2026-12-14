/**
 * Live fuzzy filter for the 20-tab Settings navigation rail (#settingsTabSearch).
 *
 * Responsibility: narrows `.settings-tab` entries and hides empty
 * `.settings-tab-group` headers without mutating tab order or losing active state.
 */

const TAB_ALIASES: Readonly<Record<string, string>> = {
  general: 'theme language shortcut font system prompt appearance 通用 主题 语言 快捷键 提示词',
  edition: 'license commercial pro version 版本 授权 许可',
  preset: 'model picker default visibility 模型选择 默认模型',
  api: 'provider key base url openai anthropic deepseek gemini 服务商 密钥 接口',
  models: 'catalog routing pricing reasoning 模型 目录 路由 价格 推理',
  oauth: 'subscription claude chatgpt login account 订阅 登录 账号',
  knowledge: 'rag docs local files 知识库 文档',
  search: 'web google brave exa tavily 搜索 联网',
  translate: 'bilingual translation language 翻译 双语',
  speech: 'voice stt tts audio whisper 语音 朗读 听写',
  network: 'proxy http socks bypass mirror remote tunnel cloudflare tailscale frp mobile qr phone public 网络 代理 镜像 公网 穿透 隧道 手机 扫码 二维码',
  devices: 'node remote ssh relay desktop 设备 远程 节点',
  messaging: 'feishu wecom wechat qq github dx bot channel 消息 飞书 企微 微信 机器人',
  mcp: 'model context protocol server plugin 插件 工具服务',
  skills: 'skill package zip workflow 技能 包',
  tools: 'builtin command browser shell 工具 内置',
  database: 'tofudb sqlite storage backup wal 数据库 存储 备份',
  advanced: 'debug logs experimental flags 高级 调试 日志',
};

export function filterSettingsTabs(nav: HTMLElement, rawQuery: string): HTMLButtonElement | null {
  const q = rawQuery.trim().toLowerCase();
  const children = Array.from(nav.children) as HTMLElement[];
  let firstMatch: HTMLButtonElement | null = null;
  let currentGroup: HTMLElement | null = null;
  let currentGroupMatches = 0;

  const flushGroup = () => {
    if (currentGroup) {
      currentGroup.hidden = Boolean(q) && currentGroupMatches === 0;
    }
  };

  for (const child of children) {
    if (child.classList.contains('settings-tab-group')) {
      flushGroup();
      currentGroup = child;
      currentGroupMatches = 0;
      continue;
    }
    if (!child.classList.contains('settings-tab')) continue;
    const btn = child as HTMLButtonElement;
    const tabId = (btn.dataset.tab || '').toLowerCase();
    const label = (btn.textContent || '').trim().toLowerCase();
    const alias = TAB_ALIASES[tabId] || '';
    const match = !q || label.includes(q) || tabId.includes(q) || alias.includes(q);
    btn.hidden = !match;
    if (match) {
      currentGroupMatches += 1;
      if (!firstMatch) firstMatch = btn;
    }
  }
  flushGroup();
  return firstMatch;
}

export function installSettingsTabFilter(doc: Document = document): () => void {
  const input = doc.getElementById('settingsTabSearch') as HTMLInputElement | null;
  const nav = input?.closest('.settings-tabs') as HTMLElement | null;
  if (!input || !nav) return () => {};

  const controller = new AbortController();
  const { signal } = controller;

  input.addEventListener('input', () => {
    filterSettingsTabs(nav, input.value);
  }, { signal });

  input.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && input.value) {
      event.preventDefault();
      event.stopPropagation();
      input.value = '';
      filterSettingsTabs(nav, '');
      return;
    }
    if (event.key === 'Enter') {
      const first = filterSettingsTabs(nav, input.value);
      if (first) {
        event.preventDefault();
        first.click();
      }
    }
  }, { signal });

  return () => controller.abort();
}
