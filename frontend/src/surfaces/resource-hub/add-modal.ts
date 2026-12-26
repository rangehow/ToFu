/** Unified Resource Store & Connect / Edit Resource Modal for the Resource Hub.
 *
 * Provides a categorized, searchable Resource Store highlighting domestic Chinese
 * cloud drives (Baidu Netdisk, Quark Drive, Aliyun Drive, 123Pan, Nutstore,
 * AList/OpenList, Aliyun OSS / Tencent COS) alongside global drives, GPU clouds,
 * knowledge bases, databases, and search APIs—plus provider-specific setup guides,
 * console links, and inline sealed-credential registration & editing.
 */
import { t } from '../../i18n';
import { createAlert, createButton, createDialog, toast } from '../../ui';
import {
  providerFamilyForSubtype,
  type CustomResourceCreatePayload, type CustomResourcePatchPayload, type HubAccessMode, type HubCategory,
  type HubPresetBlueprint, type HubResourceItem, type ResourceCredentialSummary,
} from '../../features/devices/hub-model';
import { categoryLabel } from './view';

export type ResourceStoreTab = 'all' | 'cn' | HubCategory;

export interface ResourceModalPorts {
  presets: readonly HubPresetBlueprint[];
  credentials?: readonly ResourceCredentialSummary[];
  editing?: HubResourceItem;
  initialFilter?: ResourceStoreTab;
  onCreate(payload: CustomResourceCreatePayload, probeAfter: boolean): Promise<void>;
  onUpdate(customId: string, payload: CustomResourcePatchPayload, probeAfter: boolean): Promise<void>;
  onOpenColab?(): void;
  onOpenGdrive?(): void;
  onOpenRemoteAccess?(): void;
  onOpenPairWizard?(): void;
  onOpenNetworkSettings?(): void;
  onOpenSettingsTab?(tab: string): void;
  onAskAgent?(): void;
  onClose?(): void;
}

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K, className = '', text?: string,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

