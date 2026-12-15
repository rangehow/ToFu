/**
 * Pure schema-driven multimodal parameter state, subscription provenance
 * formatting, and cost estimation helpers (zero DOM, zero hardcoded models).
 */
import type {
  MediaCapabilitiesCatalog,
  MediaGenerationStatus,
  MediaModality,
  MediaModelCapability,
  ParameterField,
  PricingEstimate,
  SubscriptionSource,
} from './types';

export interface ModalityPresentation {
  readonly modality: MediaModality;
  readonly label: string;
  readonly shortLabel: string;
  readonly placeholder: string;
  readonly actionLabel: string;
  readonly emptyGuide: string;
  readonly iconPaths: readonly string[];
}

export const MODALITY_ORDER: readonly MediaModality[] = ['image', 'video', 'music', 'speech'];

export const MODALITY_META: Readonly<Record<MediaModality, ModalityPresentation>> = {
  image: {
    modality: 'image',
    label: '图片',
    shortLabel: '图片',
    placeholder: '描述想生成的画面构图、光线、材质或修改要求…',
    actionLabel: '生成图片',
    emptyGuide: '绑定 OpenAI / Google Gemini / MiniMax / 通义 / 火山 / 可灵 订阅即可自动解锁生图能力',
    iconPaths: [
      'M3 5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5Z',
      'M8.5 10a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3Z',
      'M21 15l-5-5L5 21',
    ],
  },
  video: {
    modality: 'video',
    label: '视频',
    shortLabel: '视频',
    placeholder: '描述镜头运动、场景氛围、主体动作（支持上传首帧 / 尾帧参考图）…',
    actionLabel: '生成视频',
    emptyGuide: '绑定 Google Gemini (Veo) / OpenAI (Sora) / MiniMax / 通义万相 / 火山 Seedance / 可灵 订阅即可自动解锁生视频',
    iconPaths: [
      'M2 7a2 2 0 0 1 2-2h11a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V7Z',
      'M17 10l5-3v10l-5-3v-4Z',
    ],
  },
  music: {
    modality: 'music',
    label: '音乐',
    shortLabel: '音乐',
    placeholder: '描述曲风、乐器编排、情绪与节奏（可在更多参数中填写歌词或切换纯音乐）…',
    actionLabel: '生成音乐',
    emptyGuide: '绑定 Google Gemini (Lyria) / MiniMax Music / Suno / OpenRouter 订阅即可自动解锁生音乐',
    iconPaths: [
      'M9 18V5l12-2v13',
      'M9 18a3 3 0 1 1-6 0 3 3 0 0 1 6 0Z',
      'M21 16a3 3 0 1 1-6 0 3 3 0 0 1 6 0Z',
    ],
  },
  speech: {
    modality: 'speech',
    label: '配音',
    shortLabel: '配音',
    placeholder: '输入需要朗读的旁白或台词正文，选择音色与语速即可生成高清配音…',
    actionLabel: '生成配音',
    emptyGuide: '绑定 OpenAI / Google Gemini TTS / MiniMax Speech / 通义 Qwen-TTS 订阅即可自动解锁配音',
    iconPaths: [
      'M12 2a3 3 0 0 0-3 3v7a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3Z',
      'M19 10v2a7 7 0 0 1-14 0v-2',
      'M12 19v3',
    ],
  },
};

export interface GroupedParameterFields {
  primary: ParameterField[];
  advanced: ParameterField[];
  reference: ParameterField[];
}

export function splitParameterFields(model: MediaModelCapability | null | undefined): GroupedParameterFields {
  const result: GroupedParameterFields = { primary: [], advanced: [], reference: [] };
  if (!model || !Array.isArray(model.parameters)) return result;
  for (const field of model.parameters) {
    if (field.group === 'primary') result.primary.push(field);
    else if (field.group === 'reference') result.reference.push(field);
    else result.advanced.push(field);
  }
  return result;
}

export function defaultParamsForModel(
  model: MediaModelCapability | null | undefined,
  existing: Record<string, unknown> = {},
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  if (!model || !Array.isArray(model.parameters)) return out;
  for (const field of model.parameters) {
    const prev = existing[field.key];
    if (prev !== undefined && prev !== null && prev !== '') {
      if (field.control_type === 'enum' && field.options?.length) {
        const match = field.options.find((opt) => String(opt.value) === String(prev));
        if (match) {
          out[field.key] = normalizeParamValue(field, prev);
          continue;
        }
      } else {
        out[field.key] = normalizeParamValue(field, prev);
        continue;
      }
    }
    if (field.default_value !== undefined && field.default_value !== null) {
      out[field.key] = normalizeParamValue(field, field.default_value);
    } else if (field.control_type === 'enum' && field.options?.length) {
      out[field.key] = normalizeParamValue(field, field.options[0].value);
    } else if (field.control_type === 'boolean') {
      out[field.key] = false;
    }
  }
  return out;
}

