/**
 * Live fuzzy filter for the consolidated Settings navigation rail (#settingsTabSearch)
 * and mobile destination picker (#settingsTabSelect).
 *
 * Responsibility: narrows `.settings-tab` entries, hides empty `.settings-tab-group`
 * headers, and keeps the mobile `<select>` picker synchronized without mutating tab
 * order or losing active state.
 */

const TAB_ALIASES: Readonly<Record<string, string>> = {
  general: 'theme language shortcut font system prompt appearance 通用 主题 语言 快捷键 提示词',
  'models-hub': 'model picker default visibility provider key base url openai anthropic deepseek gemini catalog routing pricing reasoning oauth subscription claude chatgpt login account 模型 模型选择 默认模型 服务商 密钥 接口 目录 路由 价格 推理 订阅 登录 账号',
  capabilities: 'access permission authorization ceiling charter sandbox token pat credential browser boundary web google brave exa tavily search bilingual translation language voice stt tts audio whisper 能力 权限 授权 上限 宪章 沙盒 边界 凭据 令牌 搜索 联网 翻译 双语 语音 朗读 听写',
  extensions: 'mcp model context protocol server plugin skill package zip workflow builtin command browser shell webhook pat api key token claude code cursor codex developer integration 工具 扩展 插件 技能 内置 集成 开发者 密钥 回调',
  connections: 'clients client desktop app mobile android ios pwa extension download installer sdk cli network proxy http socks bypass mirror remote tunnel cloudflare tailscale frp mobile qr phone public device node ssh relay 客户端 桌面 手机 下载 安装 扩展 网络 资源 代理 镜像 公网 穿透 隧道 扫码 二维码 设备 远程 节点',
  messaging: 'feishu wecom wechat qq github dx bot channel 消息 飞书 企微 微信 机器人',
  preferences: 'context memory profile preference 我的上下文 记忆 偏好',
  system: 'database tofudb sqlite storage backup wal advanced debug trace logs experimental flags edition license commercial pro version 系统 数据库 存储 备份 高级 调试 日志 追踪 版本 授权 许可',
  experiments: 'ab experiment maintainer 实验',
  // Legacy tab aliases retained for direct unit tests and flat nav fixtures.
  edition: 'license commercial pro version 版本 授权 许可',
  preset: 'model picker default visibility 模型选择 默认模型',
  api: 'provider key base url openai anthropic deepseek gemini 服务商 密钥 接口',
  models: 'catalog routing pricing reasoning 模型 目录 路由 价格 推理',
  oauth: 'subscription claude chatgpt login account 订阅 登录 账号',
  knowledge: 'rag docs local files 知识库 文档',
  search: 'web google brave exa tavily 搜索 联网',
  access: 'permission authorization ceiling charter sandbox token pat credential browser boundary 权限 授权 上限 宪章 沙盒 边界 凭据 令牌',
  clients: 'client desktop app mobile android ios pwa extension download installer qr sdk cli 客户端 桌面 手机 下载 安装 扩展 扫码',
  translate: 'bilingual translation language 翻译 双语',
  speech: 'voice stt tts audio whisper 语音 朗读 听写',
  network: 'proxy http socks bypass mirror remote tunnel cloudflare tailscale frp mobile qr phone public 网络 代理 镜像 公网 穿透 隧道 手机 扫码 二维码',
  devices: 'node remote ssh relay desktop 设备 远程 节点',
  mcp: 'model context protocol server plugin 插件 工具服务',
  skills: 'skill package zip workflow 技能 包',
  tools: 'builtin command browser shell 工具 内置',
  integrations: 'mcp server webhook pat token api key claude code cursor codex developer 集成 开发者 密钥 回调',
  database: 'tofudb sqlite storage backup wal 数据库 存储 备份',
  advanced: 'debug logs experimental flags trace 高级 调试 日志 追踪',
};

function syncFilteredMobilePicker(nav: HTMLElement): void {
  const picker = nav.querySelector<HTMLSelectElement>('#settingsTabSelect');
  if (!picker) return;
  const previous = picker.value;
  const frag = nav.ownerDocument.createDocumentFragment();
  let hasPrevious = false;
  let firstTab = '';
  for (const btn of nav.querySelectorAll<HTMLButtonElement>('.settings-tab[data-tab]')) {
    const tab = btn.dataset.tab;
    if (!tab || btn.hidden) continue;
    const label = btn.textContent?.trim() ?? tab;
    frag.append(new Option(label, tab));
    if (!firstTab) firstTab = tab;
    if (tab === previous) hasPrevious = true;
  }
  picker.replaceChildren(frag);
  if (hasPrevious) picker.value = previous;
  else if (firstTab) picker.value = firstTab;
}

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
  syncFilteredMobilePicker(nav);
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
