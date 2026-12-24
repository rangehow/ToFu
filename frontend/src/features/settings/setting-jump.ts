/* ═══════════════════════════════════════════════════════════════════
   settings/setting-jump.ts — "jump to setting" deep-link owner.

   Problem: when the assistant explains a Tofu setting, the user still has to
   hunt through the settings modal to find the control.
   Decision: the assistant emits an ordinary markdown link whose href is
   `setting:<key>`; the markdown pipeline (runtime/sections/core/markdown.js)
   renders it as a button carrying data-tofu-action="jumpToSetting('<key>')"
   and this module owns the click — open Settings, activate the target tab,
   scroll the control into view and flash it. SETTING_JUMP_TARGETS is the
   single source of truth for valid keys; a future model-facing settings
   directory tool serializes this same map.
   Alternatives considered: raw HTML buttons in model output (rejected —
   DOMPurify strips them and they are injection-prone); a contracted payload
   in docs/contracts/EVENTS.md (deferred — heavier; revisit if jumps ever need server
   authority beyond the modal itself).

   Entry point: jumpToSetting (routed through feature-bridge → the settings
   domain in main.ts). Dependencies: openSettings/switchSettingsTab from
   settings/core-panel.ts, showToast from the retained runtime, i18n key
   uiNav.jumpUnavailable.
   ═══════════════════════════════════════════════════════════════════ */

import { featureRegistry } from '../../feature-registry';
import { t } from '../../i18n';
import { goToWorkspace } from '../../application-shell/page-host';

export interface SettingJumpTarget {
  /** Primary Settings navigation tab id — matches [data-tab] in the settings modal shell. */
  readonly tab: string;
  /** Segmented sub-tab inside a consolidated hub (hub-tabs.ts), e.g. `api`, `models`, `preset`, `oauth`. */
  readonly subTab?: string;
  /** A chat platform: its collapsible section of the 消息平台 tab, expanded by
   * the jump (messaging-platforms.ts). */
  readonly platform?: string;
  /** Element id of the control in static/settings_panels/<subTab ?? tab>.html.
   * Omitted for tab-level targets: the jump ends at the tab switch (dynamic
   * panel content like provider cards has no stable anchor). */
  readonly elementId?: string;
}

/* Canonical allowlist of jumpable settings. Keys are kebab-case (they appear
 * in assistant-authored links); elementIds are pinned to the generated panel
 * markup by setting-jump.test.ts. Only static controls qualify — dynamically
 * rendered content (provider cards, model catalog) has no stable anchor. */
export const SETTING_JUMP_TARGETS: Readonly<Record<string, SettingJumpTarget>> = Object.freeze({
  /* ── Top-level hub & tab targets ── */
  'general': { tab: 'general' },
  'desktop-downloads': { tab: 'general', elementId: 'settingsDesktopCard' },
  'models-hub': { tab: 'models-hub' },
  'capabilities': { tab: 'capabilities' },
  'extensions': { tab: 'extensions' },
  'connections': { tab: 'connections' },
  'messaging': { tab: 'messaging' },
  'channels': { tab: 'messaging' },
  'preferences': { tab: 'preferences' },
  'system': { tab: 'system' },
  'experiments': { tab: 'experiments' },
  /* ── Consolidated hub sub-tab targets ── */
  'edition': { tab: 'system', subTab: 'edition' },
  'preset': { tab: 'models-hub', subTab: 'preset' },
  'api': { tab: 'models-hub', subTab: 'api' },
  'models': { tab: 'models-hub', subTab: 'models' },
  'oauth': { tab: 'models-hub', subTab: 'oauth' },
  'subscriptions': { tab: 'models-hub', subTab: 'oauth' },
  'access': { tab: 'capabilities', subTab: 'access' },
  'authorization': { tab: 'capabilities', subTab: 'access' },
  'search': { tab: 'capabilities', subTab: 'search' },
  'translate': { tab: 'capabilities', subTab: 'translate' },
  'speech': { tab: 'capabilities', subTab: 'speech' },
  'clients': { tab: 'connections', subTab: 'clients' },
  'network': { tab: 'connections', subTab: 'network' },
  'database': { tab: 'system', subTab: 'database' },
  'devices': { tab: 'connections', subTab: 'devices' },
  'device-defaults': { tab: 'connections', subTab: 'devices' },
  'skills': { tab: 'extensions', subTab: 'skills' },
  'tools': { tab: 'extensions', subTab: 'tools' },
  'mcp': { tab: 'extensions', subTab: 'mcp' },
  'advanced': { tab: 'system', subTab: 'advanced' },
  /* ── Chat platforms: sections of the 消息平台 tab ── */
  'feishu': { tab: 'messaging', platform: 'feishu' },
  'github': { tab: 'messaging', platform: 'github' },
  'wecom': { tab: 'messaging', platform: 'wecom' },
  'qq': { tab: 'messaging', platform: 'qq' },
  'wechat': { tab: 'messaging', platform: 'wechat' },
  'telegram': { tab: 'messaging', platform: 'telegram' },
  'webhook': { tab: 'messaging', platform: 'webhook' },
  /* ── Control-level targets ── */
  'language': { tab: 'general', elementId: 'settingLanguage' },
  'system-prompt': { tab: 'general', elementId: 'settingSystem' },
  'default-thinking-depth': { tab: 'general', elementId: 'settingDefaultThinkingDepth' },
  'input-send-mode': { tab: 'general', elementId: 'settingInputSendMode' },
  'auto-generate-title': { tab: 'general', elementId: 'settingAutoGenerateTitle' },
  'debug-mode': { tab: 'general', elementId: 'settingDebugMode' },
  'trading': { tab: 'general', elementId: 'settingTradingEnabled' },
  'pptx-translate': { tab: 'general', elementId: 'settingPptxTranslateEnabled' },
  'default-model': { tab: 'models-hub', subTab: 'preset', elementId: 'settingDefaultModel' },
  'fallback-model': { tab: 'models-hub', subTab: 'preset', elementId: 'settingFallbackModel' },
  'skip-domains': { tab: 'capabilities', subTab: 'search', elementId: 'settingSkipDomains' },
  'mt-enabled': { tab: 'capabilities', subTab: 'translate', elementId: 'settingMtEnabled' },
  'mt-provider': { tab: 'capabilities', subTab: 'translate', elementId: 'settingMtProvider' },
  'mt-api-url': { tab: 'capabilities', subTab: 'translate', elementId: 'settingMtApiUrl' },
  'mt-api-key': { tab: 'capabilities', subTab: 'translate', elementId: 'settingMtApiKey' },
  'mt-app-id': { tab: 'capabilities', subTab: 'translate', elementId: 'settingMtAppId' },
  'stt-enabled': { tab: 'capabilities', subTab: 'speech', elementId: 'settingSttEnabled' },
  'stt-provider': { tab: 'capabilities', subTab: 'speech', elementId: 'settingSttProvider' },
  'tool-search': { tab: 'system', subTab: 'advanced', elementId: 'settingToolSearch' },
  'responses-reasoning': { tab: 'system', subTab: 'advanced', elementId: 'settingResponsesReasoning' },
  'responses-transport': { tab: 'system', subTab: 'advanced', elementId: 'settingResponsesTransport' },
  'responses-verbosity': { tab: 'system', subTab: 'advanced', elementId: 'settingResponsesVerbosity' },
  'programmatic-calling': { tab: 'system', subTab: 'advanced', elementId: 'settingProgrammaticCalling' },
  'pricing': { tab: 'system', subTab: 'advanced', elementId: 'settingPricing' },
});