export function normalizeParamValue(field: ParameterField, raw: unknown): unknown {
  if (field.control_type === 'integer') {
    const n = Number(raw);
    if (!Number.isFinite(n)) return field.default_value ?? field.min ?? 1;
    let clamped = Math.round(n);
    if (typeof field.min === 'number') clamped = Math.max(field.min, clamped);
    if (typeof field.max === 'number') clamped = Math.min(field.max, clamped);
    return clamped;
  }
  if (field.control_type === 'number') {
    const n = Number(raw);
    if (!Number.isFinite(n)) return field.default_value ?? field.min ?? 1;
    let clamped = n;
    if (typeof field.min === 'number') clamped = Math.max(field.min, clamped);
    if (typeof field.max === 'number') clamped = Math.min(field.max, clamped);
    return Number(clamped.toFixed(2));
  }
  if (field.control_type === 'boolean') {
    if (typeof raw === 'boolean') return raw;
    return raw === 'true' || raw === '1' || raw === 1;
  }
  return raw;
}

export function sourceKindLabel(kind: SubscriptionSource['source_kind']): string {
  switch (kind) {
    case 'oauth': return 'OAuth 订阅';
    case 'plan_key': return '订阅计划';
    case 'api_credit': return 'API 备用额度';
    case 'api_key': return 'API Key';
    case 'local': return '本地服务';
    default: return '已连接';
  }
}

export function quotaStatusBadge(source: SubscriptionSource): {
  label: string;
  tone: 'ok' | 'warn' | 'err' | 'neutral';
} {
  const pct = typeof source.quota_remaining_percent === 'number'
    ? Math.max(0, Math.min(100, Math.round(source.quota_remaining_percent)))
    : null;
  switch (source.quota_status) {
    case 'ok':
      return { label: pct != null ? `余量 ${pct}%` : '配额正常', tone: 'ok' };
    case 'nearly_spent':
      return {
        label: source.overflow_available ? '即将用尽 · 可自动溢出' : '配额偏紧',
        tone: 'warn',
      };
    case 'exhausted':
      return {
        label: source.overflow_available ? '主配额已满 · 自动溢出' : '配额已用尽',
        tone: source.overflow_available ? 'warn' : 'err',
      };
    case 'cooldown':
      return {
        label: source.overflow_available ? '冷却中 · 备用通道就绪' : '通道冷却中',
        tone: 'warn',
      };
    default:
      return { label: sourceKindLabel(source.source_kind), tone: 'neutral' };
  }
}

export function formatSubscriptionProvenance(source: SubscriptionSource | null | undefined): string {
  if (!source) return '未绑定凭证';
  const alias = source.account_alias ? ` (${source.account_alias})` : '';
  const kind = sourceKindLabel(source.source_kind);
  const overflow = source.overflow_available ? ' · 自动溢出就绪' : '';
  return `${source.provider_name}${alias} · ${kind}${overflow}`;
}

export function formatPricingEstimate(
  estimate: PricingEstimate | null | undefined,
  params: Record<string, unknown> = {},
  promptText = '',
): string {
  if (!estimate) return '';
  if (estimate.included_in_subscription) {
    return '包含在订阅内';
  }
  const symbol = estimate.currency === 'CNY' ? '¥' : '$';
  if (!estimate.pricing_known || typeof estimate.unit_price !== 'number') {
    return '按官方通道计费';
  }
  const unitPrice = estimate.unit_price;
  const prefix = estimate.estimated ? '预估约 ' : '';
  switch (estimate.unit) {
    case 'per_image': {
      const count = Math.max(1, Number(params.n ?? params.count ?? 1) || 1);
      const total = unitPrice * count;
      return count > 1
        ? `${prefix}${symbol}${total.toFixed(3)}（${count} 张 × ${symbol}${unitPrice.toFixed(3)}）`
        : `${prefix}${symbol}${unitPrice.toFixed(3)} / 张`;
    }
    case 'per_second': {
      const secs = Math.max(1, Number(params.duration_s ?? 5) || 5);
      const total = unitPrice * secs;
      return `${prefix}${symbol}${total.toFixed(2)}（${secs}s × ${symbol}${unitPrice.toFixed(2)}/s）`;
    }
    case 'per_minute': {
      const mins = Math.max(0.25, (Number(params.duration_s ?? 30) || 30) / 60);
      const total = unitPrice * mins;
      return `${prefix}${symbol}${total.toFixed(3)}（${symbol}${unitPrice.toFixed(3)}/分钟）`;
    }
    case 'per_million_characters': {
      const chars = Math.max(1, promptText.trim().length || 200);
      const total = (unitPrice * chars) / 1_000_000;
      return `${prefix}${symbol}${total.toFixed(4)}（${symbol}${unitPrice.toFixed(2)}/百万字）`;
    }
    case 'per_request':
      return `${prefix}${symbol}${unitPrice.toFixed(3)} / 次`;
    case 'included_in_plan':
      return '包含在订阅内';
    default:
      return '按官方通道计费';
  }
}

