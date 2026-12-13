/** Unified localized metadata, pricing badges, quota capability labels, and
 * step-by-step onboarding guides for EVERY ToFu subscription.
 *
 * Pure presentation metadata: never mutates state or touches credentials.
 * Expanded automatically when a subscription is unconnected, and collapsed into
 * a compact disclosure once connected so detail pages stay calm and scannable.
 */
import {t} from '../../i18n';
import {createDisclosureSummary} from '../../ui';

export type QuotaCapability = 'live_api' | 'console_only' | 'local_cli';

export interface SubscriptionGuideSpec {
  readonly provider: string;
  readonly nameZh: string;
  readonly nameEn: string;
  readonly summaryZh: string;
  readonly summaryEn: string;
  readonly priceHintZh: string;
  readonly priceHintEn: string;
  readonly quotaCapability: QuotaCapability;
  readonly consoleUrl?: string;
  readonly docsUrl?: string;
  readonly stepsZh: readonly string[];
  readonly stepsEn: readonly string[];
  readonly tipZh?: string;
  readonly tipEn?: string;
}

const GUIDES: Record<string, SubscriptionGuideSpec> = {
  codex: {
    provider: 'codex',
    nameZh: 'Codex 订阅',
    nameEn: 'Codex Subscription',
    summaryZh: 'ChatGPT Plus / Pro 账号 · 支持 5h/7d 实时额度与多账号',
    summaryEn: 'ChatGPT Plus / Pro OAuth · Live 5h/7d quota & multi-account',
    priceHintZh: '$20/月起',
    priceHintEn: 'From $20/mo',
    quotaCapability: 'live_api',
    docsUrl: 'https://help.openai.com/en/articles/9793128-what-is-chatgpt-pro',
    stepsZh: [
      '若本机已登录 Codex CLI，可直接在下方「一键复用本机登录」，无需重新授权。',
      '也可点击「连接 ChatGPT」浏览器授权，或在远程服务器上使用「设备码登录」。',
      '连接后自动同步可用模型并拉取 5 小时 / 7 天实时额度；可在「账号」区添加多个账号切换。',
    ],
    stepsEn: [
      'If Codex CLI is already signed in on this host, reuse the local login in one click.',
      'Or click Connect ChatGPT for browser OAuth, or Device Code Login on remote servers.',
      'Models and live 5h/7d usage windows sync automatically; add extra accounts under Accounts.',
    ],
    tipZh: '若订阅额度临时耗尽，可在底部配置「API 增金」自动无缝接力 OpenAI API 余额。',
    tipEn: 'Configure Companion API Credit below to overflow smoothly to OpenAI API balance when quota runs low.',
  },
  claude: {
    provider: 'claude',
    nameZh: 'Claude 订阅',
    nameEn: 'Claude (Pro / Max)',
    summaryZh: 'Anthropic Pro / Max / Ultra · 支持 5h/7d 实时额度',
    summaryEn: 'Anthropic Pro / Max / Ultra · Live 5h/7d quota meters',
    priceHintZh: '$20/月起',
    priceHintEn: 'From $20/mo',
    quotaCapability: 'live_api',
    docsUrl: 'https://support.claude.com/en/articles/11049741-what-is-the-max-plan',
    stepsZh: [
      '点击上方「连接 Claude」，在弹出的 Anthropic 官方授权页登录你的 Pro / Max / Ultra 账号。',
      '授权完成后会自动回调；若页面显示授权码，将其粘贴到下方输入框并点击「继续」。',
      '连接后自动拉取 5 小时与 7 天实时额度窗口，并开启 Claude 模型路由。',
    ],
    stepsEn: [
      'Click Connect Claude and sign in with your Anthropic Pro, Max, or Ultra account.',
      'Authorization returns automatically; if a code is shown, paste it into the box and submit.',
      'Live 5h and 7d quota meters and Claude model routes activate automatically.',
    ],
    tipZh: '可在底部绑定 Anthropic API Key 作为「API 增金」，在订阅触顶时自动溢出兜底。',
    tipEn: 'Add an Anthropic API key under Companion API Credit as automatic overflow capacity.',
  },
  antigravity: {
    provider: 'antigravity',
    nameZh: 'Antigravity (Google)',
    nameEn: 'Antigravity (Google)',
    summaryZh: '通过本机官方 agy CLI 复用 Google AI Plus / Pro / Ultra 会话',
    summaryEn: 'Connects Google AI Plus / Pro / Ultra via official local agy CLI',
    priceHintZh: '$4.99/月起',
    priceHintEn: 'From $4.99/mo',
    quotaCapability: 'local_cli',
    docsUrl: 'https://antigravity.google',
    stepsZh: [
      '首次打开时 Tofu 会自动检测并安装官方 Antigravity CLI（agy）。',
      '点击「连接 Google」在浏览器完成官方授权，凭据仅保存在本机系统钥匙串中。',
      '连接成功后点击「刷新模型」同步最新 Gemini / Claude 模型，并在模型列表直接调用。',
    ],
    stepsEn: [
      'Tofu automatically checks for and installs the official Antigravity CLI (agy).',
      'Click Connect Google to sign in; credentials stay inside your OS keyring.',
      'Refresh models to publish the latest catalog directly into your model picker.',
    ],
    tipZh: 'Google 不对外提供第三方数字额度 API，额度状态请在官方客户端或 CLI 内查看。',
    tipEn: 'Google does not publish a third-party numeric quota API; view quota inside the official CLI.',
  },
  catpaw: {
    provider: 'catpaw',
    nameZh: 'CatPaw (Credit Hub)',
    nameEn: 'CatPaw (Credit Hub)',
    summaryZh: '本机 mcli Credit Hub 网关一键接入',
    summaryEn: 'One-click import from local CatPaw CLI (mcli Credit Hub)',
    priceHintZh: '本机网关',
    priceHintEn: 'Local hub',
    quotaCapability: 'local_cli',
    stepsZh: [
      '先在本机终端安装并登录 CatPaw CLI（执行 mc --code 完成登录）。',
      '点击上方「从本机一键接入」，Tofu 会读取本机已授权的网关配置。',
      '接入成功后即可在聊天与模型管理中直接使用 Credit Hub 模型。',
    ],
    stepsEn: [
      'Install and sign in to CatPaw CLI on this host (run mc --code).',
      'Click One-click Local Import above to connect the local Credit Hub gateway.',
      'Models become available immediately in Chat and Settings → Providers.',
    ],
  },
  kimi: {
    provider: 'kimi',
    nameZh: 'Kimi Code',
    nameEn: 'Kimi Code',
    summaryZh: '月之暗面 Kimi 会员编程套餐 · 支持实时额度与多 Key 轮换',
    summaryEn: 'Moonshot Kimi membership coding plan · Live quota & multi-key',
    priceHintZh: '¥99/月起',
    priceHintEn: 'From ¥99/mo',
    quotaCapability: 'live_api',
    consoleUrl: 'https://www.kimi.com/code/console',
    docsUrl: 'https://www.kimi.com/code/docs/en/kimi-code/models.html',
    stepsZh: [
      '打开 Kimi Code 控制台，在「API Key」页面创建并复制你的专属会员套餐 Key。',
      '在下方「套餐 Key」区域点击「添加账号」，粘贴 Key 并设置易识别的别名。',
      '连接后自动验证模型并拉取实时剩余额度，支持添加多个会员 Key 轮换。',
    ],
    stepsEn: [
      'Open the Kimi Code Console and create your membership coding plan key.',
      'Click Add Account under Plan Keys below, paste the key, and optionally add an alias.',
      'Tofu verifies the membership model and reads live quota automatically.',
    ],
    tipZh: '请使用 Kimi Code 专属 Key（非 Moonshot 开放平台按量 Key）；按量 Key 可放在底部「API 增金」。',
    tipEn: 'Use your Kimi Code plan key here; put pay-as-you-go Moonshot API keys in Companion API Credit below.',
  },
  glm_coding_plan: {
    provider: 'glm_coding_plan',
    nameZh: '智谱 GLM Coding Plan',
    nameEn: 'Zhipu GLM Coding Plan',
    summaryZh: 'GLM-5.3 / 5.2 / 5.1 编码套餐 · 支持 5h/7d 实时额度查询',
    summaryEn: 'GLM-5.3 / 5.2 / 5.1 coding plan · Live 5h & 7d quota meters',
    priceHintZh: '¥49/月起',
    priceHintEn: 'From ¥49/mo',
    quotaCapability: 'live_api',
    consoleUrl: 'https://open.bigmodel.cn/usercenter/proj-mgmt/apikeys',
    docsUrl: 'https://docs.bigmodel.cn/cn/coding-plan/overview',
    stepsZh: [
      '在智谱开放平台开通 GLM Coding Plan（Lite / Pro / Max），前往控制台复制 API Key。',
      '在下方「账号」点击「添加账号」并粘贴 Key，Tofu 会自动绑定专属编码端点 /api/coding/paas/v4。',
      '接入后自动读取 5 小时滚动窗口与 7 天周窗口实时剩余额度。',
    ],
    stepsEn: [
      'Subscribe to Zhipu GLM Coding Plan (Lite/Pro/Max) and copy your API key from BigModel Console.',
      'Click Add Account below and paste the key; Tofu routes automatically to /api/coding/paas/v4.',
      'Live 5-hour rolling and 7-day weekly quota windows sync automatically.',
    ],
    tipZh: '按量付费的通用 BigModel API 端点（/api/paas/v4）可配置在底部「API 增金」用于超额兜底。',
    tipEn: 'Standard pay-as-you-go BigModel API keys (/api/paas/v4) belong under Companion API Credit below.',
  },
  bailian_token_plan: {
    provider: 'bailian_token_plan',
    nameZh: '阿里云百炼 Token Plan',
    nameEn: 'Alibaba Bailian Token Plan',
    summaryZh: '通义千问 Qwen4 / 3.8 个人与团队积分套餐 · 支持多 Key',
    summaryEn: 'Qwen4 / 3.8 monthly credit bundles on Beijing plan endpoint',
    priceHintZh: '¥39/月起',
    priceHintEn: 'From ¥39/mo',
    quotaCapability: 'console_only',
    consoleUrl: 'https://bailian.console.aliyun.com/cn-beijing/subscription/token-plan/personal',
    docsUrl: 'https://docs.bailian.console.aliyun.com/zh/model-studio/token-plan-personal-overview',
    stepsZh: [
      '打开阿里云百炼 Token Plan 专属控制台，在套餐页面创建专属 API Key。',
      '点击下方「添加账号」粘贴该 Key（Tofu 自动配置北京 Token Plan 专属接入地址）。',
      '接入完成后可在概览「性价比排名」中选择你的套餐档位（Lite / Essential / Standard / Pro）。',
    ],
    stepsEn: [
      'Open the Alibaba Bailian Token Plan console and generate a dedicated Token Plan key.',
      'Click Add Account below to save the key on the Beijing Token Plan endpoint.',
      'Choose your tier (Lite / Essential / Standard / Pro) in Value Ranking for exact cost tracking.',
    ],
    tipZh: '切勿混用 Coding Plan 或普通按量 DashScope Key；三者端点相互独立。额度请在百炼控制台查看。',
    tipEn: 'Do not mix Coding Plan or pay-as-you-go DashScope keys; each uses a separate endpoint. Check remaining credits in the Bailian console.',
  },
  bailian_coding_plan: {
    provider: 'bailian_coding_plan',
    nameZh: '阿里云百炼 Coding Plan',
    nameEn: 'Alibaba Bailian Coding Plan',
    summaryZh: '百炼编码订阅套餐（Pro） · 支持 Qwen / GLM 等编码模型',
    summaryEn: 'Alibaba Bailian Coding Plan (Pro) for coding agents',
    priceHintZh: '¥200/月',
    priceHintEn: '¥200/mo',
    quotaCapability: 'console_only',
    consoleUrl: 'https://bailian.console.aliyun.com/cn-beijing/subscription/coding-plan',
    docsUrl: 'https://help.aliyun.com/zh/model-studio/coding-plan',
    stepsZh: [
      '进入阿里云百炼 Coding Plan 控制台，创建专属 Coding Plan API Key。',
      '点击下方「添加账号」粘贴 Key，自动路由至百炼编码套餐专属接口。',
      '额度消耗情况请在阿里云百炼控制台查看，本地用量与性价比会自动统计。',
    ],
    stepsEn: [
      'Open Alibaba Bailian Coding Plan Console and create a Coding Plan key.',
      'Click Add Account below to link it to the dedicated Coding Plan endpoint.',
      'Remaining quota is shown in the Bailian console; local spend and value rank update automatically.',
    ],
    tipZh: '请勿将按量付费 DashScope Key 填入此处；按量 Key 可添加至底部「API 增金」。',
    tipEn: 'Keep pay-as-you-go DashScope keys in Companion API Credit below.',
  },
  ark_coding_plan: {
    provider: 'ark_coding_plan',
    nameZh: '火山方舟 Coding Plan',
    nameEn: 'Volcengine Ark Coding Plan',
    summaryZh: '豆包 Seed 2.1 / DeepSeek V4 / Kimi / GLM 多模型编码套餐',
    summaryEn: 'Doubao Seed 2.1 / DeepSeek V4 / Kimi / GLM coding plan',
    priceHintZh: '¥40/月起',
    priceHintEn: 'From ¥40/mo',
    quotaCapability: 'console_only',
    consoleUrl: 'https://ark.volcengine.com/region:cn-beijing/apikey',
    docsUrl: 'https://ark.volcengine.com/region:cn-beijing/docs/coding-plan-personal-plan-overview',
    stepsZh: [
      '在火山方舟开通个人 Coding Plan（Lite / Pro），前往 API Key 页面创建密钥。',
      '点击下方「添加账号」粘贴密钥，Tofu 会自动路由至编码专属端点 /api/coding/v3。',
      '可在概览「性价比排名」中选择 Lite（¥40/月）或 Pro（¥200/月）核算真实单价。',
    ],
    stepsEn: [
      'Subscribe to Volcengine Ark Coding Plan (Lite/Pro) and create an API key in the Ark console.',
      'Click Add Account below; Tofu routes to the dedicated /api/coding/v3 coding endpoint.',
      'Select Lite (¥40/mo) or Pro (¥200/mo) in Value Ranking to compute real unit cost.',
    ],
    tipZh: '普通 /api/v3 按量端点会单独计费，请仅将其配置在底部「API 增金」。',
    tipEn: 'Standard /api/v3 pay-as-you-go billing belongs in Companion API Credit below.',
  },
  tencent_coding_plan: {
    provider: 'tencent_coding_plan',
    nameZh: '腾讯云 Coding Plan',
    nameEn: 'Tencent Cloud Coding Plan',
    summaryZh: '腾讯云 TokenHub 编码套餐（Lite / Pro） · 多模型覆盖',
    summaryEn: 'Tencent Cloud TokenHub Coding Plan (Lite / Pro)',
    priceHintZh: '¥40/月起',
    priceHintEn: 'From ¥40/mo',
    quotaCapability: 'console_only',
    consoleUrl: 'https://console.cloud.tencent.com/tokenhub/codingplan',
    docsUrl: 'https://cloud.tencent.com.cn/document/product/1823/130092',
    stepsZh: [
      '在腾讯云 TokenHub 控制台开通 Coding Plan（Lite / Pro）并生成套餐密钥。',
      '点击下方「添加账号」粘贴密钥即可启用套餐内的多款编码模型。',
      '在「性价比排名」中选择你的套餐档位即可实时核算百万 Token 成本。',
    ],
    stepsEn: [
      'Activate Tencent Cloud TokenHub Coding Plan (Lite/Pro) and generate a plan key.',
      'Click Add Account below to connect and enable plan models.',
      'Select Lite or Pro in Value Ranking to track effective cost per 1M tokens.',
    ],
    tipZh: '腾讯云未公开纯 Key 实时查额接口，剩余配额请点击上方链接前往控制台查看。',
    tipEn: 'Remaining quota is displayed in the Tencent Cloud console.',
  },
  minimax_mplan: {
    provider: 'minimax_mplan',
    nameZh: 'MiniMax M Plan',
    nameEn: 'MiniMax M Plan',
    summaryZh: 'MiniMax M2.5 / M2.7 编程与长上下文月度订阅套餐',
    summaryEn: 'MiniMax M Plan monthly coding tiers (Go / Explore / Build / Scale)',
    priceHintZh: '¥49/月起',
    priceHintEn: 'From ¥49/mo',
    quotaCapability: 'console_only',
    consoleUrl: 'https://platform.minimax.cn/console/plan',
    docsUrl: 'https://platform.minimax.cn/docs/m-plan/faq',
    stepsZh: [
      '登录 MiniMax 开放平台开通 M Plan（Go / Explore / Build / Scale），在套餐控制台复制专属 API Key。',
      '点击下方「添加账号」粘贴 Key，即可调用 M Plan 专属模型。',
      '可在概览「性价比排名」中选择对应档位对比实际 Token 成本。',
    ],
    stepsEn: [
      'Subscribe to MiniMax M Plan (Go/Explore/Build/Scale) and copy your plan key.',
      'Click Add Account below to connect your M Plan key.',
      'Pick your tier in Value Ranking to compare effective unit cost.',
    ],
    tipZh: 'MiniMax 额度查询接口需要浏览器登录 Cookie，因此暂不支持 API Key 直查，请在控制台查看余量。',
    tipEn: 'MiniMax quota endpoint requires web session cookies; check remaining balance in the MiniMax console.',
  },
  baidu_token_plan: {
    provider: 'baidu_token_plan',
    nameZh: '百度千帆 Token Plan',
    nameEn: 'Baidu Qianfan Token Plan',
    summaryZh: '文心 ERNIE 5.1 / DeepSeek / GLM / Kimi 个人多模型 Token 套餐',
    summaryEn: 'ERNIE 5.1 / DeepSeek / GLM / Kimi personal Token Plan bundles',
    priceHintZh: '¥9.9/月起',
    priceHintEn: 'From ¥9.9/mo',
    quotaCapability: 'console_only',
    consoleUrl: 'https://console.bce.baidu.com/iam/#/iam/apikey/list',
    docsUrl: 'https://cloud.baidu.com/doc/qianfan-api/index.html',
    stepsZh: [
      '在百度智能云千帆控制台开通个人 Token Plan（Mini / Lite / Pro / Max），前往 IAM 页面创建 API Key。',
      '点击下方「添加账号」粘贴 API Key，Tofu 自动路由至 /v2/tokenplan/personal 专属端点。',
      '在概览「性价比排名」选择档位即可自动核算单价；剩余额度可在百度千帆控制台查看。',
    ],
    stepsEn: [
      'Activate Baidu Qianfan Personal Token Plan (Mini/Lite/Pro/Max) and create an API key.',
      'Click Add Account below; Tofu routes automatically to /v2/tokenplan/personal.',
      'Select your tier in Value Ranking to track unit cost; view remaining credits in Qianfan Console.',
    ],
    tipZh: '按量付费的普通千帆 /v2 接口可在底部「API 增金」绑定，用于套餐用尽后自动接力。',
    tipEn: 'Standard pay-as-you-go Qianfan /v2 keys can be added under Companion API Credit below.',
  },
  opencode_go: {
    provider: 'opencode_go',
    nameZh: 'OpenCode',
    nameEn: 'OpenCode',
    summaryZh: '支持 OpenCode Go 套餐 Key（含实时额度）与免费本机 CLI 双通道',
    summaryEn: 'OpenCode Go plan key (live quota) + free local OpenCode CLI',
    priceHintZh: '$10/月起 · 含免费 CLI',
    priceHintEn: 'From $10/mo · Free CLI',
    quotaCapability: 'live_api',
    consoleUrl: 'https://opencode.ai/console/go',
    docsUrl: 'https://opencode.ai/docs/console/go/',
    stepsZh: [
      '免付费上手：下方「OpenCode CLI」会自动安装本机 CLI 并解锁免费模型，无需订阅。',
      '如需更高配额，可在 OpenCode Console 开通 Go / Go Plus 并复制 API Key，在下方「账号」添加。',
      'Go 套餐 Key 支持自动拉取月度/滚动实时剩余额度，并可叠加 OpenCode Zen 作为「API 增金」。',
    ],
    stepsEn: [
      'Start free: the OpenCode CLI card below installs the local CLI and unlocks free models.',
      'For higher limits, subscribe to OpenCode Go / Go Plus and add your plan key under Accounts.',
      'Go keys report live monthly quota automatically; pair with OpenCode Zen under API Credit.',
    ],
  },
  command_code: {
    provider: 'command_code',
    nameZh: 'Command Code',
    nameEn: 'Command Code',
    summaryZh: '多前沿模型编码订阅（Go / GOAT / Pro / Max） · 支持实时额度查询',
    summaryEn: 'Multi-model coding plan (Go / GOAT / Pro / Max) · Live quota',
    priceHintZh: '$1/月起',
    priceHintEn: 'From $1/mo',
    quotaCapability: 'live_api',
    consoleUrl: 'https://commandcode.ai/settings/keys',
    docsUrl: 'https://commandcode.ai/docs/reference/cli/models',
    stepsZh: [
      '前往 Command Code 设置页创建订阅 API Key。',
      '在下方「账号」点击「添加账号」粘贴 Key，支持多账号独立管理。',
      '连接后自动读取 5 小时滚动与周期实时额度，并在概览展示性价比。',
    ],
    stepsEn: [
      'Open Command Code Settings → Keys and generate a plan API key.',
      'Click Add Account below to link one or more keys.',
      'Live rolling quota windows and cost rankings update automatically.',
    ],
  },
  opendesign: {
    provider: 'opendesign',
    nameZh: 'Open Design',
    nameEn: 'Open Design',
    summaryZh: '设计、前端与多模态编码订阅套餐（Go / Go Plus）',
    summaryEn: 'Design & frontend coding subscription (Go / Go Plus)',
    priceHintZh: '$10/月起',
    priceHintEn: 'From $10/mo',
    quotaCapability: 'console_only',
    consoleUrl: 'https://open-design.ai/cloud/api-keys',
    docsUrl: 'https://open-design.ai/pricing/',
    stepsZh: [
      '登录 Open Design Cloud，在 API Keys 页面生成你的订阅密钥。',
      '点击下方「添加账号」粘贴密钥即可连接模型。',
      '在概览「性价比排名」选择 Go（$10/月）或 Go Plus（$20/月）即可追踪成本。',
    ],
    stepsEn: [
      'Sign in to Open Design Cloud and create a key on the API Keys page.',
      'Click Add Account below to connect the subscription.',
      'Select Go ($10/mo) or Go Plus ($20/mo) in Value Ranking to track unit cost.',
    ],
  },
};

