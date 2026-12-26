// @vitest-environment jsdom
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { setLanguage } from '../../i18n';
import zhMessages from '../../i18n/locales/zh.json';
import {
  MEDIA_GENERATION_CONTRACT_VERSION,
  type MediaCapabilitiesCatalog,
  type MediaGenerationJob,
} from './types';
import {
  buildProgressSteps,
  computeWaveformBars,
  defaultParamsForModel,
  formatPricingEstimate,
  formatSubscriptionProvenance,
  quotaStatusBadge,
  splitParameterFields,
} from './parameter-controls';
import {
  jobToMediaCardModel,
  renderUnifiedMediaCardHtml,
  wireUnifiedMediaCardInteractions,
} from './media-card';
import { UnifiedMediaStudioController, type MediaStudioApiClient } from './composer-bar';

beforeAll(async () => {
  const prevFetch = globalThis.fetch;
  globalThis.fetch = vi.fn(async () => new Response(JSON.stringify(zhMessages), {
    status: 200,
    headers: { 'content-type': 'application/json' },
  })) as unknown as typeof fetch;
  try {
    await setLanguage('zh');
  } finally {
    globalThis.fetch = prevFetch;
  }
});

function sampleCatalog(): MediaCapabilitiesCatalog {
  return {
    contract_version: MEDIA_GENERATION_CONTRACT_VERSION,
    modalities: [
      { modality: 'image', capability: 'image_gen', unlocked: true, model_count: 1, default_model_id: 'gemini-3.1-flash-image-preview', default_provider_id: 'oauth_google_gemini' },
      { modality: 'video', capability: 'video_gen', unlocked: true, model_count: 1, default_model_id: 'veo-3.1-generate-preview', default_provider_id: 'oauth_google_gemini' },
      { modality: 'music', capability: 'audio_gen', unlocked: true, model_count: 1, default_model_id: 'lyria-3-pro', default_provider_id: 'oauth_google_gemini' },
      { modality: 'speech', capability: 'tts', unlocked: true, model_count: 1, default_model_id: 'gemini-2.5-flash-preview-tts', default_provider_id: 'oauth_google_gemini' },
    ],
    subscriptions: [
      {
        source_kind: 'oauth',
        provider_id: 'oauth_google_gemini',
        provider_name: 'Google Gemini OAuth',
        subscription_id: 'google_gemini',
        channel_tier: 0,
        quota_status: 'ok',
        quota_remaining_percent: 82,
        overflow_available: true,
        unlocked_modalities: ['image', 'video', 'music', 'speech'],
      },
    ],
    models: [
      {
        creator_id: 'google',
        model_id: 'gemini-3.1-flash-image-preview',
        wire_model_id: 'gemini-3.1-flash-image-preview',
        display_name: 'Nano Banana 2',
        provider_id: 'oauth_google_gemini',
        provider_name: 'Google Gemini OAuth',
        offering_id: 'auto:google:img',
        deployment_id: 'auto:google:img:dep',
        modality: 'image',
        capability: 'image_gen',
        input_modalities: ['text', 'image'],
        output_modalities: ['image'],
        execution_protocol: 'sync',
        provider_adapter: 'google_gemini',
        supports_edit: true,
        supports_first_last_frame: false,
        supports_lyrics: false,
        supports_instrumental: false,
        supports_native_audio: false,
        parameters: [
          {
            key: 'aspect_ratio',
            label: '画幅比例',
            control_type: 'enum',
            group: 'primary',
            default_value: '1:1',
            options: [
              { value: '1:1', label: '1:1' },
              { value: '16:9', label: '16:9' },
            ],
          },
          {
            key: 'n',
            label: '张数',
            control_type: 'enum',
            group: 'primary',
            default_value: '1',
            options: [
              { value: '1', label: '1 张' },
              { value: '2', label: '2 张' },
              { value: '4', label: '4 张' },
            ],
          },
          {
            key: 'seed',
            label: '随机种子',
            control_type: 'integer',
            group: 'advanced',
            min: 0,
            max: 2147483647,
          },
          {
            key: 'reference_images',
            label: '参考图',
            control_type: 'media_ref_list',
            group: 'reference',
          },
        ],
        subscription_source: {
          source_kind: 'oauth',
          provider_id: 'oauth_google_gemini',
          provider_name: 'Google Gemini OAuth',
          subscription_id: 'google_gemini',
          channel_tier: 0,
          quota_status: 'ok',
          quota_remaining_percent: 82,
          overflow_available: true,
          unlocked_modalities: ['image', 'video', 'music', 'speech'],
        },
        pricing_estimate: {
          currency: 'USD',
          unit: 'included_in_plan',
          estimated: false,
          pricing_known: true,
          included_in_subscription: true,
        },
        priority: 10,
      },
      {
        creator_id: 'google',
        model_id: 'veo-3.1-generate-preview',
        wire_model_id: 'veo-3.1-generate-preview',
        display_name: 'Veo 3.1',
        provider_id: 'oauth_google_gemini',
        provider_name: 'Google Gemini OAuth',
        offering_id: 'auto:google:vid',
        deployment_id: 'auto:google:vid:dep',
        modality: 'video',
        capability: 'video_gen',
        input_modalities: ['text', 'image'],
        output_modalities: ['video'],
        execution_protocol: 'async_poll',
        provider_adapter: 'google_gemini',
        supports_edit: false,
        supports_first_last_frame: true,
        supports_lyrics: false,
        supports_instrumental: false,
        supports_native_audio: true,
        parameters: [
          {
            key: 'duration_s',
            label: '时长',
            control_type: 'enum',
            group: 'primary',
            default_value: '8',
            options: [{ value: '5', label: '5s' }, { value: '8', label: '8s' }],
          },
          {
            key: 'first_frame',
            label: '首帧参考图',
            control_type: 'media_ref',
            group: 'reference',
          },
          {
            key: 'last_frame',
            label: '尾帧参考图',
            control_type: 'media_ref',
            group: 'reference',
          },
        ],
        subscription_source: {
          source_kind: 'api_credit',
          provider_id: 'sub_credit_google_gemini',
          provider_name: 'Google Gemini API 额度',
          channel_tier: 1,
          quota_status: 'nearly_spent',
          overflow_available: true,
        },
        pricing_estimate: {
          currency: 'USD',
          unit: 'per_second',
          unit_price: 0.25,
          estimated: true,
          pricing_known: true,
          included_in_subscription: false,
        },
        priority: 20,
      },
      {
        creator_id: 'google',
        model_id: 'lyria-3-pro',
        wire_model_id: 'lyria-3-pro',
        display_name: 'Lyria 3 Pro',
        provider_id: 'oauth_google_gemini',
        provider_name: 'Google Gemini OAuth',
        offering_id: 'auto:google:mus',
        deployment_id: 'auto:google:mus:dep',
        modality: 'music',
        capability: 'audio_gen',
        input_modalities: ['text'],
        output_modalities: ['audio'],
        execution_protocol: 'sync',
        provider_adapter: 'google_gemini',
        supports_edit: false,
        supports_first_last_frame: false,
        supports_lyrics: true,
        supports_instrumental: true,
        supports_native_audio: true,
        parameters: [
          {
            key: 'instrumental',
            label: '纯音乐',
            control_type: 'boolean',
            group: 'primary',
            default_value: true,
          },
          {
            key: 'lyrics',
            label: '歌词',
            control_type: 'textarea',
            group: 'advanced',
            placeholder: '输入分段歌词…',
          },
        ],
        subscription_source: {
          source_kind: 'oauth',
          provider_id: 'oauth_google_gemini',
          provider_name: 'Google Gemini OAuth',
          channel_tier: 0,
          quota_status: 'ok',
          overflow_available: false,
        },
        pricing_estimate: {
          currency: 'USD',
          unit: 'included_in_plan',
          estimated: false,
          pricing_known: true,
          included_in_subscription: true,
        },
        priority: 30,
      },
      {
        creator_id: 'google',
        model_id: 'gemini-2.5-flash-preview-tts',
        wire_model_id: 'gemini-2.5-flash-preview-tts',
        display_name: 'Gemini 2.5 Flash TTS',
        provider_id: 'oauth_google_gemini',
        provider_name: 'Google Gemini OAuth',
        offering_id: 'auto:google:tts',
        deployment_id: 'auto:google:tts:dep',
        modality: 'speech',
        capability: 'tts',
        input_modalities: ['text'],
        output_modalities: ['audio'],
        execution_protocol: 'sync',
        provider_adapter: 'google_gemini',
        supports_edit: false,
        supports_first_last_frame: false,
        supports_lyrics: false,
        supports_instrumental: false,
        supports_native_audio: true,
        parameters: [
          {
            key: 'voice',
            label: '音色',
            control_type: 'enum',
            group: 'primary',
            default_value: 'Kore',
            options: [
              { value: 'Kore', label: 'Kore' },
              { value: 'Puck', label: 'Puck' },
            ],
          },
        ],
        subscription_source: {
          source_kind: 'oauth',
          provider_id: 'oauth_google_gemini',
          provider_name: 'Google Gemini OAuth',
          channel_tier: 0,
          quota_status: 'ok',
          overflow_available: false,
        },
        pricing_estimate: {
          currency: 'USD',
          unit: 'per_million_characters',
          unit_price: 15,
          estimated: true,
          pricing_known: true,
          included_in_subscription: false,
        },
        priority: 40,
      },
    ],
  };
}

