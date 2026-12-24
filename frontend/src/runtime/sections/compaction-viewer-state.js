/* ===== migrated source: compaction-viewer-state.js ===== */
/* Demand-loaded proxy for `core/compaction-history-state.ts`; startup pays zero
 * bytes until a conversation carries compaction archives or requests history. */
const _EMPTY_COMPACTION_HISTORY = Object.freeze([]);
let _compactionHistoryReal = null;
let _compactionHistoryLoading = null;

function _ensureCompactionHistoryState() {
  if (_compactionHistoryReal) return Promise.resolve(_compactionHistoryReal);
  if (!_compactionHistoryLoading) {
    _compactionHistoryLoading = import('../core/compaction-history-state')
      .then(({ createCompactionHistoryState }) => {
        if (!_compactionHistoryReal) {
          _compactionHistoryReal = createCompactionHistoryState({
            list: (conversationId) => Api.compactions.list(conversationId),
            onRefresh: () => {
              if (typeof runtimeScope.updateContextBar === 'function') {
                runtimeScope.updateContextBar();
              }
            },
          });
        }
        return _compactionHistoryReal;
      })
      .catch((error) => {
        _compactionHistoryLoading = null;
        throw error;
      });
  }
  return _compactionHistoryLoading;
}

const CompactionHistoryState = Object.freeze({
  count(conversationId) {
    return _compactionHistoryReal ? _compactionHistoryReal.count(conversationId) : null;
  },
  get(conversationId) {
    return _compactionHistoryReal ? _compactionHistoryReal.get(conversationId) : _EMPTY_COMPACTION_HISTORY;
  },
  list(conversationId, options) {
    return _ensureCompactionHistoryState().then((state) => state.list(conversationId, options));
  },
  refresh(conversationId) {
    return _ensureCompactionHistoryState().then((state) => state.refresh(conversationId));
  },
  observe(conversationId, archiveIds) {
    if (_compactionHistoryReal) {
      _compactionHistoryReal.observe(conversationId, archiveIds);
      return;
    }
    if (!Array.isArray(archiveIds) || archiveIds.length === 0) return;
    void _ensureCompactionHistoryState().then((state) => state.observe(conversationId, archiveIds)).catch(() => {});
  },
});

function getCompactionHistory(conversationId) {
  return CompactionHistoryState.get(conversationId);
}

function loadCompactionHistory(conversationId) {
  return CompactionHistoryState.refresh(conversationId);
}