function isZh(): boolean {
  const lang = (document.documentElement.lang || '').toLowerCase();
  return !lang || lang.startsWith('zh');
}

export function getSubscriptionGuide(provider: string): SubscriptionGuideSpec | null {
  return GUIDES[provider] ?? null;
}

export function subscriptionDisplayName(provider: string, fallback = ''): string {
  const spec = GUIDES[provider];
  if (!spec) return fallback || provider;
  return isZh() ? spec.nameZh : spec.nameEn;
}

export function subscriptionTileCaption(provider: string): string {
  const spec = GUIDES[provider];
  if (!spec) return '';
  return isZh() ? spec.summaryZh : spec.summaryEn;
}

export function subscriptionPriceHint(provider: string): string {
  const spec = GUIDES[provider];
  if (!spec) return '';
  return isZh() ? spec.priceHintZh : spec.priceHintEn;
}

export function subscriptionQuotaBadgeText(provider: string): string {
  const spec = GUIDES[provider];
  if (!spec) return '';
  if (spec.quotaCapability === 'live_api') return t('settings.subscriptionQuotaCapLive');
  if (spec.quotaCapability === 'local_cli') return t('settings.subscriptionQuotaCapCli');
  return t('settings.subscriptionQuotaCapConsole');
}

export interface RenderGuideOptions {
  provider: string;
  connected: boolean;
  consoleUrl?: string;
  docsUrl?: string;
}