describe('media-studio parameter controls & provenance', () => {
  it('derives defaults, groups parameters, and formats pricing & overflow provenance', () => {
    const catalog = sampleCatalog();
    const imgModel = catalog.models[0];
    const grouped = splitParameterFields(imgModel);
    expect(grouped.primary.map((f) => f.key)).toEqual(['aspect_ratio', 'n']);
    expect(grouped.advanced.map((f) => f.key)).toEqual(['seed']);
    expect(grouped.reference.map((f) => f.key)).toEqual(['reference_images']);

    const defaults = defaultParamsForModel(imgModel);
    expect(defaults).toEqual({ aspect_ratio: '1:1', n: '1' });

    expect(formatSubscriptionProvenance(imgModel.subscription_source)).toContain('OAuth 订阅');
    expect(formatSubscriptionProvenance(imgModel.subscription_source)).toContain('自动溢出就绪');
    expect(formatPricingEstimate(imgModel.pricing_estimate)).toBe('包含在订阅内');

    const vidModel = catalog.models[1];
    expect(formatPricingEstimate(vidModel.pricing_estimate, { duration_s: 8 })).toContain('$2.00');
    expect(quotaStatusBadge({
      source_kind: 'oauth',
      provider_id: 'oauth_codex',
      provider_name: 'ChatGPT OAuth',
      channel_tier: 0,
      quota_status: 'exhausted',
      overflow_available: true,
    })).toEqual({ label: '主配额已满 · 自动溢出', tone: 'warn' });
  });

  it('builds deterministic progress steppers and waveform envelopes', () => {
    const rendering = buildProgressSteps('rendering');
    expect(rendering.find((s) => s.key === 'queued')?.state).toBe('done');
    expect(rendering.find((s) => s.key === 'rendering')?.state).toBe('active');
    expect(rendering.find((s) => s.key === 'ready')?.state).toBe('pending');

    const barsA = computeWaveformBars('mgen_1', 36);
    const barsB = computeWaveformBars('mgen_1', 36);
    expect(barsA).toHaveLength(36);
    expect(barsA).toEqual(barsB);
    expect(barsA.every((v) => v >= 0.18 && v <= 0.96)).toBe(true);
  });
});

