/* ===== migrated source: core/conv_apply_settings.js ===== */
/**
 * conv_apply_settings.js — settings-column → conversation adoption.
 *
 * This pure adapter is the one frontend boundary from the settings envelope
 * to the in-memory catalog row. contracts/conversation_settings_v1.json
 * declares every key read here; change the contract first.
 *
 * `projection` names the source: 'full' snapshot settings are authoritative
 * for every key, while 'partial' sources (catalog rows, local command echoes)
 * never clear state they do not carry.
 */

function _applySettingsToConv(conv, settings, projection = 'partial') {
  if (!settings) return;

  settings = protectHydratingProjectSettings(conv, settings);
  if (settings.model || settings.effort || settings.preset)
    conv.model = settings.model || settings.preset || settings.effort;
  if (settings.modelRef !== undefined)
    conv.modelRef = settings.modelRef && typeof settings.modelRef === 'object'
      ? Object.assign({}, settings.modelRef) : null;
  if (settings.preferredProviderId !== undefined)
    conv.preferredProviderId = settings.preferredProviderId || '';
  if (settings.externalRuntime !== undefined)
    conv.externalRuntime = settings.externalRuntime && typeof settings.externalRuntime === 'object'
      ? Object.assign({}, settings.externalRuntime) : null;
  if (settings.workerRuntime !== undefined)
    conv.workerRuntime = settings.workerRuntime && typeof settings.workerRuntime === 'object'
      ? Object.assign({}, settings.workerRuntime) : null;
  for (const key of ['provider_id', 'thinkingDepth', 'searchMode', 'imageGenModel', 'source', 'clonedFrom']) {
    if (settings[key]) conv[key] = settings[key];
  }
  for (const key of [
    'fetchEnabled', 'codeExecEnabled', 'browserEnabled', 'desktopEnabled',
    'memoryEnabled', 'schedulerEnabled', 'autopilotEnabled', 'activeFlow',
    'imageGenEnabled', 'imageGenMode', 'humanGuidanceEnabled',
    'imageGenCount', 'imageGenAspect', 'imageGenResolution',
    'projectPath', 'projectPaths', 'readOnlyPaths', 'autoTranslate',
    'pinned', 'pinnedAt', 'folderId', 'autopilotSummaries',
  ]) {
    if (settings[key] !== undefined) conv[key] = settings[key];
  }
  if (projection === 'full' || settings.desktopControlEnabled !== undefined)
    conv.desktopControlEnabled = settings.desktopControlEnabled ?? null;
  if (settings.planMode !== undefined) conv.planMode = settings.planMode === true;
  if (settings.delegateMode !== undefined) conv.delegateMode = settings.delegateMode === true;
  if (settings.disabledTools !== undefined) {
    conv.disabledTools = Array.isArray(settings.disabledTools)
      ? settings.disabledTools.filter(item => typeof item === 'string' && item.trim())
      : [];
  }
  if (settings.toolProfile !== undefined) {
    const rawProfile = typeof settings.toolProfile === 'string'
      ? settings.toolProfile.trim().toLowerCase() : '';
    conv.toolProfile = (rawProfile === 'minimal' || rawProfile === 'minimal_coding' || rawProfile === 'minimal-coding')
      ? 'minimal'
      : (rawProfile === 'coding' || rawProfile === 'coding_with_search' || rawProfile === 'coding-with-search')
        ? 'coding'
        : 'full';
  }
  if (settings.autoApply !== undefined) conv.autoApply = settings.autoApply !== false;
  if (settings.imageGenProviderId !== undefined) conv.imageGenProviderId = settings.imageGenProviderId || '';
  if (settings._coordinatorSource !== undefined)
    conv._coordinatorSource = typeof settings._coordinatorSource === 'string'
      && settings._coordinatorSource.length <= 256 ? settings._coordinatorSource : null;
  if (projection === 'full' || settings.paperDocument !== undefined)
    conv.paperDocument = settings.paperDocument || null;
}
