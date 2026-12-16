/* ===== migrated source: ui/tool_rounds_init.js ===== */
/* Demand-loaded initializer for the `tool-rounds` lazy bundle: constructs the
 * specialty tool presenters once when the first tool-bearing turn renders and
 * exposes their lexical bindings to `ui/tool_rounds.js` & `ui/tool_rounds_rich.js`. */
const _toolRoundsPresenters = createToolRoundsPresenters({
  translate: t,
  iconHtml: Icon,
  renderMarkdown: (source) => renderMarkdown(source),
  resolveConversationTitle: (conversationId) => convTitleById(conversationId),
  resolveMediaUrl: _resolveInjectionMediaUrl,
  conversationTitle: (conversationId) => conversationTitleById(runtimeScope.conversations || [], conversationId, ''),
  debugEnabled: () => !!runtimeScope._featureFlags?.debug_mode,
  async assignmentConversation(assignmentId) {
    const conv = (runtimeScope.conversations || []).find((item) => item?.id === runtimeScope.activeConvId);
    const projectPath = String(conv?.projectPath || '').trim();
    if (!projectPath) return '';
    const page = await Api.project.coordinationAssignments(projectPath, undefined, { assignmentId });
    const row = (page?.assignments || []).find((item) => item?.assignmentId === assignmentId);
    return String(row?.request?.recipientId || '');
  },
  async lookupConversationTitle(conversationId) {
    const preview = await Api.conversations.preview(conversationId);
    return String(preview?.title || '');
  },
  translationTarget: () => {
    if (typeof document !== 'undefined'
        && document.body?.dataset?.workspace === 'world'
        && document.body?.dataset?.conversationDock !== 'chat') {
      return '';
    }
    const conv = (runtimeScope.conversations || []).find((item) => item?.id === runtimeScope.activeConvId);
    return conv && convAutoTranslate(conv) && typeof runtimeScope._uiTranslateTarget === 'function'
      ? runtimeScope._uiTranslateTarget() : '';
  },
  async translateText(source, target) {
    if (typeof _isAlreadyInTarget === 'function' && await _isAlreadyInTarget(source, target)) return source;
    return typeof _callTranslateAPI === 'function' ? _callTranslateAPI(source, target) : source;
  },
  loadLazyFeature,
});
const {
  toolResultPresentation,
  toolCardPresentation,
  toolHeaderQueryText,
  renderToolArtifactHeaderHtml,
  renderRepoMapHeaderHtml,
  renderToolHeaderBadgeHtml,
  renderToolResultCompactionLabelHtml,
  renderWriteToolResultHtml,
  renderGenericToolResultHtml,
  renderToolSearchHtml,
  renderToolImageHtml,
  renderToolBrowserExecutionHtml,
  renderRunningToolCommandHtml,
  renderSettledToolCommandHtml,
  renderToolApprovalHtml,
  renderToolInjectionHtml,
  renderToolHumanGuidanceHtml,
  loadChecklistCardModule,
  loadTimerCardModule,
  loadProjectReceiptModule,
  loadMotionCardModule,
} = _toolRoundsPresenters;