/** Render an adaptive onboarding guide block: expanded when unconnected,
 * collapsed into a clean disclosure when already connected. */
export function renderSubscriptionGuide(host: HTMLElement, options: RenderGuideOptions): void {
  const spec = GUIDES[options.provider];
  if (!spec) {
    host.replaceChildren();
    host.hidden = true;
    return;
  }
  const doc = host.ownerDocument;
  const zh = isZh();
  const steps = zh ? spec.stepsZh : spec.stepsEn;
  const tip = zh ? spec.tipZh : spec.tipEn;
  const summaryText = zh ? spec.summaryZh : spec.summaryEn;
  const priceHint = zh ? spec.priceHintZh : spec.priceHintEn;
  const consoleHref = options.consoleUrl || spec.consoleUrl || '';
  const docsHref = options.docsUrl || spec.docsUrl || '';

  host.hidden = false;
  host.className = 'oauth-guide-host';

  const headerMeta = doc.createElement('div');
  headerMeta.className = 'oauth-guide-summary-bar';
  const desc = doc.createElement('p');
  desc.className = 'oauth-guide-subtitle';
  desc.textContent = summaryText;
  const chips = doc.createElement('div');
  chips.className = 'oauth-guide-chips';
  if (priceHint) {
    const price = doc.createElement('span');
    price.className = 'oauth-guide-chip';
    price.textContent = priceHint;
    chips.append(price);
  }
  const quotaCap = doc.createElement('span');
  quotaCap.className = `oauth-guide-chip oauth-guide-chip-${spec.quotaCapability}`;
  quotaCap.textContent = subscriptionQuotaBadgeText(options.provider);
  chips.append(quotaCap);
  headerMeta.append(desc, chips);

  const details = doc.createElement('details');
  details.className = 'oauth-guide-disclosure';
  details.open = !options.connected;

  const summary = createDisclosureSummary(doc);
  summary.classList.add('oauth-guide-disclosure-summary');
  summary.textContent = options.connected
    ? t('settings.subscriptionGuideToggleConnected')
    : t('settings.subscriptionGuideToggleUnconnected');

  const body = doc.createElement('div');
  body.className = 'oauth-guide-body';

  const list = doc.createElement('ol');
  list.className = 'oauth-guide-steps';
  steps.forEach((stepText, idx) => {
    const li = doc.createElement('li');
    li.className = 'oauth-guide-step';
    const num = doc.createElement('span');
    num.className = 'oauth-guide-step-num';
    num.textContent = String(idx + 1);
    const copy = doc.createElement('span');
    copy.className = 'oauth-guide-step-text';
    copy.textContent = stepText;
    li.append(num, copy);
    list.append(li);
  });
  body.append(list);

  if (tip) {
    const tipEl = doc.createElement('p');
    tipEl.className = 'oauth-guide-tip';
    tipEl.textContent = tip;
    body.append(tipEl);
  }

  const linkRow = doc.createElement('div');
  linkRow.className = 'oauth-guide-links';
  const addLink = (href: string, label: string) => {
    if (!href.startsWith('https://')) return;
    const a = doc.createElement('a');
    a.className = 'oauth-guide-link-pill';
    a.href = href;
    a.target = '_blank';
    a.rel = 'noopener noreferrer';
    a.textContent = `${label} ↗`;
    linkRow.append(a);
  };
  addLink(consoleHref, t('settings.subscriptionPlanGetKey'));
  addLink(docsHref, t('settings.subscriptionPlanTerms'));
  if (linkRow.childElementCount > 0) body.append(linkRow);

  details.append(summary, body);
  host.replaceChildren(headerMeta, details);
}