const FALLBACK_PRESETS: readonly HubPresetBlueprint[] = [
  {
    id: 'baidu_pan', category: 'storage', subtype: 'baidu_pan',
    name: '百度网盘 (Baidu Netdisk)', provider: 'Baidu Pan Open API', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: true,
    endpoint_placeholder: 'https://pan.baidu.com',
    default_endpoint: 'https://pan.baidu.com',
    mount_placeholder: '/mnt/baidu-pan',
    default_subscription: '百度网盘 SVIP',
    region_group: 'cn', protocol: 'Baidu Open API / BDUSS',
    secret_label: 'Access Token 或 BDUSS Cookie',
    secret_placeholder: '填入开放平台 access_token，或直接填 BDUSS=...',
    setup_guide: '原生直连无需 rclone：方式一填入百度网盘开放平台 access_token；方式二在网页版 pan.baidu.com 登录后复制 Cookie 中的 BDUSS=...。',
    console_url: 'https://pan.baidu.com/union/console/applist',
    native_browse: true, badges: ['国内', '原生直连'],
  },
  {
    id: 'quark_pan', category: 'storage', subtype: 'quark_pan',
    name: '夸克网盘 (Quark Drive)', provider: 'Quark Cloud Drive API', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: true,
    endpoint_placeholder: 'https://drive-pc.quark.cn',
    default_endpoint: 'https://drive-pc.quark.cn',
    mount_placeholder: '/mnt/quark-pan',
    default_subscription: '夸克网盘 SVIP',
    region_group: 'cn', protocol: 'Quark Drive PC API',
    secret_label: '夸克网页版 Cookie',
    secret_placeholder: '粘贴 pan.quark.cn 请求头中的完整 Cookie',
    setup_guide: '原生直连无需挂载：浏览器登录 pan.quark.cn 后在 DevTools Network 复制任意接口请求头中的 Cookie 粘贴到凭据栏即可。',
    console_url: 'https://pan.quark.cn',
    native_browse: true, badges: ['国内', '原生直连'],
  },
  {
    id: 'aliyun_drive', category: 'storage', subtype: 'aliyun_drive',
    name: '阿里云盘 (Aliyun Drive)', provider: 'Alipan Open API', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: true,
    endpoint_placeholder: 'https://openapi.alipan.com',
    default_endpoint: 'https://openapi.alipan.com',
    mount_placeholder: '/mnt/aliyun-drive',
    default_subscription: '阿里云盘 SVIP',
    region_group: 'cn', protocol: 'Alipan Open API v1',
    secret_label: 'Alipan Access Token',
    secret_placeholder: '粘贴阿里云盘开放平台 access_token',
    setup_guide: '原生支持列目录、全文搜索、预览与上传。在阿里云盘开放平台获取 access_token 填入即可。',
    console_url: 'https://www.alipan.com/o/open',
    native_browse: true, badges: ['国内', '原生直连'],
  },
  {
    id: 'pan123', category: 'storage', subtype: 'pan123',
    name: '123云盘 (123Pan)', provider: '123Pan Open API', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: true,
    endpoint_placeholder: 'https://open-api.123pan.com',
    default_endpoint: 'https://open-api.123pan.com',
    mount_placeholder: '/mnt/123pan',
    default_subscription: '123云盘 VIP',
    region_group: 'cn', protocol: '123Pan Open API',
    secret_label: 'clientID:clientSecret 或 Access Token',
    secret_placeholder: 'clientID:clientSecret（自动换取 Token）或 access_token',
    setup_guide: '不限速高速网盘：支持填写 clientID:clientSecret 自动换取令牌，或直接填写 access_token。',
    console_url: 'https://www.123pan.com/developer',
    native_browse: true, badges: ['国内', '原生直连'],
  },
  {
    id: 'nutstore', category: 'storage', subtype: 'nutstore',
    name: '坚果云 (Nutstore WebDAV)', provider: 'Nutstore WebDAV', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: true,
    endpoint_placeholder: 'https://dav.jianguoyun.com/dav/',
    default_endpoint: 'https://dav.jianguoyun.com/dav/',
    mount_placeholder: '/mnt/nutstore',
    region_group: 'cn', protocol: 'WebDAV (RFC 4918)',
    secret_label: '邮箱:应用密码',
    secret_placeholder: 'your@email.com:应用专用密码',
    setup_guide: '在坚果云网页版「账户信息 -> 安全选项 -> 第三方应用管理」生成应用密码，凭据栏填写 邮箱:应用密码。',
    console_url: 'https://www.jianguoyun.com/d/home#/safety',
    native_browse: true, badges: ['国内', 'WebDAV'],
  },
  {
    id: 'alist', category: 'storage', subtype: 'alist',
    name: 'AList / OpenList 网盘聚合网关', provider: 'AList / OpenList (40+ 网盘)', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: true,
    endpoint_placeholder: 'http://127.0.0.1:5244',
    default_endpoint: 'http://127.0.0.1:5244',
    region_group: 'cn', protocol: 'AList REST API v3',
    secret_label: 'AList API Token 或 用户名:密码',
    secret_placeholder: 'alist-token... 或 admin:password',
    setup_guide: '一次接入即可汇聚 115、天翼云盘、迅雷云盘、移动云盘、PikPak 等 40+ 网盘。',
    console_url: 'https://alist.nn.ci/zh/',
    native_browse: true, badges: ['国内', '40+网盘聚合'],
  },
  {
    id: 'google_drive', category: 'storage', subtype: 'google_drive',
    name: 'Google Drive', provider: 'Google One / Drive API v3', action_kind: 'open_gdrive',
    supports_endpoint: false, supports_mount: false, supports_secret: false,
    default_subscription: 'Google One / Gemini',
    region_group: 'global', protocol: 'Google Drive API v3',
    native_browse: true, badges: ['海外', 'OAuth'],
  },
  {
    id: 's3_oss', category: 'storage', subtype: 's3_oss',
    name: '阿里云 OSS / 腾讯云 COS / S3 / R2', provider: 'S3-Compatible Object Storage', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: true,
    endpoint_placeholder: 'https://oss-cn-hangzhou.aliyuncs.com/my-bucket',
    mount_placeholder: '/mnt/s3-datasets',
    region_group: 'cn', protocol: 'AWS SigV4 / S3 XML',
    secret_label: 'AccessKeyId:AccessKeySecret',
    secret_placeholder: 'LTAI5t...:yourSecretKey',
    setup_guide: '内置原生 AWS SigV4 签名，直接浏览与读写阿里云 OSS、腾讯云 COS、七牛 Kodo、Cloudflare R2、MinIO 或 AWS S3。',
    native_browse: true, badges: ['对象存储', 'SigV4'],
  },
  {
    id: 'webdav', category: 'storage', subtype: 'webdav',
    name: 'WebDAV / NAS 私有云盘', provider: 'WebDAV / 群晖 / 威联通 / 飞牛 fnOS / Nextcloud', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: true,
    endpoint_placeholder: 'https://nas.example.com:5006/dav',
    mount_placeholder: '/mnt/webdav',
    region_group: 'global', protocol: 'WebDAV (RFC 4918)',
    secret_label: '用户名:密码 或 Bearer Token',
    secret_placeholder: 'username:password',
    native_browse: true, badges: ['NAS', 'WebDAV'],
  },
  {
    id: 'onedrive', category: 'storage', subtype: 'onedrive',
    name: 'OneDrive / SharePoint', provider: 'Microsoft Graph API', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: true,
    endpoint_placeholder: 'https://graph.microsoft.com/v1.0/me/drive',
    default_endpoint: 'https://graph.microsoft.com/v1.0/me/drive',
    region_group: 'global', protocol: 'Microsoft Graph API',
    secret_label: 'Microsoft Graph Access Token',
    secret_placeholder: 'eyJ0eXAiOiJKV1Qi...',
    native_browse: true, badges: ['海外', '原生直连'],
  },
  {
    id: 'dropbox', category: 'storage', subtype: 'dropbox',
    name: 'Dropbox', provider: 'Dropbox API v2', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: true,
    endpoint_placeholder: 'https://api.dropboxapi.com/2',
    default_endpoint: 'https://api.dropboxapi.com/2',
    region_group: 'global', protocol: 'Dropbox HTTP API v2',
    secret_label: 'Dropbox Access Token',
    secret_placeholder: 'sl.B...',
    native_browse: true, badges: ['海外', '原生直连'],
  },
  {
    id: 'rclone_mount', category: 'storage', subtype: 'rclone',
    name: 'Rclone / NFS / SMB 挂载目录', provider: 'Local / Network Mount', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: true, supports_secret: false,
    endpoint_placeholder: 'rclone://onedrive:projects', mount_placeholder: '/mnt/cloud-drive',
    region_group: 'local', protocol: 'POSIX Mount',
    native_browse: true, badges: ['本地挂载'],
  },
  {
    id: 'google_colab', category: 'compute', subtype: 'google_colab',
    name: 'Google Colab (Gemini)', provider: 'Google / Gemini', action_kind: 'open_colab',
    supports_endpoint: false, supports_mount: false, supports_secret: false,
    default_subscription: 'Gemini / Colab Pro',
    region_group: 'global', badges: ['免费GPU'],
  },
  {
    id: 'cn_gpu_cloud', category: 'compute', subtype: 'cloud_compute',
    name: '国内算力平台 (AutoDL / 恒源云 / 阿里云 PAI)', provider: 'AutoDL / 恒源云 / Featurize / PAI', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: false, supports_secret: true,
    endpoint_placeholder: 'https://u12345-8888.westb.seetacloud.com:8443',
    region_group: 'cn', protocol: 'Jupyter / OpenAI / HTTP',
    badges: ['国内', 'GPU算力'],
  },
  {
    id: 'ollama_local', category: 'compute', subtype: 'ollama',
    name: 'Ollama / vLLM / LM Studio 本地推理', provider: 'Local OpenAI-Compatible Runtime', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: false, supports_secret: true,
    endpoint_placeholder: 'http://127.0.0.1:11434/v1',
    default_endpoint: 'http://127.0.0.1:11434/v1',
    region_group: 'local', protocol: 'OpenAI API',
    badges: ['本地', '零成本'],
  },
  {
    id: 'obsidian_vault', category: 'knowledge', subtype: 'obsidian_vault',
    name: 'Obsidian / Logseq 知识库', provider: 'Local Markdown Vault', action_kind: 'custom_form',
    supports_endpoint: false, supports_mount: true, supports_secret: false,
    mount_placeholder: '/home/user/Documents/ObsidianVault',
    region_group: 'local', protocol: 'Markdown Vault',
    native_browse: true, badges: ['知识库', '本地'],
  },
  {
    id: 'feishu_yuque', category: 'knowledge', subtype: 'feishu_docs',
    name: '飞书文档 / 语雀 / 钉钉知识库', provider: 'Feishu / Yuque / DingTalk', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: false, supports_secret: true,
    endpoint_placeholder: 'https://www.yuque.com/api/v2/user',
    region_group: 'cn', protocol: 'REST API',
    badges: ['国内', '知识库'],
  },
  {
    id: 'notion_workspace', category: 'knowledge', subtype: 'notion',
    name: 'Notion 知识工作区', provider: 'Notion API', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: false, supports_secret: true,
    endpoint_placeholder: 'https://api.notion.com/v1/users/me',
    default_endpoint: 'https://api.notion.com/v1/users/me',
    region_group: 'global', protocol: 'Notion REST API',
    badges: ['海外', '知识库'],
  },
  {
    id: 'model_hub', category: 'knowledge', subtype: 'modelscope',
    name: '魔搭 ModelScope / HuggingFace 仓库', provider: 'ModelScope / HuggingFace', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: false, supports_secret: true,
    endpoint_placeholder: 'https://modelscope.cn',
    default_endpoint: 'https://modelscope.cn',
    region_group: 'cn', protocol: 'Model Hub API',
    badges: ['国内', '模型/数据集'],
  },
  {
    id: 'database_ds', category: 'knowledge', subtype: 'postgres',
    name: '数据库 / 向量库 (PostgreSQL / MySQL / Redis / Qdrant)', provider: 'Database / Vector Store', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: false, supports_secret: true,
    endpoint_placeholder: 'postgres://user@127.0.0.1:5432/research',
    region_group: 'local', protocol: 'SQL / Vector',
    badges: ['数据库'],
  },
  {
    id: 'remote_access', category: 'network', subtype: 'remote_access',
    name: '公网链接与手机扫码访问', provider: 'Cloudflare Tunnel / Tailscale / FRP', action_kind: 'open_remote_access',
    supports_endpoint: false, supports_mount: false, supports_secret: false,
    region_group: 'global', badges: ['移动端'],
  },
  {
    id: 'pair_node', category: 'nodes', subtype: 'paired_node',
    name: '配对电脑或服务器节点', provider: 'Tofu Node', action_kind: 'open_wizard',
    supports_endpoint: false, supports_mount: false, supports_secret: false,
    region_group: 'local', badges: ['节点'],
  },
  {
    id: 'network_endpoint', category: 'network', subtype: 'network_endpoint',
    name: '自定义网络路由 / 代理 / 内网服务', provider: 'Custom Network', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: false, supports_secret: true,
    endpoint_placeholder: 'https://internal-api.example.com/health',
    region_group: 'global',
  },
  {
    id: 'search_api', category: 'subscriptions', subtype: 'search_api',
    name: '联网搜索 API (博查 Bocha / Tavily / Brave / Jina)', provider: 'Search & Web Grounding API', action_kind: 'custom_form',
    supports_endpoint: true, supports_mount: false, supports_secret: true,
    endpoint_placeholder: 'https://api.bochaai.com/v1/web-search',
    region_group: 'cn', protocol: 'Search REST API',
    badges: ['国内', '搜索'],
  },
];