describe('unified media card renderer', () => {
  it('renders progress card, multi-image comparison card, video player, and audio waveform card', () => {
    const progressHtml = renderUnifiedMediaCardHtml({
      generationId: 'mgen_vid_1',
      modality: 'video',
      status: 'rendering',
      progressPercent: 48,
      stageMessage: 'Veo 3.1 正在渲染视频…',
      prompt: '晨雾中的山谷推镜',
      modelId: 'veo-3.1-generate-preview',
      assets: [],
    });
    expect(progressHtml).toContain('role="progressbar"');
    expect(progressHtml).toContain('aria-valuenow="48"');
    expect(progressHtml).toContain('取消任务');

    const multiImgHtml = renderUnifiedMediaCardHtml({
      generationId: 'mgen_img_1',
      modality: 'image',
      status: 'ready',
      prompt: '极简建筑光影',
      modelId: 'gemini-3.1-flash-image-preview',
      assets: [
        { assetId: 'a1', url: '/api/v4/media/assets/a1', modality: 'image', width: 1024, height: 1024, ok: true },
        { assetId: 'a2', url: '/api/v4/media/assets/a2', modality: 'image', width: 1024, height: 1024, ok: true },
      ],
    });
    expect(multiImgHtml).toContain('并排对比');
    expect(multiImgHtml).toContain('Remix 重绘');
    expect(multiImgHtml).toContain('导入幻灯片');
    expect(multiImgHtml).toContain('导入解说视频');
    expect(multiImgHtml).not.toContain('单抽');
    expect(multiImgHtml).not.toContain('连抽');

    const musicHtml = renderUnifiedMediaCardHtml({
      generationId: 'mgen_mus_1',
      modality: 'music',
      status: 'ready',
      prompt: '温暖钢琴独奏',
      lyrics: '[Verse 1]\nWarm light over the desk',
      modelId: 'lyria-3-pro',
      assets: [
        { assetId: 'm1', url: '/api/v4/media/assets/m1', modality: 'music', durationSeconds: 32, ok: true },
      ],
    });
    expect(musicHtml).toContain('ms-audio-player');
    expect(musicHtml).toContain('ms-wave-svg');
    expect(musicHtml).toContain('查看歌词 / 文本');

    const host = document.createElement('div');
    host.innerHTML = multiImgHtml;
    const remixSpy = vi.fn();
    wireUnifiedMediaCardInteractions(host, () => ({
      generationId: 'mgen_img_1',
      modality: 'image',
      status: 'ready',
      prompt: '极简建筑光影',
      modelId: 'gemini-3.1-flash-image-preview',
      assets: [{ assetId: 'a1', url: '/api/v4/media/assets/a1', modality: 'image', ok: true }],
    }), { onRemix: remixSpy });

    host.querySelector<HTMLButtonElement>('[data-media-action="toggle-compare"]')?.click();
    expect(host.querySelector('.ms-image-grid')?.classList.contains('is-compare')).toBe(true);
    host.querySelector<HTMLButtonElement>('[data-media-action="remix"]')?.click();
    expect(remixSpy).toHaveBeenCalledTimes(1);
  });
});

