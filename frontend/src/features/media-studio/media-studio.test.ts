// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from 'vitest';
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
});