export function modelsForModality(
  catalog: MediaCapabilitiesCatalog | null | undefined,
  modality: MediaModality,
): MediaModelCapability[] {
  if (!catalog || !Array.isArray(catalog.models)) return [];
  return catalog.models.filter((m) => m.modality === modality);
}

export function groupModelsByProvider(
  models: readonly MediaModelCapability[],
): Array<{ providerId: string; providerName: string; source: SubscriptionSource; models: MediaModelCapability[] }> {
  const map = new Map<string, {
    providerId: string;
    providerName: string;
    source: SubscriptionSource;
    models: MediaModelCapability[];
  }>();
  for (const model of models) {
    const key = model.provider_id || model.creator_id || 'default';
    let group = map.get(key);
    if (!group) {
      group = {
        providerId: model.provider_id,
        providerName: model.provider_name || model.provider_id,
        source: model.subscription_source,
        models: [],
      };
      map.set(key, group);
    }
    group.models.push(model);
  }
  return Array.from(map.values());
}

export interface ProgressStepView {
  key: MediaGenerationStatus;
  label: string;
  state: 'done' | 'active' | 'pending' | 'error';
}

const PROGRESS_STAGES: readonly { key: MediaGenerationStatus; label: string }[] = [
  { key: 'queued', label: '排队' },
  { key: 'submitting', label: '提交' },
  { key: 'rendering', label: '渲染' },
  { key: 'downloading', label: '落盘' },
  { key: 'ready', label: '完成' },
];

export function buildProgressSteps(status: MediaGenerationStatus): ProgressStepView[] {
  const order: Record<MediaGenerationStatus, number> = {
    queued: 0,
    submitting: 1,
    rendering: 2,
    downloading: 3,
    ready: 4,
    failed: 2,
    cancelled: 2,
  };
  const idx = order[status] ?? 0;
  return PROGRESS_STAGES.map((stage, i) => {
    if (status === 'ready') return { ...stage, state: 'done' };
    if (status === 'failed' || status === 'cancelled') {
      if (i < idx) return { ...stage, state: 'done' };
      if (i === idx) return { ...stage, state: 'error' };
      return { ...stage, state: 'pending' };
    }
    if (i < idx) return { ...stage, state: 'done' };
    if (i === idx) return { ...stage, state: 'active' };
    return { ...stage, state: 'pending' };
  });
}

export function isTerminalStatus(status: MediaGenerationStatus): boolean {
  return status === 'ready' || status === 'failed' || status === 'cancelled';
}

export function formatAudioClock(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return '00:00';
  const total = Math.floor(seconds);
  const mins = Math.floor(total / 60);
  const secs = total % 60;
  return `${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}`;
}

/** Deterministic calm editorial waveform heights (0.18..0.95) seeded by id/text. */
export function computeWaveformBars(seedText: string, barCount = 36): number[] {
  let h = 2166136261;
  for (let i = 0; i < seedText.length; i += 1) {
    h ^= seedText.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  const bars: number[] = [];
  for (let i = 0; i < barCount; i += 1) {
    h ^= (i + 1) * 0x9e3779b1;
    h = Math.imul(h, 16777619);
    const raw = ((h >>> 0) % 1000) / 1000;
    // Gentle editorial envelope: fuller in the middle, tapered at ends.
    const pos = i / Math.max(1, barCount - 1);
    const envelope = 0.45 + 0.55 * Math.sin(Math.PI * pos);
    const amp = 0.18 + raw * 0.77 * envelope;
    bars.push(Number(amp.toFixed(3)));
  }
  return bars;
}