const FLASH_CLASS = 'setting-jump-flash';
const FLASH_MS = 2600;
/* Toggles wrap their <input> in .settings-toggle-row, fields in
 * .settings-field — flash the whole row so the label participates. */
const ROW_SELECTOR = '.settings-toggle-row, .settings-field';

type SettingJumpBridge = {
  openSettings?: () => void;
  switchSettingsTab?: (tabId: string) => void;
  showToast?: (message: string, kind?: string) => void;
};

export function resolveSettingJumpTarget(key: unknown): SettingJumpTarget | null {
  if (typeof key !== 'string' || !key) return null;
  return SETTING_JUMP_TARGETS[key] ?? null;
}

export function jumpToSetting(key: unknown): void {
  // Knowledge Studio moved to a first-class workspace (`#/knowledge`); honor historical `setting:knowledge` links.
  if (key === 'knowledge') {
    const closeSettings = (featureRegistry as unknown as { closeSettings?: () => void }).closeSettings;
    if (document.getElementById('settingsModal')?.classList.contains('open')) closeSettings?.();
    goToWorkspace('knowledge');
    return;
  }
  const bridge = featureRegistry as unknown as SettingJumpBridge;
  const target = resolveSettingJumpTarget(key);
  if (!target) {
    /* Model hallucinated or renamed key: degrade to feedback, never a dead
     * button. The modal is left alone so an open editing session survives. */
    bridge.showToast?.(t('uiNav.jumpUnavailable'), 'error');
    return;
  }
  /* A full openSettings() re-populates every control from config — clobbering
   * unsaved edits — so only pay for it when the modal is actually closed. */
  const modal = document.getElementById('settingsModal');
  if (!modal?.classList.contains('open')) bridge.openSettings?.();
  /* A platform or sub-tab id opens the parent hub with that child active. */
  bridge.switchSettingsTab?.(target.platform ?? target.subTab ?? target.tab);
  /* Tab-level target: the tab switch IS the landing — panel content is
   * rendered on demand and has no stable anchor to flash. */
  if (!target.elementId) return;
  const elementId = target.elementId;
  /* The target panel is display:none until switchSettingsTab activates it;
   * the control is measurable only on the next frame. */
  requestAnimationFrame(() => {
    const element = document.getElementById(elementId);
    if (!element) {
      bridge.showToast?.(t('uiNav.jumpUnavailable'), 'error');
      return;
    }
    const row = (element.closest(ROW_SELECTOR) ?? element) as HTMLElement;
    /* Controls may live inside a collapsed <details class="settings-
     * disclosure"> (e.g. the 功能模块 group): a child of a closed details has
     * no box — it cannot be scrolled to, flashed, or focused. Reveal closed
     * ancestors first. */
    let details = element.closest('details');
    while (details) {
      if (!details.open) details.open = true;
      const parent = details.parentElement;
      details = parent ? parent.closest('details') : null;
    }
    const reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
    row.scrollIntoView({ behavior: reducedMotion ? 'auto' : 'smooth', block: 'center' });
    row.classList.remove(FLASH_CLASS);
    /* Restart the flash animation when the same control is jumped to twice. */
    void row.offsetWidth;
    row.classList.add(FLASH_CLASS);
    window.setTimeout(() => row.classList.remove(FLASH_CLASS), FLASH_MS);
    /* Keyboard/screen-reader users land ON the control, not just near it.
     * Visually-hidden toggle inputs (.stg-toggle input is clipped to 1px)
     * refuse browser focus; fall back to the row so the jump still has a
     * focus landing announced by assistive tech. */
    if (typeof element.focus === 'function') {
      try { element.focus({ preventScroll: true }); } catch { element.focus(); }
      if (document.activeElement !== element) {
        if (!row.hasAttribute('tabindex')) row.setAttribute('tabindex', '-1');
        try { row.focus({ preventScroll: true }); } catch { row.focus(); }
      }
    }
  });
}