describe('UnifiedMediaStudioController', () => {
  beforeEach(() => {
    document.body.innerHTML = '<textarea id="userInput"></textarea><div id="igModeToolbar"></div>';
  });

  it('switches across all 4 unlocked modalities, submits via /api/v4/media/generations, and handles PushHub live updates', async () => {
    const pushHandlers: Array<(frame: Record<string, unknown>) => void> = [];
    const focusSpy = vi.fn();
    const createSpy = vi.fn().mockResolvedValue({
      generation_id: 'mgen_vid_live',
      owner_user_id: 1,
      tenant_id: 'default',
      modality: 'video',
      status: 'queued',
      progress_percent: 5,
      stage_message: '任务已入队…',
      prompt: '清晨海边日出',
      model_id: 'veo-3.1-generate-preview',
      creator_id: 'google',
      wire_model_id: 'veo-3.1-generate-preview',
      provider_id: 'oauth_google_gemini',
      provider_name: 'Google Gemini OAuth',
      provider_adapter: 'google_gemini',
      execution_protocol: 'async_poll',
      subscription_source: sampleCatalog().subscriptions[0],
      params: { duration_s: '8' },
      input_refs: [],
      assets: [],
      created_at_ms: 1000,
      updated_at_ms: 1000,
    });
    const getSpy = vi.fn().mockResolvedValue({
      generation_id: 'mgen_vid_live',
      owner_user_id: 1,
      tenant_id: 'default',
      modality: 'video',
      status: 'ready',
      progress_percent: 100,
      stage_message: '生成完成',
      prompt: '清晨海边日出',
      model_id: 'veo-3.1-generate-preview',
      creator_id: 'google',
      wire_model_id: 'veo-3.1-generate-preview',
      provider_id: 'oauth_google_gemini',
      provider_name: 'Google Gemini OAuth',
      provider_adapter: 'google_gemini',
      execution_protocol: 'async_poll',
      subscription_source: sampleCatalog().subscriptions[0],
      params: { duration_s: '8' },
      input_refs: [],
      assets: [{
        asset_id: 'masset_v1',
        owner_user_id: 1,
        generation_id: 'mgen_vid_live',
        modality: 'video',
        mime_type: 'video/mp4',
        filename: 'masset_v1.mp4',
        size_bytes: 512000,
        sha256: 'abc',
        duration_s: 8,
        asset_url: '/api/v4/media/assets/masset_v1',
        created_at_ms: 2000,
      }],
      created_at_ms: 1000,
      updated_at_ms: 2000,
      finished_at_ms: 2000,
    });

    const mockApi = {
      capabilities: vi.fn().mockResolvedValue(sampleCatalog()),
      listGenerations: vi.fn().mockResolvedValue({ generations: [], total: 0 }),
      createGeneration: createSpy,
      getGeneration: getSpy,
      cancelGeneration: vi.fn().mockResolvedValue(null),
      assetUrl: (id: string) => `/api/v4/media/assets/${id}`,
    } as unknown as MediaStudioApiClient;

    const submitIntentSpy = vi.fn();
    const controller = new UnifiedMediaStudioController(document, {
      api: mockApi,
      focusPromptInput: focusSpy,
      submitIntent: submitIntentSpy,
      subscribePush: (_ch, _tid, handler) => {
        pushHandlers.push(handler);
        return () => {};
      },
    });
    controller.mountToolbar(document.getElementById('igModeToolbar'));
    controller.setCatalog(sampleCatalog());

    const toolbar = document.getElementById('igModeToolbar')!;
    expect(toolbar.querySelectorAll('.ms-mod-tab')).toHaveLength(4);
    expect(toolbar.textContent).toContain('Nano Banana 2');
    expect(toolbar.textContent).toContain('包含在订阅内');

    // Switch to Video modality and submit.
    controller.setModality('video');
    expect(toolbar.textContent).toContain('Veo 3.1');
    expect(toolbar.textContent).toContain('$2.00');

    const created = await controller.submitFromPrompt('清晨海边日出');
    expect(created?.generation_id).toBe('mgen_vid_live');
    expect(createSpy).toHaveBeenCalledWith(expect.objectContaining({
      modality: 'video',
      model_id: 'veo-3.1-generate-preview',
      wait: false,
    }));

    // Simulate PushHub live progress & settlement.
    pushHandlers[0]?.({
      type: 'media_generation.updated',
      generationId: 'mgen_vid_live',
      status: 'rendering',
      progressPercent: 60,
      stageMessage: '正在渲染第 120 帧…',
    });
    expect(controller.getState().jobs[0].progress_percent).toBe(60);

    pushHandlers[0]?.({
      type: 'media_generation.settled',
      generationId: 'mgen_vid_live',
      status: 'ready',
    });
    await vi.waitFor(() => {
      expect(getSpy).toHaveBeenCalledWith('mgen_vid_live');
      expect(controller.getState().jobs[0].status).toBe('ready');
    });

    // Video keyframes stay hidden when switching to Music or Speech (text-only inputs).
    controller.addInputRef({ role: 'first_frame', name: 'kf0.png', data_uri: 'data:image/png;base64,AA==' });
    expect(toolbar.textContent).toContain('kf0.png');
    controller.setModality('music');
    expect(toolbar.textContent).not.toContain('kf0.png');
    controller.setModality('speech');
    expect(toolbar.textContent).not.toContain('kf0.png');

    // Verify typed turnIntent handoff + Insert Chat + Public Share handoff.
    const card = jobToMediaCardModel(controller.getState().jobs[0] as MediaGenerationJob);
    controller.handoffToVideo(card);
    expect(submitIntentSpy).toHaveBeenCalledWith(
      '',
      expect.objectContaining({
        intent: 'video.from_media',
        params: expect.objectContaining({ assetUrl: '/api/v4/media/assets/masset_v1' }),
      }),
    );
    expect(focusSpy).not.toHaveBeenCalled();

    controller.insertIntoChat(card);
    expect(focusSpy).toHaveBeenCalledWith(expect.stringContaining('masset_v1'));

    const shareSpy = vi.fn().mockResolvedValue(undefined);
    const shareController = new UnifiedMediaStudioController(document, {
      api: mockApi,
      sharePublicPage: shareSpy,
    });
    await shareController.shareAssetPublic(card);
    expect(shareSpy).toHaveBeenCalledWith(expect.objectContaining({
      media_asset_id: 'masset_v1',
      kind: 'video',
    }));
    shareController.dispose();

    controller.dispose();
  });

  afterEach(() => {
    vi.useRealTimers();
    Object.defineProperty(document, 'hidden', { configurable: true, value: false });
  });

  it('cleans up document click and visibilitychange listeners on dispose and supports clean remount', () => {
    const mockApi = {
      capabilities: vi.fn().mockResolvedValue(sampleCatalog()),
      listGenerations: vi.fn().mockResolvedValue({ generations: [], total: 0 }),
      createGeneration: vi.fn(),
      getGeneration: vi.fn(),
      cancelGeneration: vi.fn(),
      assetUrl: (id: string) => `/api/v4/media/assets/${id}`,
    } as unknown as MediaStudioApiClient;

    const addSpy = vi.spyOn(document, 'addEventListener');
    const controller = new UnifiedMediaStudioController(document, { api: mockApi });
    const toolbar = document.getElementById('igModeToolbar')!;
    controller.mountToolbar(toolbar);
    controller.setCatalog(sampleCatalog());

    const clickCall = addSpy.mock.calls.find(([type]) => type === 'click');
    const signal = (clickCall?.[2] as AddEventListenerOptions | undefined)?.signal;
    expect(signal).toBeTruthy();
    expect(signal?.aborted).toBe(false);

    // Open advanced popover, outside click closes it while mounted.
    toolbar.querySelector<HTMLButtonElement>('[data-ms-action="toggle-advanced"]')?.click();
    expect(controller.getState().advancedOpen).toBe(true);
    document.body.click();
    expect(controller.getState().advancedOpen).toBe(false);

    // Re-open, then dispose(): AbortSignal aborts and outside clicks no longer touch controller state.
    toolbar.querySelector<HTMLButtonElement>('[data-ms-action="toggle-advanced"]')?.click();
    expect(controller.getState().advancedOpen).toBe(true);
    controller.dispose();
    expect(signal?.aborted).toBe(true);
    document.body.click();
    expect(controller.getState().advancedOpen).toBe(true);

    // Remounting binds a fresh non-aborted signal without duplicating listeners.
    controller.mountToolbar(toolbar);
    document.body.click();
    expect(controller.getState().advancedOpen).toBe(false);
    controller.dispose();
    addSpy.mockRestore();
  });

  it('never fires overlapping poll requests and pauses polling while document.hidden is true', async () => {
    vi.useFakeTimers();
    let resolveFirstPoll!: (job: MediaGenerationJob) => void;
    const firstPollPromise = new Promise<MediaGenerationJob>((resolve) => {
      resolveFirstPoll = resolve;
    });

    const baseJob: MediaGenerationJob = {
      generation_id: 'mgen_poll_guard',
      owner_user_id: 1,
      tenant_id: 'default',
      modality: 'video',
      status: 'rendering',
      progress_percent: 20,
      stage_message: 'Rendering…',
      prompt: 'Ocean waves',
      model_id: 'veo-3.1-generate-preview',
      creator_id: 'google',
      wire_model_id: 'veo-3.1-generate-preview',
      provider_id: 'oauth_google_gemini',
      provider_name: 'Google Gemini OAuth',
      provider_adapter: 'google_gemini',
      execution_protocol: 'async_poll',
      subscription_source: sampleCatalog().subscriptions[0],
      params: {},
      input_refs: [],
      assets: [],
      created_at_ms: 1000,
      updated_at_ms: 1000,
    };

    const getSpy = vi.fn()
      .mockReturnValueOnce(firstPollPromise)
      .mockResolvedValue({ ...baseJob, status: 'ready', progress_percent: 100 });
    const mockApi = {
      capabilities: vi.fn().mockResolvedValue(sampleCatalog()),
      listGenerations: vi.fn().mockResolvedValue({ generations: [], total: 0 }),
      createGeneration: vi.fn().mockResolvedValue(baseJob),
      getGeneration: getSpy,
      cancelGeneration: vi.fn(),
      assetUrl: (id: string) => `/api/v4/media/assets/${id}`,
    } as unknown as MediaStudioApiClient;

    const controller = new UnifiedMediaStudioController(document, {
      api: mockApi,
    });
    controller.mountToolbar(document.getElementById('igModeToolbar'));
    controller.setCatalog(sampleCatalog());
    controller.setModality('video');

    await controller.submitFromPrompt('Ocean waves');
    expect(getSpy).toHaveBeenCalledTimes(0);

    // First interval fires 1st getGeneration; while it stays pending, advancing 4x interval MUST NOT overlap.
    await vi.advanceTimersByTimeAsync(2500);
    expect(getSpy).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(getSpy).toHaveBeenCalledTimes(1);

    // Hide tab before settling 1st request -> next poll must stay paused while hidden.
    Object.defineProperty(document, 'hidden', { configurable: true, value: true });
    document.dispatchEvent(new Event('visibilitychange'));
    resolveFirstPoll({ ...baseJob, progress_percent: 55 });
    await vi.advanceTimersByTimeAsync(10_000);
    expect(getSpy).toHaveBeenCalledTimes(1);

    // Waking the tab immediately polls once and settles the job.
    Object.defineProperty(document, 'hidden', { configurable: true, value: false });
    document.dispatchEvent(new Event('visibilitychange'));
    await vi.advanceTimersByTimeAsync(0);
    expect(getSpy).toHaveBeenCalledTimes(2);
    expect(controller.getState().jobs[0].status).toBe('ready');

    controller.dispose();
  });

  it('preserves lit-html DOM identity & input focus across re-renders and escapes XSS payloads safely', () => {
    const mockApi = {
      capabilities: vi.fn().mockResolvedValue(sampleCatalog()),
      listGenerations: vi.fn().mockResolvedValue({ generations: [], total: 0 }),
      createGeneration: vi.fn(),
      getGeneration: vi.fn(),
      cancelGeneration: vi.fn(),
      assetUrl: (id: string) => `/api/v4/media/assets/${id}`,
    } as unknown as MediaStudioApiClient;

    const controller = new UnifiedMediaStudioController(document, { api: mockApi });
    const toolbar = document.getElementById('igModeToolbar')!;
    controller.mountToolbar(toolbar);
    controller.setCatalog(sampleCatalog());

    // Open advanced popover and focus numeric seed input, then re-render toolbar -> focus & node survive!
    toolbar.querySelector<HTMLButtonElement>('[data-ms-action="toggle-advanced"]')?.click();
    const seedInput = toolbar.querySelector<HTMLInputElement>('[data-ms-param-input="seed"]')!;
    expect(seedInput).toBeTruthy();
    seedInput.focus();
    expect(document.activeElement).toBe(seedInput);

    controller.renderToolbar();
    expect(toolbar.querySelector('[data-ms-param-input="seed"]')).toBe(seedInput);
    expect(document.activeElement).toBe(seedInput);

    // Render gallery & lightbox with hostile XSS strings and javascript: URL.
    const xssPrompt = '<img src=x onerror=alert(1)>';
    const xssModel = '<script>alert(2)</script>';
    const xssError = '"><svg onload=alert(3)>';
    controller.openGallery('all');
    (controller as unknown as { upsertJob: (job: MediaGenerationJob) => void }).upsertJob({
      generation_id: 'mgen_xss_fail',
      owner_user_id: 1,
      tenant_id: 'default',
      modality: 'image',
      status: 'failed',
      progress_percent: 0,
      stage_message: xssError,
      error: xssError,
      prompt: xssPrompt,
      model_id: xssModel,
      creator_id: 'google',
      wire_model_id: xssModel,
      provider_id: 'oauth_google_gemini',
      provider_name: 'Google',
      provider_adapter: 'google_gemini',
      execution_protocol: 'sync',
      subscription_source: sampleCatalog().subscriptions[0],
      params: {},
      input_refs: [],
      assets: [],
      created_at_ms: 1000,
      updated_at_ms: 1000,
    });
    (controller as unknown as { upsertJob: (job: MediaGenerationJob) => void }).upsertJob({
      generation_id: 'mgen_xss_ready',
      owner_user_id: 1,
      tenant_id: 'default',
      modality: 'image',
      status: 'ready',
      progress_percent: 100,
      stage_message: 'ok',
      prompt: xssPrompt,
      model_id: xssModel,
      creator_id: 'google',
      wire_model_id: xssModel,
      provider_id: 'oauth_google_gemini',
      provider_name: 'Google',
      provider_adapter: 'google_gemini',
      execution_protocol: 'sync',
      subscription_source: sampleCatalog().subscriptions[0],
      params: {},
      input_refs: [],
      assets: [{
        asset_id: 'a_xss',
        owner_user_id: 1,
        generation_id: 'mgen_xss_ready',
        modality: 'image',
        mime_type: 'image/png',
        filename: 'a_xss.png',
        size_bytes: 128,
        sha256: 'abc',
        asset_url: 'javascript:alert(9)',
        created_at_ms: 1000,
      }],
      created_at_ms: 1001,
      updated_at_ms: 1001,
    });
    const overlay = document.querySelector<HTMLElement>('.ms-gallery-overlay')!;
    expect(overlay.querySelector('script')).toBeNull();
    expect(overlay.querySelector('[onerror], [onload]')).toBeNull();
    expect(overlay.textContent).toContain(xssModel);
    expect(overlay.textContent).toContain(xssPrompt);
    expect(overlay.textContent).toContain(xssError);
    overlay.querySelectorAll('img').forEach((img) => {
      expect(img.getAttribute('src') || '').not.toContain('javascript:');
    });

    // Lightbox sanitizes javascript: URLs and escapes caption text.
    controller.openImageLightbox('javascript:alert(4)', xssPrompt);
    const lightboxImg = document.querySelector<HTMLImageElement>('.ms-lightbox-img')!;
    expect(lightboxImg.getAttribute('src') || '').not.toContain('javascript:');
    expect(document.querySelector('.ms-lightbox script')).toBeNull();
    expect(document.querySelector('.ms-lightbox-caption')?.textContent).toBe(xssPrompt);

    controller.dispose();
  });

  it('dispatches cross-studio handoffs to Paper and receives external Paper/Slide assets safely', () => {
    const submitIntentSpy = vi.fn();
    const enterSpy = vi.fn();
    const focusSpy = vi.fn();
    const mockApi = {
      capabilities: vi.fn().mockResolvedValue(sampleCatalog()),
      listGenerations: vi.fn().mockResolvedValue({ generations: [], total: 0 }),
      createGeneration: vi.fn(),
      getGeneration: vi.fn(),
      cancelGeneration: vi.fn(),
      assetUrl: (id: string) => `/api/v4/media/assets/${id}`,
    } as unknown as MediaStudioApiClient;

    const controller = new UnifiedMediaStudioController(document, {
      api: mockApi,
      submitIntent: submitIntentSpy,
      enterCreativeMode: enterSpy,
      focusPromptInput: focusSpy,
      getActiveConversationId: () => 'conv-42',
    });
    controller.mountToolbar(document.getElementById('igModeToolbar'));
    controller.setCatalog(sampleCatalog());

    // Media Studio -> Paper workspace handoff
    controller.handoffToPaper({
      generationId: 'mgen_fig_1',
      modality: 'image',
      status: 'ready',
      prompt: 'Transformer architecture diagram',
      modelId: 'gemini-3.1-flash-image-preview',
      assets: [{ assetId: 'asset_fig_1', url: '/api/v4/media/assets/asset_fig_1', modality: 'image', ok: true }],
    });
    expect(submitIntentSpy).toHaveBeenCalledWith(
      'conv-42',
      expect.objectContaining({
        intent: 'paper.chat.ask',
        params: expect.objectContaining({
          assetId: 'asset_fig_1',
          assetUrl: '/api/v4/media/assets/asset_fig_1',
        }),
      }),
    );

    // Paper figure -> Media Studio handoff
    controller.receiveExternalAsset({
      modality: 'image',
      assetUrl: '/api/paper/figures/fig-2.png',
      name: 'Figure 2',
      prompt: 'Clean vector diagram of attention routing',
      sourceStudio: 'paper',
    });
    expect(enterSpy).toHaveBeenCalledTimes(1);
    expect(focusSpy).toHaveBeenCalledWith('Clean vector diagram of attention routing');
    expect(controller.getState().inputRefs).toEqual([
      expect.objectContaining({
        role: 'reference_image',
        url: '/api/paper/figures/fig-2.png',
        name: 'Figure 2',
      }),
    ]);

    // Malicious javascript: URL with no prompt is rejected safely.
    const refsBefore = controller.getState().inputRefs.length;
    controller.receiveExternalAsset({
      modality: 'image',
      assetUrl: 'javascript:alert(1)',
    });
    expect(controller.getState().inputRefs).toHaveLength(refsBefore);

    controller.dispose();
  });

  it('subscribes to PushHub in openGallery, catches failed background fetches, and preserves music/speech modalities', async () => {
    const pushHandlers: Array<(frame: Record<string, unknown>) => void> = [];
    const subscribePush = vi.fn((_ch: string, _tid: string, handler: (frame: Record<string, unknown>) => void) => {
      pushHandlers.push(handler);
      return () => {};
    });
    const listSpy = vi.fn().mockRejectedValue(new Error('list boom'));
    const getSpy = vi.fn().mockRejectedValue(new Error('get boom'));
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const unhandled: unknown[] = [];
    const onUnhandled = (event: PromiseRejectionEvent) => { unhandled.push(event.reason); };
    window.addEventListener('unhandledrejection', onUnhandled);

    const mockApi = {
      capabilities: vi.fn().mockResolvedValue(sampleCatalog()),
      listGenerations: listSpy,
      createGeneration: vi.fn(),
      getGeneration: getSpy,
      cancelGeneration: vi.fn(),
      assetUrl: (id: string) => `/api/v4/media/assets/${id}`,
    } as unknown as MediaStudioApiClient;

    try {
      const controller = new UnifiedMediaStudioController(document, {
        api: mockApi,
        subscribePush,
      });
      controller.setCatalog(sampleCatalog());

      // Opening gallery without mounting toolbar must still register PushHub subscription
      // and swallow rejected refreshJobs without an unhandled rejection.
      controller.openGallery('all');
      expect(subscribePush).toHaveBeenCalledTimes(1);
      expect(subscribePush).toHaveBeenCalledWith('media_generation', '*', expect.any(Function));

      // Trigger rejected getGeneration on both unknown updated frame and settled frame.
      pushHandlers[0]?.({ type: 'media_generation.updated', generationId: 'mgen_missing' });
      pushHandlers[0]?.({ type: 'media_generation.settled', generationId: 'mgen_missing' });

      await vi.waitFor(() => {
        expect(listSpy).toHaveBeenCalledTimes(1);
        expect(getSpy).toHaveBeenCalledTimes(2);
        expect(warnSpy).toHaveBeenCalledTimes(3);
      });
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(unhandled).toHaveLength(0);

      // receiveExternalAsset preserves music and speech (does not coerce to image).
      controller.receiveExternalAsset({
        modality: 'music',
        assetId: 'masset_mus_1',
        name: 'score.mp3',
        prompt: 'Ambient synth',
      });
      expect(controller.getState().modality).toBe('music');
      expect(controller.getState().inputRefs.at(-1)).toEqual(expect.objectContaining({
        role: 'source_audio',
        asset_id: 'masset_mus_1',
      }));

      controller.receiveExternalAsset({
        modality: 'speech',
        assetId: 'masset_tts_1',
        name: 'voice.wav',
        prompt: 'Narration line',
      });
      expect(controller.getState().modality).toBe('speech');
      expect(controller.getState().inputRefs.at(-1)).toEqual(expect.objectContaining({
        role: 'source_audio',
        asset_id: 'masset_tts_1',
      }));

      // remixFromCard preserves music and speech modalities and model selection.
      controller.remixFromCard({
        generationId: 'mgen_mus_2',
        modality: 'music',
        status: 'ready',
        prompt: 'Lo-fi piano',
        modelId: 'lyria-3-pro',
        providerId: 'oauth_google_gemini',
        assets: [{ assetId: 'masset_mus_2', url: '/api/v4/media/assets/masset_mus_2', modality: 'music', ok: true }],
      });
      expect(controller.getState().modality).toBe('music');
      expect(controller.getState().selectedModelId).toBe('lyria-3-pro');

      controller.remixFromCard({
        generationId: 'mgen_tts_2',
        modality: 'speech',
        status: 'ready',
        prompt: 'Hello world',
        modelId: 'gemini-2.5-flash-preview-tts',
        providerId: 'oauth_google_gemini',
        assets: [{ assetId: 'masset_tts_2', url: '/api/v4/media/assets/masset_tts_2', modality: 'speech', ok: true }],
      });
      expect(controller.getState().modality).toBe('speech');
      expect(controller.getState().selectedModelId).toBe('gemini-2.5-flash-preview-tts');

      controller.dispose();
    } finally {
      window.removeEventListener('unhandledrejection', onUnhandled);
      warnSpy.mockRestore();
    }
  });

  it('blocks SVG data URIs and protocol-relative URLs, and plays gallery audio without double-toggling pause', async () => {
    const {
      sanitizeMediaCardUrl,
      renderUnifiedMediaCardHtml,
      ensureDocumentMediaCardDelegation,
      wireUnifiedMediaCardInteractions,
    } = await import('./media-card');

    expect(sanitizeMediaCardUrl('data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=')).toBe('');
    expect(sanitizeMediaCardUrl('//evil.example/asset.png')).toBe('');
    expect(sanitizeMediaCardUrl('data:image/png;base64,iVBORw0KGgo=')).toBe('data:image/png;base64,iVBORw0KGgo=');
    expect(sanitizeMediaCardUrl('/api/v4/media/assets/a1')).toBe('/api/v4/media/assets/a1');

    const host = document.createElement('div');
    document.body.append(host);
    const card = {
      generationId: 'g-audio-1',
      modality: 'music' as const,
      status: 'ready' as const,
      prompt: 'Ambient synth',
      modelId: 'lyria-3',
      assets: [{ assetId: 'a1', url: '/api/v4/media/assets/a1', modality: 'music' as const, ok: true }],
    };
    host.innerHTML = renderUnifiedMediaCardHtml(card);
    ensureDocumentMediaCardDelegation(document);
    wireUnifiedMediaCardInteractions(host, () => card);

    const audio = host.querySelector<HTMLAudioElement>('.ms-audio-native')!;
    let paused = true;
    Object.defineProperty(audio, 'paused', { configurable: true, get: () => paused });
    const playSpy = vi.fn(async () => { paused = false; });
    const pauseSpy = vi.fn(() => { paused = true; });
    audio.play = playSpy as unknown as HTMLAudioElement['play'];
    audio.pause = pauseSpy;

    const playBtn = host.querySelector<HTMLButtonElement>('[data-media-action="audio-toggle"]')!;
    playBtn.click();
    expect(playSpy).toHaveBeenCalledTimes(1);
    expect(pauseSpy).toHaveBeenCalledTimes(0);
    expect(paused).toBe(false);
    host.remove();
  });
});