const STORE_TABS: ReadonlyArray<{ id: ResourceStoreTab; label: () => string }> = [
  { id: 'all', label: () => t('devicesPage.hub.store.tabAll') },
  { id: 'cn', label: () => t('devicesPage.hub.store.tabCn') },
  { id: 'storage', label: () => categoryLabel('storage') },
  { id: 'compute', label: () => categoryLabel('compute') },
  { id: 'knowledge', label: () => categoryLabel('knowledge') },
  { id: 'network', label: () => categoryLabel('network') },
  { id: 'subscriptions', label: () => categoryLabel('subscriptions') },
];

export function openResourceConnectModal(ports: ResourceModalPorts): () => void {
  const presets = ports.presets.length ? ports.presets : FALLBACK_PRESETS;
  const editing = ports.editing;
  const customId = editing
    ? (typeof editing.meta?.custom_id === 'string'
      ? editing.meta.custom_id
      : editing.id.replace(/^custom:/, ''))
    : null;

  // Match the blueprint for editing so setup guides & provider-specific secret hints still show!
  const matchedPreset = editing
    ? presets.find(bp => bp.subtype === editing.subtype)
    : undefined;

  let selectedBlueprint: HubPresetBlueprint | null = editing
    ? {
      id: matchedPreset?.id ?? editing.subtype,
      category: editing.category,
      subtype: editing.subtype,
      name: editing.name,
      provider: editing.provider ?? matchedPreset?.provider ?? '',
      action_kind: 'custom_form',
      supports_endpoint: matchedPreset?.supports_endpoint ?? true,
      supports_mount: matchedPreset?.supports_mount ?? (editing.category === 'storage' || editing.category === 'knowledge'),
      supports_secret: matchedPreset?.supports_secret ?? true,
      endpoint_placeholder: matchedPreset?.endpoint_placeholder,
      mount_placeholder: matchedPreset?.mount_placeholder,
      default_endpoint: matchedPreset?.default_endpoint,
      default_subscription: matchedPreset?.default_subscription,
      secret_label: matchedPreset?.secret_label,
      secret_placeholder: matchedPreset?.secret_placeholder,
      setup_guide: matchedPreset?.setup_guide,
      console_url: matchedPreset?.console_url,
      protocol: matchedPreset?.protocol,
      region_group: matchedPreset?.region_group,
    }
    : null;

  let activeTab: ResourceStoreTab = ports.initialFilter ?? 'all';
  let storeQuery = '';
  let errorText = '';
  let submitting = false;

  const body = el('div', 'rh-modal');
  const dialog = createDialog({
    title: editing ? t('devicesPage.hub.editTitle') : t('devicesPage.hub.connectTitle'),
    body,
    actions: [{ id: 'close', label: t('common.close') }],
  });
  dialog.el.classList.add('rh-modal-shell');

  const filterBlueprints = (): HubPresetBlueprint[] => {
    const q = storeQuery.trim().toLocaleLowerCase();
    return presets.filter(bp => {
      if (activeTab === 'cn' && bp.region_group !== 'cn') return false;
      if (activeTab !== 'all' && activeTab !== 'cn' && bp.category !== activeTab) return false;
      if (!q) return true;
      return [
        bp.id,
        bp.subtype,
        bp.name,
        bp.provider,
        bp.protocol ?? '',
        bp.setup_guide ?? '',
        ...(bp.badges ?? []),
      ].some(val => val.toLocaleLowerCase().includes(q));
    });
  };

  const renderBlueprints = () => {
    body.replaceChildren();
    body.append(el('p', 'rh-form__hint', t('devicesPage.hub.connectLead')));

    // Search + category/region tabs
    const bar = el('div', 'rh-store-bar');
    const searchIn = document.createElement('input');
    searchIn.type = 'search';
    searchIn.className = 'rh-form__input rh-store-search';
    searchIn.placeholder = t('devicesPage.hub.store.searchPlaceholder');
    searchIn.value = storeQuery;
    searchIn.addEventListener('input', () => {
      storeQuery = searchIn.value;
      renderGrid();
    });

    const tabs = el('div', 'rh-store-tabs');
    tabs.setAttribute('role', 'tablist');
    const syncTabs = () => {
      tabs.replaceChildren();
      for (const tab of STORE_TABS) {
        const btn = el('button', activeTab === tab.id ? 'rh-pill-btn rh-pill-btn--active' : 'rh-pill-btn', tab.label());
        btn.type = 'button';
        btn.dataset.storeTab = tab.id;
        btn.setAttribute('aria-pressed', activeTab === tab.id ? 'true' : 'false');
        btn.addEventListener('click', () => {
          activeTab = tab.id;
          syncTabs();
          renderGrid();
        });
        tabs.append(btn);
      }
    };
    syncTabs();
    bar.append(searchIn, tabs);
    body.append(bar);

    const gridWrap = el('div', 'rh-store-grid-wrap');
    body.append(gridWrap);

    const renderGrid = () => {
      gridWrap.replaceChildren();
      const filtered = filterBlueprints();
      if (!filtered.length) {
        gridWrap.append(el('p', 'rh-form__hint', t('devicesPage.hub.store.empty')));
        return;
      }
      const grid = el('div', 'rh-blueprints');
      for (const bp of filtered) {
        const btn = el('button', 'rh-blueprint');
        btn.type = 'button';
        btn.dataset.blueprintId = bp.id;
        const badgeRow = el('div', 'rh-blueprint__badges');
        badgeRow.append(el('span', 'ui-badge', categoryLabel(bp.category)));
        if (bp.region_group === 'cn') {
          badgeRow.append(el('span', 'rh-badge-cn', t('devicesPage.hub.badgeDomestic')));
        }
        if (bp.native_browse) {
          badgeRow.append(el('span', 'rh-badge-native', t('devicesPage.hub.badgeNativeApi')));
        }
        const title = el('span', 'rh-blueprint__title', bp.name);
        const prov = el('span', 'rh-blueprint__provider', bp.provider);
        btn.append(badgeRow, title, prov);
        if (bp.protocol) {
          btn.append(el('span', 'rh-blueprint__kind', bp.protocol));
        }
        btn.addEventListener('click', () => {
          if (bp.action_kind === 'open_colab') {
            dialog.close();
            ports.onOpenColab?.();
            return;
          }
          if (bp.action_kind === 'open_gdrive') {
            dialog.close();
            ports.onOpenGdrive?.();
            return;
          }
          if (bp.action_kind === 'open_remote_access') {
            dialog.close();
            ports.onOpenRemoteAccess?.();
            return;
          }
          if (bp.action_kind === 'open_wizard') {
            dialog.close();
            ports.onOpenPairWizard?.();
            return;
          }
          if (bp.action_kind === 'open_settings_subscriptions') {
            dialog.close();
            ports.onOpenSettingsTab?.('subscriptions');
            return;
          }
          if (bp.action_kind === 'open_settings_api') {
            dialog.close();
            ports.onOpenSettingsTab?.('api');
            return;
          }
          selectedBlueprint = bp;
          errorText = '';
          renderForm();
        });
        grid.append(btn);
      }
      gridWrap.append(grid);
    };
    renderGrid();

    const extras = el('div', 'ui-row ui-row--wrap');
    if (ports.onOpenNetworkSettings) {
      extras.append(createButton({
        label: t('devicesPage.hub.openProxySettings'),
        variant: 'secondary',
        size: 'sm',
        onClick: () => {
          dialog.close();
          ports.onOpenNetworkSettings?.();
        },
      }));
    }
    if (ports.onAskAgent) {
      extras.append(createButton({
        label: t('devicesPage.hub.askAgentConnect'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => {
          dialog.close();
          ports.onAskAgent?.();
        },
      }));
    }
    if (extras.childElementCount) body.append(extras);
  };

  const renderForm = () => {
    const bp = selectedBlueprint;
    if (!bp) { renderBlueprints(); return; }
    body.replaceChildren();
    let errorBanner: HTMLElement | null = null;
    const syncError = () => {
      errorBanner?.remove();
      errorBanner = null;
      if (!errorText) return;
      const alert = createAlert({ variant: 'error', title: errorText }).el;
      alert.classList.add('rh-modal-error');
      body.prepend(alert);
      errorBanner = alert;
    };
    syncError();

    // Provider setup guide callout (when preset supplies instructions or official console URL)
    if (bp.setup_guide || bp.console_url) {
      const guide = el('div', 'rh-setup-guide');
      const head = el('div', 'rh-setup-guide__head');
      head.append(el('strong', 'rh-setup-guide__title', t('devicesPage.hub.store.setupGuideTitle')));
      if (bp.console_url) {
        let safeConsoleHref = '';
        try {
          const parsed = new URL(bp.console_url);
          if (parsed.protocol === 'http:' || parsed.protocol === 'https:') safeConsoleHref = parsed.href;
        } catch { /* reject invalid or non-HTTP(S) console URL */ }
        if (safeConsoleHref) {
          const link = el('a', 'rh-setup-guide__link', t('devicesPage.hub.store.openConsole'));
          link.href = safeConsoleHref;
          link.target = '_blank';
          link.rel = 'noopener noreferrer';
          head.append(link);
        }
      }
      guide.append(head);
      if (bp.setup_guide) {
        guide.append(el('p', 'rh-setup-guide__body', bp.setup_guide));
      }
      body.append(guide);
    }

    const form = el('form', 'rh-form');
    const grid = el('div', 'rh-form__grid');

    const makeField = (
      labelText: string,
      control: HTMLElement,
      full = false,
      hint?: string,
    ) => {
      const wrap = el('label', full ? 'rh-form__field rh-form__field--full' : 'rh-form__field');
      wrap.append(el('span', 'rh-form__label', labelText), control);
      if (hint) wrap.append(el('span', 'rh-form__hint', hint));
      grid.append(wrap);
    };

    const nameInput = el('input', 'rh-form__input');
    nameInput.type = 'text';
    nameInput.required = true;
    nameInput.maxLength = 128;
    nameInput.value = editing ? editing.name : bp.name;
    makeField(t('devicesPage.hub.fieldName'), nameInput);

    const providerInput = el('input', 'rh-form__input');
    providerInput.type = 'text';
    providerInput.maxLength = 128;
    providerInput.value = editing ? (editing.provider ?? '') : bp.provider;
    makeField(t('devicesPage.hub.fieldProvider'), providerInput);

    const categorySelect = el('select', 'rh-form__select');
    const cats: HubCategory[] = ['storage', 'compute', 'knowledge', 'network', 'nodes', 'subscriptions'];
    for (const cat of cats) {
      const opt = document.createElement('option');
      opt.value = cat;
      opt.textContent = categoryLabel(cat);
      opt.selected = (editing?.category ?? bp.category) === cat;
      categorySelect.append(opt);
    }
    makeField(t('devicesPage.hub.fieldCategory'), categorySelect);

    const accessSelect = el('select', 'rh-form__select');
    const modes: Array<{ value: '' | HubAccessMode; label: string }> = [
      { value: 'read_write', label: t('devicesPage.hub.modeRw') },
      { value: 'read_only', label: t('devicesPage.hub.modeRo') },
      { value: '', label: '—' },
    ];
    const initialMode = editing?.access_mode
      ?? (bp.category === 'storage' || bp.category === 'knowledge' ? 'read_write' : '');
    for (const mode of modes) {
      const opt = document.createElement('option');
      opt.value = mode.value;
      opt.textContent = mode.label;
      opt.selected = initialMode === mode.value;
      accessSelect.append(opt);
    }
    makeField(t('devicesPage.hub.fieldAccessMode'), accessSelect);

    const endpointInput = el('input', 'rh-form__input');
    endpointInput.type = 'text';
    endpointInput.maxLength = 2048;
    endpointInput.placeholder = bp.endpoint_placeholder ?? 'https://... / s3://... / baidupan://... / quark://...';
    endpointInput.value = editing?.endpoint ?? bp.default_endpoint ?? '';
    if (bp.supports_endpoint || editing?.endpoint) {
      makeField(t('devicesPage.hub.fieldEndpoint'), endpointInput, true, t('devicesPage.hub.endpointHint'));
    }

    const mountInput = el('input', 'rh-form__input');
    mountInput.type = 'text';
    mountInput.maxLength = 1024;
    mountInput.placeholder = bp.mount_placeholder ?? '/mnt/cloud-drive';
    mountInput.value = editing?.mount_path ?? '';
    if (bp.supports_mount || editing?.mount_path) {
      makeField(t('devicesPage.hub.fieldMountPath'), mountInput, false);
    }

    const subInput = el('input', 'rh-form__input');
    subInput.type = 'text';
    subInput.maxLength = 128;
    subInput.placeholder = '百度网盘 SVIP / 夸克 SVIP / Gemini Pro / AWS';
    subInput.value = editing?.linked_subscription ?? bp.default_subscription ?? '';
    makeField(t('devicesPage.hub.fieldSubscription'), subInput, !(bp.supports_mount || editing?.mount_path));

    const secretInput = el('input', 'rh-form__input');
    secretInput.type = 'password';
    secretInput.autocomplete = 'new-password';
    secretInput.placeholder = editing?.has_secret
      ? t('devicesPage.hub.secretKeepHint')
      : (bp.secret_placeholder || t('devicesPage.hub.secretPlaceholder'));

    const family = bp.provider_family || providerFamilyForSubtype(bp.subtype);
    const managedCredentials = (ports.credentials ?? []).filter(c => c.managed);
    const matchingCredentials = managedCredentials.filter(c => c.provider_family === family);
    const otherCredentials = managedCredentials.filter(c => c.provider_family !== family);
    type SecretMode = 'reuse' | 'new_shared' | 'inline';
    let secretMode: SecretMode = editing?.credential_id
      ? 'reuse'
      : (!editing && matchingCredentials.length > 0)
        ? 'reuse'
        : (!editing && bp.supports_secret)
          ? 'new_shared'
          : 'inline';
    let selectedCredId = editing?.credential_id
      ?? matchingCredentials[0]?.id
      ?? managedCredentials[0]?.id
      ?? '';

    let credSelect: HTMLSelectElement | null = null;
    let sharedNameInput: HTMLInputElement | null = null;
    if (bp.supports_secret || editing?.has_secret) {
      const secretSection = el('div', 'rh-form__field rh-form__field--full rh-cred-picker');
      secretSection.append(el('span', 'rh-form__label', bp.secret_label || t('devicesPage.hub.fieldSecret')));

      const modeRow = el('div', 'rh-cred-modes');
      const modes: Array<{ id: SecretMode; label: string; enabled: boolean }> = [
        {
          id: 'reuse',
          label: matchingCredentials.length
            ? t('devicesPage.hub.credentials.modeReuseMatched', { count: String(matchingCredentials.length) })
            : t('devicesPage.hub.credentials.modeReuse'),
          enabled: managedCredentials.length > 0,
        },
        {
          id: 'new_shared',
          label: t('devicesPage.hub.credentials.modeNewShared'),
          enabled: true,
        },
        {
          id: 'inline',
          label: t('devicesPage.hub.credentials.modeInline'),
          enabled: true,
        },
      ];

      const reuseWrap = el('div', 'rh-cred-sub');
      credSelect = document.createElement('select');
      credSelect.className = 'rh-cred-select';
      credSelect.dataset.hubCredentialSelect = 'true';
      const appendGroup = (label: string, rows: readonly ResourceCredentialSummary[]) => {
        if (!rows.length) return;
        const group = document.createElement('optgroup');
        group.label = label;
        for (const cred of rows) {
          const opt = document.createElement('option');
          opt.value = cred.id;
          const metaParts = [cred.account_hint];
          if (cred.linked_resource_names.length) {
            metaParts.push(t('devicesPage.hub.credentials.usedCount', { count: String(cred.linked_resource_names.length) }));
          }
          const suffix = metaParts.filter(Boolean).join(' · ');
          opt.textContent = suffix ? `${cred.name} (${suffix})` : cred.name;
          opt.selected = cred.id === selectedCredId;
          group.append(opt);
        }
        credSelect!.append(group);
      };
      appendGroup(t('devicesPage.hub.credentials.groupRecommended'), matchingCredentials);
      appendGroup(t('devicesPage.hub.credentials.groupOther'), otherCredentials);
      credSelect.addEventListener('change', () => { selectedCredId = credSelect!.value; });
      reuseWrap.append(
        credSelect,
        el('span', 'rh-form__hint', t('devicesPage.hub.credentials.reuseHint')),
      );

      const secretEntryWrap = el('div', 'rh-cred-sub');
      secretEntryWrap.append(secretInput);

      sharedNameInput = document.createElement('input');
      sharedNameInput.type = 'text';
      sharedNameInput.className = 'rh-cred-name-input';
      sharedNameInput.maxLength = 128;
      sharedNameInput.placeholder = t('devicesPage.hub.credentials.saveAsNamePlaceholder');
      sharedNameInput.value = `${(bp.provider || bp.name).slice(0, 48)} · ${t('devicesPage.hub.credentials.defaultSuffix')}`;
      const sharedNameWrap = el('div', 'rh-cred-sub');
      sharedNameWrap.append(
        sharedNameInput,
        el('span', 'rh-form__hint', t('devicesPage.hub.credentials.newSharedHint')),
      );

      const modeButtons: Array<{ id: SecretMode; btn: HTMLButtonElement }> = [];
      const syncSecretMode = () => {
        for (const entry of modeButtons) {
          const active = entry.id === secretMode;
          entry.btn.className = active ? 'rh-pill-btn rh-pill-btn--active' : 'rh-pill-btn';
          entry.btn.setAttribute('aria-pressed', active ? 'true' : 'false');
        }
        reuseWrap.hidden = secretMode !== 'reuse';
        secretEntryWrap.hidden = secretMode === 'reuse';
        sharedNameWrap.hidden = secretMode !== 'new_shared';
      };

      for (const m of modes) {
        if (!m.enabled) continue;
        const btn = el('button', 'rh-pill-btn', m.label);
        btn.type = 'button';
        btn.dataset.credMode = m.id;
        btn.addEventListener('click', () => {
          secretMode = m.id;
          syncSecretMode();
        });
        modeButtons.push({ id: m.id, btn });
        modeRow.append(btn);
      }
      secretSection.append(modeRow, reuseWrap, secretEntryWrap, sharedNameWrap, el('span', 'rh-form__hint', t('devicesPage.hub.secretSealedNote')));
      syncSecretMode();
      grid.append(secretSection);
    }

    // Region & tags appended AFTER core inputs so indices 0..5 stay stable
    const regionInput = el('input', 'rh-form__input');
    regionInput.type = 'text';
    regionInput.maxLength = 64;
    regionInput.placeholder = t('devicesPage.hub.regionPlaceholder');
    const editingRegion = editing?.location && editing.location !== editing.mount_path
      ? editing.location
      : '';
    regionInput.value = editing ? editingRegion : (bp.region_group === 'cn' ? 'cn' : '');
    makeField(t('devicesPage.hub.fieldRegion'), regionInput);

    const tagsInput = el('input', 'rh-form__input');
    tagsInput.type = 'text';
    tagsInput.maxLength = 256;
    tagsInput.placeholder = t('devicesPage.hub.tagsPlaceholder');
    tagsInput.value = editing?.tags?.join(', ') ?? '';
    makeField(t('devicesPage.hub.fieldTags'), tagsInput);

    const notesInput = el('textarea', 'rh-form__textarea');
    notesInput.rows = 2;
    notesInput.maxLength = 1024;
    notesInput.value = editing?.notes ?? '';
    makeField(t('devicesPage.hub.fieldNotes'), notesInput, true);

    form.append(grid);

    const probeCheckWrap = el('label', 'rh-form__check');
    const probeCheck = document.createElement('input');
    probeCheck.type = 'checkbox';
    probeCheck.checked = true;
    probeCheckWrap.append(probeCheck, el('span', '', t('devicesPage.hub.probeOnSave')));
    form.append(probeCheckWrap);

    let enabledCheck: HTMLInputElement | null = null;
    let clearSecretCheck: HTMLInputElement | null = null;
    if (editing) {
      const enabledWrap = el('label', 'rh-form__check');
      enabledCheck = document.createElement('input');
      enabledCheck.type = 'checkbox';
      enabledCheck.checked = editing.enabled !== false;
      enabledWrap.append(enabledCheck, el('span', '', t('devicesPage.hub.fieldEnabled')));
      form.append(enabledWrap);

      if (editing.has_secret) {
        const clearWrap = el('label', 'rh-form__check');
        clearSecretCheck = document.createElement('input');
        clearSecretCheck.type = 'checkbox';
        clearSecretCheck.checked = false;
        clearWrap.append(clearSecretCheck, el('span', '', t('devicesPage.hub.fieldClearSecret')));
        form.append(clearWrap);
      }
    }

    const actions = el('div', 'rh-form__actions');
    if (!editing) {
      actions.append(createButton({
        label: t('devicesPage.hub.backBlueprints'),
        variant: 'ghost',
        size: 'sm',
        onClick: () => {
          selectedBlueprint = null;
          errorText = '';
          renderBlueprints();
        },
      }));
    }
    const submitBtn = createButton({
      label: editing ? t('devicesPage.hub.saveChanges') : t('devicesPage.hub.registerSave'),
      variant: 'primary',
      size: 'sm',
      type: 'submit',
      disabled: submitting,
    });
    actions.append(submitBtn);
    form.append(actions);

    form.addEventListener('submit', async event => {
      event.preventDefault();
      if (submitting) return;
      submitting = true;
      errorText = '';
      syncError();
      submitBtn.disabled = true;
      const modeVal = accessSelect.value as '' | HubAccessMode;
      const parsedTags = tagsInput.value
        .split(/[,，]/)
        .map(s => s.trim())
        .filter(Boolean);
      const wantsReuse = secretMode === 'reuse' && Boolean(credSelect?.value || selectedCredId);
      const chosenCredId = wantsReuse ? (credSelect?.value || selectedCredId) : undefined;
      const enteredSecret = !wantsReuse && secretInput.isConnected && secretInput.value ? secretInput.value : undefined;
      const saveCredName = secretMode === 'new_shared' && enteredSecret
        ? (sharedNameInput?.value.trim() || `${nameInput.value.trim()} · ${t('devicesPage.hub.credentials.defaultSuffix')}`)
        : undefined;
      const base: CustomResourceCreatePayload = {
        category: categorySelect.value as HubCategory,
        subtype: bp.subtype,
        name: nameInput.value.trim(),
        provider: providerInput.value.trim() || undefined,
        endpoint: endpointInput.isConnected ? (endpointInput.value.trim() || undefined) : undefined,
        mount_path: mountInput.isConnected ? (mountInput.value.trim() || undefined) : undefined,
        region: regionInput.value.trim() || undefined,
        access_mode: modeVal || undefined,
        linked_subscription: subInput.value.trim() || undefined,
        tags: parsedTags.length ? parsedTags : undefined,
        notes: notesInput.value.trim() || undefined,
        ...(chosenCredId ? { credential_id: chosenCredId } : {}),
        ...(enteredSecret ? { secret: enteredSecret } : {}),
        ...(saveCredName ? { save_credential_name: saveCredName } : {}),
      };
      try {
        if (editing && customId) {
          const patchPayload: CustomResourcePatchPayload = {
            category: categorySelect.value as HubCategory,
            subtype: bp.subtype,
            name: nameInput.value.trim(),
            provider: providerInput.value.trim(),
            ...(endpointInput.isConnected ? { endpoint: endpointInput.value.trim() } : {}),
            ...(mountInput.isConnected ? { mount_path: mountInput.value.trim() } : {}),
            region: regionInput.value.trim(),
            access_mode: modeVal || ('' as unknown as HubAccessMode),
            linked_subscription: subInput.value.trim(),
            tags: parsedTags,
            notes: notesInput.value.trim(),
            ...(chosenCredId && !clearSecretCheck?.checked ? { credential_id: chosenCredId } : {}),
            ...(enteredSecret && !clearSecretCheck?.checked ? { secret: enteredSecret } : {}),
            ...(saveCredName && !clearSecretCheck?.checked ? { save_credential_name: saveCredName } : {}),
            enabled: enabledCheck ? enabledCheck.checked : undefined,
            clear_secret: clearSecretCheck?.checked ? true : undefined,
            expected_version: editing.version,
          };
          await ports.onUpdate(customId, patchPayload, probeCheck.checked);
          toast(t('devicesPage.hub.savedToast', { name: base.name }), { variant: 'success' });
        } else {
          await ports.onCreate(base, probeCheck.checked);
          toast(t('devicesPage.hub.createdToast', { name: base.name }), { variant: 'success' });
        }
        dialog.close();
      } catch (err) {
        errorText = err instanceof Error ? err.message : String(err);
        submitting = false;
        submitBtn.disabled = false;
        syncError();
      }
    });

    body.append(form);
    window.setTimeout(() => nameInput.focus(), 0);
  };

  if (editing) renderForm();
  else renderBlueprints();

  void dialog.open().then(() => { ports.onClose?.(); });
  return () => { dialog.close(); };
}
