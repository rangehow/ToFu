// @ts-check
/* Generated lazy retained runtime: cost-popover. Do not edit directly. */
import { featureRegistry as runtimeScope } from '../feature-registry';
import { t, _i18nLang } from '../i18n/index';
import { escapeHtml } from '../html-safety';

const Icon = runtimeScope.Icon;
if (typeof Icon !== 'function') throw new Error('cost-popover runtime dependency is unavailable: Icon');
const _featureFlags = runtimeScope._featureFlags;
if (!_featureFlags || typeof _featureFlags !== 'object') throw new Error('cost-popover runtime dependency is unavailable: _featureFlags');
const _costCtxByTurnId = runtimeScope._costCtxByTurnId;
if (!_costCtxByTurnId || typeof _costCtxByTurnId !== 'object') throw new Error('cost-popover runtime dependency is unavailable: _costCtxByTurnId');
const calcCostCny = runtimeScope.calcCostCny;
if (typeof calcCostCny !== 'function') throw new Error('cost-popover runtime dependency is unavailable: calcCostCny');
const normalizeTokenUsage = runtimeScope.normalizeTokenUsage;
if (typeof normalizeTokenUsage !== 'function') throw new Error('cost-popover runtime dependency is unavailable: normalizeTokenUsage');
const _CP_WARN_SVG = runtimeScope._CP_WARN_SVG;
if (_CP_WARN_SVG === undefined) throw new Error('cost-popover runtime dependency is unavailable: _CP_WARN_SVG');
/* ===== migrated source: ui/finish_info_rich.js ===== */
/* ui/finish_info_rich.js — DEFERRED cost-popover family (Epic-E
 *  sub-8, split out of ui/finish_info.js 2026-08-01).
 *
 * _buildCostPopover (19KB per-round cost/cache-break breakdown) + the
 * popover interaction cluster (_toggleCostPopover / _hideCostPopover /
 * outside-click / scroll-dismiss). The finish bar used to embed the
 * fully-built popover HTML into every painted message; now
 * renderFinishInfo (core) stashes the build ctx in _costCtxByTurnId and
 * the popover builds on FIRST open after the feature bridge prepares this
 * lazy ESM domain → _toggleCostPopover builds + shows. The cache-break
 * phrase family (_CACHE_CAUSE_PHRASES / _translateCacheCause /
 * _cacheBreakReason / _cacheBreakState / _cacheBreakCulprits / _CP_KEY_SVG)
 * lives here so startup bundles never ship the ~30 KiB diagnostic dictionary.
 */

const _CACHE_BREAK_KEYS = new Set([
  'system_prompt', 'tools', 'model', 'message_count',
  'server_side', 'no_cache_reuse', 'prefix_mutation',
]);
const _CACHE_CAUSE_PHRASES = [
  ['Provider reported less prefix reuse (an upstream cache miss); captured wire-prefix hashes were identical. This is evidence about observed request fields, not proof of server causality, TTL expiry, or unobserved upstream transformations.',
   '供应商报告前缀复用减少（上游缓存未命中）；已捕获的发送前缀哈希一致。这仅是已观测请求字段的证据，不证明服务端因果、TTL 过期或未观测的上游转换。'],
  ['Captured routing hashes were identical (key + anthropic-beta + endpoint).',
   '已捕获的路由哈希一致（密钥 + anthropic-beta + 端点）。'],
  ['Possible TTL expiry (>5min gap); server cause not established',
   '可能 TTL 过期（间隔 >5 分钟）；服务端原因未确认'],
  ['Cache read decreased with partial prefix reuse; local fingerprints cannot establish the upstream cause.',
   '缓存读取减少，部分前缀仍被复用；本地指纹不能确认上游原因。'],
  ['Prefix not reused; matching local fingerprints alone cannot establish a server cause or TTL expiry.',
   '前缀未被复用；仅凭本地指纹一致不能确认服务端原因或 TTL 过期。'],
  ['zero read-back on a substantial write, but no break gate could fire because this round followed a compaction, which is structurally exempt from every break predicate. The spend is real and counted here; the CAUSE is unresolved — this round is NOT evidence of a healthy cache.',
   '一次可观的写入零读回，但没有任何断点闸门被触发，因为本轮紧随一次压缩之后——压缩在结构上被所有断点判定豁免。这笔花费是真实的并已计入；但原因未解——本轮不能作为缓存健康的证据。'],
  ['zero read-back on a substantial write, but no break gate could fire. The spend is real and counted here; the CAUSE is unresolved — this round is NOT evidence of a healthy cache.',
   '一次可观的写入零读回，但没有任何断点闸门被触发。这笔花费是真实的并已计入；但原因未解——本轮不能作为缓存健康的证据。'],
  ['mid-history cache anchor drifted past Anthropic\'s ~20-block cache lookback window behind the rolling tail — the tail could not extend the prior cache entry, so the whole prefix past the mid anchor was re-billed uncached even though the body bytes were identical. A client-side breakpoint-layout miss (the stepping-stone trail/step params), NOT a server-side or gateway fault.',
   '历史中间的缓存锚点漂移到了 Anthropic 约 20 块缓存回看窗口之后——尾部无法延续先前的缓存条目，因此即使正文字节完全相同，中间锚点之后的整段前缀仍被按未命中重新计费。这是一次客户端断点布局失误（步进锚点的 trail/step 参数），不是服务端或网关故障。'],
  ['The routing was also identical (key + anthropic-beta + endpoint all match last round), so this is not a client cache-namespace switch either.',
   '本轮的路由也完全相同（key、anthropic-beta 头、endpoint 均与上一轮一致），因此也不是客户端切换了缓存命名空间。'],
  ['The cached prefix was not reused upstream: an upstream cache miss (a per-request gateway miss or a TTL boundary).',
   '缓存前缀未在上游被复用：一次上游缓存未命中（网关偶发的单次未命中，或 TTL 边界）。'],
  ['The whole cached prefix was not reused upstream: an upstream cache miss (a per-request gateway miss or a TTL boundary).',
   '整段缓存前缀未在上游被复用：一次上游缓存未命中（网关偶发的单次未命中，或 TTL 边界）。'],
  ['Only the body past the static prefix was not read back.',
   '仅静态前缀之后的正文未被读回。'],
  ['an upstream cache miss (a per-request gateway miss or a TTL boundary)',
   '一次上游缓存未命中（网关偶发的单次未命中，或 TTL 边界）'],
  ['cache breakpoint lost between turns (a cache_control marker the client placed did not survive to the wire — e.g. dropped in the tool_result translation) — the body past the last surviving marker was re-billed uncached',
   '缓存断点在轮次间丢失（客户端放置的某个 cache_control 标记没能送到线上——例如在 tool_result 转换中被丢掉）——最后一个存活标记之后的正文按未命中重新计费'],
  ['provider-bound system/tools structure changed between turns — the client changed cache-key bytes in the hoisted prefix, so the cached prefix was re-billed uncached',
   '发往模型的 system/tools 结构在轮次间发生了变化——客户端改动了被上提前缀中的缓存键字节，因此缓存前缀按未命中重新计费'],
  ['hoisted system/tools bytes changed between turns while the lossy system fingerprint matched — a canonical-invisible change in the per-turn-injected system prefix (block reorder, wrapping flip, re-serialization, or tool-param key reorder) altered the exact bytes the gateway caches on → the cached prefix was re-billed uncached',
   '被上提的 system/tools 段字节在轮次间发生变化，而有损的 system 指纹却仍显示一致——每轮注入的 system 前缀里发生了一个规范化不可见的改动（块重排、包裹翻转、重新序列化，或工具参数键重排），改变了网关据以缓存的确切字节 → 缓存前缀按未命中重新计费'],
  ['wire bytes changed between turns while the lossy content fingerprint matched — a canonical-invisible change (reasoning_details rebuild, consecutive same-role merge, JSON field reorder, or an OpenAI↔Anthropic envelope/endpoint switch) altered the exact bytes the gateway caches on → the affected prefix was re-billed uncached',
   '线上字节在轮次间发生变化，而有损的内容指纹却仍显示一致——一个规范化不可见的改动（reasoning_details 重建、相邻同角色合并、JSON 字段重排，或 OpenAI↔Anthropic 信封/endpoint 切换）改变了网关据以缓存的确切字节 → 受影响的前缀按未命中重新计费'],
  ['backend history rewrite (reconcile / committed-dict projection) edited or deleted a cached message — the prefix was re-billed uncached',
   '后端历史重写（reconcile / committed-dict 投影）改写或删除了一条已缓存的消息——前缀按未命中重新计费'],
  ['the body past the last surviving marker was re-billed uncached', '最后一个存活标记之后的正文按未命中重新计费'],
  ['altered the exact bytes the gateway caches on', '改变了网关据以缓存的确切字节'],
  ['the affected prefix was re-billed uncached', '受影响的前缀按未命中重新计费'],
  ['the cached prefix was re-billed uncached', '缓存前缀按未命中重新计费'],
  ['the prefix was re-billed uncached', '前缀按未命中重新计费'],
  ['same prefix bytes routed to a different cache namespace — the ',
   '相同的前缀字节被路由到了不同的缓存命名空间——'],
  ['changed between turns (a client-side dispatch rebind on cooldown/429, or a per-task TTL-latch flip), so the byte-identical prefix landed on a COLD gateway cache and was re-billed uncached. NOT a server-side miss.',
   '在轮次间发生了变化（客户端在冷却/429 时重新选路，或 per-task 的 TTL 锁存翻转），于是逐字节相同的前缀落到了一个冷的网关缓存上、按未命中重新计费。这不是服务端未命中。'],
  ['anthropic-beta header (e.g. extended-cache-ttl)', 'anthropic-beta 头（如 extended-cache-ttl）'],
  ['upstream API key', '上游 API key'],
  ['endpoint', 'endpoint（服务端点）'],
  ['prefix not read back though the wire bytes were byte-identical to the previous round — so this round is NOT a client-side prefix change. The cached prefix was not reused upstream: most likely an upstream cache miss (a per-request gateway miss, a TTL boundary, or contention in this key\'s shared cache pool when several large prefixes are active at once). Only the body past the static prefix was not read back. (Most misses in this system are instead client-side and are named per-field above; this is not that class.)',
   '前缀未被读回，尽管本轮发出的字节与上一轮逐字节相同——因此本轮不是客户端的前缀改动。缓存前缀未在上游被复用：很可能是一次上游缓存未命中（网关偶发的单次未命中、TTL 边界，或该 key 的共享缓存池在多个大前缀同时活跃时的争抢）。仅静态前缀之后的正文未被读回。（本系统里大多数未命中其实是客户端引起的，并已在上方逐字段点名；本条不属于那一类。）'],
  ['prefix not read back though the wire bytes were byte-identical to the previous round — so this round is NOT a client-side prefix change. The whole cached prefix was not reused upstream: most likely an upstream cache miss (a per-request gateway miss, a TTL boundary, or contention in this key\'s shared cache pool when several large prefixes are active at once). (Most misses in this system are instead client-side and are named per-field above; this is not that class.)',
   '前缀未被读回，尽管本轮发出的字节与上一轮逐字节相同——因此本轮不是客户端的前缀改动。整段缓存前缀未在上游被复用：很可能是一次上游缓存未命中（网关偶发的单次未命中、TTL 边界，或该 key 的共享缓存池在多个大前缀同时活跃时的争抢）。（本系统里大多数未命中其实是客户端引起的，并已在上方逐字段点名；本条不属于那一类。）'],
  ['prefix not read back though the wire bytes were byte-identical to the previous round', '前缀未被读回，尽管本轮发出的字节与上一轮逐字节相同'],
  ['most likely an upstream cache miss (a per-request gateway miss, a TTL boundary, or contention in this key\'s shared cache pool when several large prefixes are active at once)', '很可能是一次上游缓存未命中（网关偶发的单次未命中、TTL 边界，或该 key 的共享缓存池在多个大前缀同时活跃时的争抢）'],
  ['Most misses in this system are instead client-side and are named per-field above; this is not that class.', '本系统里大多数未命中其实是客户端引起的，并已在上方逐字段点名；本条不属于那一类。'],
  ['so this round is NOT a client-side prefix change', '因此本轮不是客户端的前缀改动'],
  ['upstream cache eviction — bytes were byte-identical to the previous round, so this is NOT a client change and NOT a random server failure: the cached prefix was evicted from the shared cache pool on this key before read (concurrent large prefixes on the same key LRU-evict one another; a prefix below the admission-gate threshold is not held resident). Only the body past the static prefix was not read back',
   '上游缓存被驱逐——本轮字节与上一轮逐字节相同，因此这既不是客户端改动、也不是服务端随机失败：缓存前缀在被读回前，就被同一 key 上的共享缓存池挤出了（同一 key 上多个大前缀并发时会互相 LRU 驱逐；低于准入门槛的前缀不会被驻留保护）。仅静态前缀之后的正文未被读回'],
  ['upstream cache eviction — bytes were byte-identical to the previous round, so this is NOT a client change and NOT a random server failure: the whole cached prefix was evicted from the shared cache pool on this key before read (concurrent large prefixes on the same key LRU-evict one another; a prefix below the admission-gate threshold is not held resident)',
   '上游缓存被驱逐——本轮字节与上一轮逐字节相同，因此这既不是客户端改动、也不是服务端随机失败：整段缓存前缀在被读回前，就被同一 key 上的共享缓存池挤出了（同一 key 上多个大前缀并发时会互相 LRU 驱逐；低于准入门槛的前缀不会被驻留保护）'],
  ['upstream cache eviction — bytes were byte-identical to the previous round', '上游缓存被驱逐——本轮字节与上一轮逐字节相同'],
  ['concurrent large prefixes on the same key LRU-evict one another; a prefix below the admission-gate threshold is not held resident', '同一 key 上多个大前缀并发时会互相 LRU 驱逐；低于准入门槛的前缀不会被驻留保护'],
  ['the cached prefix was evicted from the shared cache pool on this key before read', '缓存前缀在被读回前，就被同一 key 上的共享缓存池挤出了'],
  ['server-side cache miss — PROVEN: the wire bytes were byte-identical to the previous round (only the body past the static prefix was not read back)',
   '服务端缓存未命中——已实证：本轮发出的字节与上一轮逐字节相同（仅静态前缀之后的正文未被读回）'],
  ['server-side cache miss — PROVEN: the wire bytes were byte-identical to the previous round (whole prefix not reused)',
   '服务端缓存未命中——已实证：本轮发出的字节与上一轮逐字节相同（整段前缀未被复用）'],
  ['likely server-side cache miss (UNPROVEN — no wire fingerprint; body re-billed, static prefix still cached)',
   '疑似服务端缓存未命中（未证实——无线上指纹；正文重新计费，静态前缀仍命中）'],
  ['cache TTL marker flipped between turns (the stable system/tools cache_control ttl changed, e.g. "1h" ↔ default — a body rebuild lost the per-task TTL latch and read the live global) — the whole prefix was re-billed under a new cache key',
   '缓存 TTL 标记在轮次间翻转（稳定的 system/tools 段 cache_control 的 ttl 发生变化，如 "1h" ↔ 默认——某次请求体重建丢失了 per-task 的 TTL 锁存、改读了实时全局值）——整段前缀在新的缓存键下被重新计费'],
  ['prefix not reused — likely server-side miss or TTL expiry (UNPROVEN — no wire fingerprint)',
   '前缀未被复用——疑似服务端未命中或 TTL 过期（未证实——无线上指纹）'],
  ['prefix not reused — likely server-side miss, TTL expiry, or a silent prefix byte change (UNPROVEN — no wire fingerprint)',
   '前缀未被复用——疑似服务端未命中、TTL 过期，或前缀字节被静默改动（未证实——无线上指纹）'],
  ['the wire bytes were byte-identical to the previous round', '本轮发出的字节与上一轮逐字节相同'],
  ['only the body past the static prefix was not read back', '仅静态前缀之后的正文未被读回'],
  ['whole prefix not reused', '整段前缀未被复用'],
  ['UNPROVEN — no wire fingerprint', '未证实——无线上指纹'],
  ['server-side cache miss — PROVEN', '服务端缓存未命中——已实证'],
  ['likely server-side miss or TTL expiry', '疑似服务端未命中或 TTL 过期'],
  ['likely server-side miss, TTL expiry, or a silent prefix byte change', '疑似服务端未命中、TTL 过期，或前缀字节被静默改动'],
  ['likely server-side cache miss', '疑似服务端缓存未命中'],
  ['UNPROVEN', '未证实'],
  ['PROVEN', '已实证'],
  ['likely cause of the miss', '很可能就是本次未命中的原因'],
  ['changed: ', '改动: '],
  ['stochastic server-side cache miss (body re-billed; static prefix still cached) — a per-request gateway miss reproduced at <5min gaps with identical input',
   '服务端随机性缓存未命中（正文重新计费，静态前缀仍命中）——网关偶发的单次请求未命中，相同输入在 <5 分钟内复现'],
  ['prefix not reused — stochastic server-side cache miss or TTL expiry (prefix bytes unchanged)',
   '前缀未被复用——服务端随机性缓存未命中或 TTL 过期（前缀字节未变）'],
  ['prefix not reused — stochastic server-side cache miss, TTL expiry, or a silent prefix byte change',
   '前缀未被复用——服务端随机性缓存未命中、TTL 过期，或前缀字节被静默改动'],
  ['a per-request gateway miss reproduced at <5min gaps with identical input', '网关偶发的单次请求未命中，相同输入在 <5 分钟内复现'],
  ['body re-billed; static prefix still cached', '正文重新计费，静态前缀仍命中'],
  ['stochastic server-side cache miss', '服务端随机性缓存未命中'],
  ['TTL expiry (>5min gap, prompt unchanged)', 'TTL 过期（两次调用间隔 >5 分钟，上下文未变）'],
  ['TTL expiry', 'TTL 过期'],
  ['>5min gap, prompt unchanged', '间隔 >5 分钟，上下文未变'],
  ['<5min gaps with identical input', '<5 分钟、相同输入'],
  ['<5min gap', '间隔 <5 分钟'],
  ['breakpoint advancement (BP4 tail marker moved; the conversation body past it was not read back) — server-side eviction unlikely (static prefix still cached)',
   '缓存断点前移（尾部 BP4 标记移动，其后的会话正文未被读回）——服务端驱逐可能性低（静态前缀仍命中缓存）'],
  ['prefix not reused — breakpoint advancement or server-side eviction (prefix bytes unchanged)',
   '前缀未被复用——缓存断点前移或服务端驱逐（前缀字节未变）'],
  ['server-side eviction unlikely (static prefix still cached)', '服务端驱逐可能性低（静态前缀仍命中缓存）'],
  ['the conversation body past it was not read back', '其后的会话正文未被读回'],
  ['BP4 tail marker moved', '尾部 BP4 标记移动'],
  ['breakpoint advancement or server-side eviction', '缓存断点前移或服务端驱逐'],
  ['prefix bytes unchanged', '前缀字节未变'],
  ['breakpoint advancement', '缓存断点前移'],
  ['server-side eviction', '服务端缓存被驱逐'],
  ['cached prefix bytes changed between turns (non-idempotent history edit) — the whole body was re-billed uncached',
   '两轮之间缓存前缀的字节被改写（历史被非幂等编辑）——整段上下文按未命中重新计费'],
  ['cached prefix bytes changed between turns (non-idempotent history edit) — ',
   '两轮之间缓存前缀的字节被改写（历史被非幂等编辑）——'],
  ['the whole prompt was re-billed uncached', '整段提示按未命中重新计费'],
  [' tokens were still read from cache; the rest of the prompt was billed as uncached input (no cache write reported)',
   ' 个 token 仍从缓存读取；其余提示按未缓存输入计费（未报告缓存写入）'],
  [' tokens were still read from cache and ', ' 个 token 仍从缓存读取，'],
  [' tokens from the last cache point before the change onward were written to cache',
   ' 个 token（自改动前最后一个缓存点起）被写入缓存'],
  ['cached prefix bytes changed between turns', '两轮之间缓存前缀字节被改写'],
  ['non-idempotent history edit', '历史被非幂等编辑'],
  ['the whole body was re-billed uncached', '整段上下文按未命中重新计费'],
  ['a silent prefix byte change', '前缀字节被静默改动'],
  ['silent prefix byte change', '前缀字节被静默改动'],
  ['prefix not reused', '前缀未被复用'],
];

function _translateCacheCause(s) {
  let out = String(s || '');
  const lang = (typeof _i18nLang !== 'undefined' && _i18nLang) ? _i18nLang : 'zh';
  if (lang !== 'zh') return out;
  for (const [en, zh] of _CACHE_CAUSE_PHRASES) {
    if (out.includes(en)) out = out.split(en).join(zh);
  }
  return out;
}

const _CP_KEY_SVG = '<svg class="cp-ico" width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="7.5" cy="15.5" r="4.5"/><path d="M10.7 12.3 21 2"/><path d="m16 6 3 3"/><path d="m13 9 3 3"/></svg>';

function _cacheBreakReason(cb) {
  if (!cb || typeof cb !== 'object') return '';
  const bits = [];
  const covered = new Set();
  for (const reason of (Array.isArray(cb.reasons) ? cb.reasons : [])) {
    if (!reason || typeof reason !== 'object') continue;
    const detail = typeof reason.detail === 'string' ? reason.detail : '';
    if (!detail) continue;
    const evidence = ['wire_verified', 'source_only', 'provider_usage', 'inferred'].includes(reason.evidence)
      ? reason.evidence : 'inferred';
    bits.push(escapeHtml(t('finishInfo.reasonEvidence', {
      detail: _translateCacheCause(detail), evidence: t('finishInfo.evidence.' + evidence),
    })));
    covered.add(reason.code);
  }
  const _meta = new Set(['prev_read', 'read', 'gap_s', 'cold_gap_s']);
  const _num = (v) => {
    const n = Number(v);
    return Number.isFinite(n) ? String(n) : '';
  };
  for (const k of Object.keys(cb)) {
    const val = cb[k];
    if (_meta.has(k) || k === 'reasons' || covered.has(k)) continue;
    if (k === 'server_side' || k === 'no_cache_reuse' || k === 'prefix_mutation') {
      if (val) bits.push(escapeHtml(_translateCacheCause(val)));
    } else if (k === 'turn_boundary_rebill') {
      if (cb.prev_read !== undefined && cb.read !== undefined) {
        bits.push(t('finishInfo.cb.turnBoundaryRebill', {
          prev: _num(cb.prev_read), read: _num(cb.read), gap: _num(cb.gap_s),
        }));
      } else if (val) {
        bits.push(escapeHtml(_translateCacheCause(val)));
      }
    } else if (k === 'cache_write_unsettled') {
      if (cb.cold_gap_s !== undefined) {
        bits.push(t('finishInfo.cb.cacheWriteUnsettled', {
          coldGap: _num(cb.cold_gap_s), gap: _num(cb.gap_s),
        }));
      } else if (val) {
        bits.push(escapeHtml(_translateCacheCause(val)));
      }
    } else if (k === 'codex_cache' && val && typeof val === 'object') {
      if (val.status === 'implicit_breakpoint_fallback') {
        const _drop = Number(val.drop_tokens) || 0;
        bits.push(t('finishInfo.cb.codexCacheFallback', { drop: String(_drop) }));
      } else {
        bits.push(t('finishInfo.cb.codexCacheMiss'));
      }
    } else if (k === 'model' || k === 'message_count') {
      bits.push(t('finishInfo.cbWithVal', { label: t('finishInfo.cb.' + k), val: escapeHtml(String(val)) }));
    } else if (k === 'tools' && typeof val === 'string' && val.includes('changed:')) {
      bits.push(`${t('finishInfo.cb.tools')}: ${escapeHtml(val.replace('changed:', '').trim())}`);
    } else if (_CACHE_BREAK_KEYS.has(k)) {
      bits.push(t('finishInfo.cb.' + k));
    } else if (typeof val === 'string' && val) {
      bits.push(escapeHtml(_translateCacheCause(val)));
    }
  }
  return bits.join(t('finishInfo.listSep'));
}
function _cacheBreakState(cb) {
  if (!cb || typeof cb !== 'object') return '';
  const keys = Object.keys(cb);
  if (!keys.length) return '';
  if (Array.isArray(cb.reasons) && cb.reasons.length) return 'unproven';
  if ('prefix_mutation' in cb) return 'culprit';
  if (keys.some(k => k === 'system_prompt' || k === 'tools'
                  || k === 'model' || k === 'message_count')) return 'culprit';
  if ('cache_namespace_switch' in cb) return 'namespace';
  if ('turn_boundary_rebill' in cb) return 'boundary';
  if ('codex_cache' in cb) return 'proven';
  if ('cache_write_unsettled' in cb) return 'culprit';
  if ('cache_mid_out_of_window' in cb) return 'culprit';
  if ('indeterminate' in cb) return 'unproven';
  const txt = String(cb.server_side || cb.no_cache_reuse || '');
  if (txt.includes('upstream cache eviction')
      || (txt.includes('PROVEN') && !txt.includes('UNPROVEN'))) return 'eviction';
  if (txt.includes('byte-identical to the previous round')
      && txt.includes('NOT a client-side prefix change')) return 'upstream';
  if (txt.includes('UNPROVEN')) return 'unproven';
  return txt ? 'unproven' : '';
}

function _cacheBreakCulprits(cb) {
  if (!cb || typeof cb !== 'object') return '';
  const txt = String(cb.prefix_mutation || cb.no_cache_reuse || cb.server_side || '');
  const m = txt.match(/\[changed:\s*([^\]]+)\]/);
  return m ? m[1].trim() : '';
}

function _buildCostPopover(ctx) {
  const { rounds, numRounds, u, thk, mid, pid, taskId, toolRounds } = ctx;
  const isSubTurn = Boolean(ctx.isSubscription);
  const costInfo = ctx.costInfo || {};
  const fmt = (n) => {
    const v = Number(n);
    if (!Number.isFinite(v)) return '0';
    return v >= 1000000 ? (v / 1000000).toFixed(1) + "m" : v >= 1000 ? (v / 1000).toFixed(1) + "k" : v.toString();
  };
  const tokenText = value => value === null ? t('finishInfo.unknownValue') : fmt(value);
  const fCny = (v) => typeof v !== 'number' || !Number.isFinite(v)
    ? t('finishInfo.pendingValue')
    : (v >= 0.01 ? "¥" + v.toFixed(3) : v > 0 ? "¥" + v.toFixed(4) : "¥0");
  const _dbg = (typeof _featureFlags !== 'undefined' && _featureFlags.debug_mode);

  let html = '';

  // ── Per-round breakdown table ──
  if (numRounds > 0) {
    const _mainCalls = rounds.filter((rd) => rd?.kind !== 'compaction').length;
    const _compactionCalls = rounds.filter((rd) => rd?.kind === 'compaction').length;
    const _titleKey = _compactionCalls
      ? 'finishInfo.apiCallsWithCompactionTitle' : 'finishInfo.apiRoundsTitle';
    html += `<div class="cp-section-title">${escapeHtml(t(_titleKey, {
      n: numRounds, main: _mainCalls, compaction: _compactionCalls,
    }))}</div>`;
    html += `<div class="cp-rounds">`;
    // Per-round tool names. The backend stamps `rd.toolCalls` (authoritative,
    //   exactly the tool_calls the model emitted), but it's absent on every
    //   message persisted before that stamp shipped. Derive a fallback from
    //   the message's toolRounds[] — each carries toolName + llmRound (0-based),
    //   and a displayed round with numeric `round` (1-based) maps as
    //   round === llmRound + 1. This makes the activity line work for EVERY
    //   message (old + new) with zero backend round-trip.
    const _toolsByLlmRound = {};
    // Per-llmRound tool RESULT token metadata — drives the "工具结果流入" line.
    // Each entry: {name, tokens}. tokens come from toolRounds[].toolTokens
    // (the same local count the ptool panel badge shows), 0 when absent.
    const _toolMetaByLlmRound = {};
    for (const tr of (Array.isArray(toolRounds) ? toolRounds : [])) {
      if (!tr || typeof tr !== 'object') continue;
      const _lr = tr.llmRound;
      const _nm = tr.toolName || tr.name;
      if (typeof _lr !== 'number' || !_nm) continue;
      (_toolsByLlmRound[_lr] = _toolsByLlmRound[_lr] || []).push(_nm);
      (_toolMetaByLlmRound[_lr] = _toolMetaByLlmRound[_lr] || [])
        .push({ name: _nm, tokens: (typeof tr.toolTokens === 'number' ? tr.toolTokens : 0) });
    }
    const _roundToolNames = rounds.map((rd) => {
      if (Array.isArray(rd.toolCalls) && rd.toolCalls.length) return rd.toolCalls;
      const _rnum = rd.round;
      if (typeof _rnum === 'number' && _toolsByLlmRound[_rnum - 1]) {
        return _toolsByLlmRound[_rnum - 1];
      }
      return [];
    });
    // Parallel to _roundToolNames, but with per-tool RESULT token sizes (the
    // same numbers the ptool panel badges show). A round whose apiRound `round`
    // is R maps to llmRound R-1, so display-round index i (round R=i+1) carries
    // the tools tagged llmRound i. Used to render the concrete inflow line —
    // these results flow into the NEXT round's context/write.
    const _roundToolMeta = rounds.map((rd) => {
      const _rnum = rd.round;
      if (typeof _rnum === 'number' && _toolMetaByLlmRound[_rnum - 1]) {
        return _toolMetaByLlmRound[_rnum - 1];
      }
      return [];
    });
    // Format a tool-meta list as "name S、name S（计 T）" with token sizes.
    const _fmtToolMeta = (meta) => {
      let _sum = 0;
      const _parts = meta.map((m) => {
        _sum += (m.tokens || 0);
        return m.tokens ? `${m.name} ${fmt(m.tokens)}` : m.name;
      });
      const _body = _parts.join(t('finishInfo.listSepDot'));
      return _sum > 0 ? `${_body}${t('finishInfo.metaSum', { v: fmt(_sum) })}` : _body;
    };
    let _compactionCallIndex = 0;
    rounds.forEach((rd, i) => {
      const ru = rd.usage || {};
      const rdCost = rd.cost || calcCostCny(ru, mid, rd.provider_id || rd.providerId || pid);
      const tokens = normalizeTokenUsage(ru, rdCost);
      const ri = tokens.totalInputTokens;
      const rUncached = tokens.inputTokens;
      const ro = tokens.outputTokens;
      const rt = tokens.thinkingTokens;
      const rcw = tokens.cacheWriteTokens;
      const rcr = tokens.cacheReadTokens;
      // Honest cost label. calcCostCny returns null for BOTH "genuinely no
      // charge" AND "couldn't obtain the server number" (fetch pending or
      // failed). Only print ¥0 in the FIRST case — when the round consumed no
      // billable tokens at all. If the round DID consume tokens but we have no
      // server cost yet, show "…" (待计算), never a fabricated ¥0 for a round
      // that cost money. The only source of truth is the backend.
      let rdCnyStr;
      if (rdCost) {
        rdCnyStr = fCny(rdCost.costCny);
      } else {
        const knownZero = ri === 0 && ro === 0
          && !(rt > 0 || rcw > 0 || rcr > 0);
        rdCnyStr = knownZero ? "¥0" : t('finishInfo.pendingValue');
      }
      let rdLabel;
      if (rd.kind === 'compaction') {
        _compactionCallIndex += 1;
        rdLabel = t('finishInfo.compactionCallLabel', {
          n: _compactionCallIndex,
        });
      } else {
        rdLabel = t("toolPanel.roundTag", { n: i + 1 - _compactionCallIndex });
      }
      if (rd.tag && rd.tag.includes("FALLBACK")) rdLabel += t('finishInfo.fallbackSuffix');
      // API key / OAuth account that served this round (from dispatch metadata).
      const _disp = ru._dispatch || {};
      const _subProv = String(rd.subscriptionProvider || _disp.subscription_provider || '').trim();
      const _acctLabel = String(_disp.account_label || rd.accountId || _disp.account_id || '').trim();
      const _rdPid = String(rd.provider_id || rd.providerId || _disp.provider_id || pid || '').trim();
      const _isRdSub = Boolean(_subProv) || _rdPid.startsWith('oauth_') || _rdPid.startsWith('local_cli:');
      const _keyTail = _disp.key_tail;
      const _keyStr = _keyTail ? ('••' + _keyTail) : (_acctLabel || _disp.key || '');
      const _model = _disp.model || rd.model || '';
      const _rdCostDisplay = _isRdSub && rdCnyStr && rdCnyStr.startsWith('¥')
        ? `${t('finishInfo.quotaPrefix')} ≈${rdCnyStr}`
        : rdCnyStr;
      // Cache-break reason stamped by the backend onto this round.
      const cbReason = _cacheBreakReason(rd.cacheBreak);
      // New structured reasons carry evidence, not provider causality.
      // Keep legacy verdict/changed-field presentation for persisted rows.
      const cbState = _cacheBreakState(rd.cacheBreak);
      const cbCulprits = _cacheBreakCulprits(rd.cacheBreak);

      html += `<div class="cp-round">`;
      html += `<div class="cp-round-head">`;
      html += `<span class="cp-round-label">${escapeHtml(rdLabel)}</span>`;
      html += `<span class="cp-round-cost">${escapeHtml(_rdCostDisplay)}</span>`;
      html += `</div>`;
      html += `<div class="cp-round-tokens">`;
      html += `<span>${escapeHtml(t('finishInfo.inputSplit', {
        total: tokenText(ri), uncached: tokenText(rUncached),
        cache: tokenText(rcr), output: tokenText(ro),
      }))}</span>`;
      if (rt > 0) html += `<span class="cp-think">${Icon('brain', 11)}${escapeHtml(fmt(rt))}</span>`;
      if (rcr > 0) html += `<span class="cp-hit">cache ${escapeHtml(fmt(rcr))}</span>`;
      if (rcw > 0) html += `<span class="cp-write">write ${escapeHtml(fmt(rcw))}</span>`;
      html += `</div>`;

      const _admission = rd.promptAdmission;
      if (_admission && Number(_admission.totalTokens) > 0) {
        const _admissionKey = _admission.action === 'compact_then_admit'
          ? 'finishInfo.promptAdmissionCompacted'
          : 'finishInfo.promptAdmissionAdmitted';
        html += `<div class="cp-round-meta"><span>${escapeHtml(t(_admissionKey, {
          total: fmt(Number(_admission.totalTokens) || 0),
          messages: fmt(Number(_admission.messageTokens) || 0),
          tools: fmt(Number(_admission.toolSchemaTokens) || 0),
          target: fmt(Number(_admission.targetTokens) || 0),
        }))}</span></div>`;
      }
      // Inflow line: the tool RESULTS that flowed INTO this round's
      //   context (= the PREVIOUS round's tool calls, fed back). This is ONE
      //   component of this round's `write` — NOT the whole thing. The write
      //   also covers the previous round's assistant turn (reasoning text +
      //   the serialized tool_call argument blocks) plus per-message JSON/role
      //   envelope overhead. We reconcile EXPLICITLY against `rcw` so the two
      //   numbers visibly add up instead of looking contradictory: the seam is
      //   end-to-end traceable: ptool badge → 工具结果 → +其余 = this round's write.
      const _inflowMeta = i > 0 ? (_roundToolMeta[i - 1] || []) : [];
      // Backend writeBreakdown allocates provider-reported write among
      // estimated components. Its sum is reconciled, NOT provider-measured
      // attribution. Local tokenizer tool sizes remain tooltip context only.
      const _wb = rd.writeBreakdown;
      let _wbShown = false;
      if (_wb && _wb.write > 0) {
        const _terms = [];
        if (_wb.prevOutput > 0)   _terms.push(t('finishInfo.wbPrevOutput', { v: fmt(_wb.prevOutput) }));
        if (_wb.toolResults > 0) {
          // Make the offset-by-one explicit ON THE ROW (not buried in the
          // tooltip): the tool RESULTS in round (i+1)'s write came from the
          // PREVIOUS round's tool batch, which the tool panel labels 第i轮.
          // Round display index i maps to llmRound i; its inflow is llmRound
          // i-1 = tool batch label i. Annotating the batch number lets a
          // reader cross-check the two panels directly instead of inferring
          // the offset (the "第3轮 vs 批次3 never matches" confusion).
          let _tr = t('finishInfo.wbToolResults', { v: fmt(_wb.toolResults) });
          if (i > 0) _tr += t('finishInfo.wbBatchRef', { n: i });
          _terms.push(_tr);
        }
        if (_wb.contextWrite > 0) _terms.push(t('finishInfo.wbContextWrite', { v: fmt(_wb.contextWrite) }));
        if (_wb.recacheBody > 0)  _terms.push(t('finishInfo.wbRecacheBody', { v: fmt(_wb.recacheBody) }));
        if (_wb.envelope > 0)     _terms.push(t('finishInfo.wbEnvelope', { v: fmt(_wb.envelope) }));
        if (_terms.length) {
          let _tip = t('finishInfo.wbTipHead', { v: fmt(_wb.write) });
          if (_wb.prevOutput > 0)  _tip += t('finishInfo.wbTipPrevOutput', { v: fmt(_wb.prevOutput) });
          if (_wb.toolResults > 0) {
            _tip += t('finishInfo.wbTipToolResults', { v: fmt(_wb.toolResults) });
            if (_inflowMeta.length) _tip += t('finishInfo.wbTipToolResultsDetail', { detail: _fmtToolMeta(_inflowMeta) });
          }
          if (_wb.contextWrite > 0) _tip += t('finishInfo.wbTipContextWrite', { v: fmt(_wb.contextWrite) });
          if (_wb.recacheBody > 0) {
            _tip += t('finishInfo.wbTipRecacheBody', { v: fmt(_wb.recacheBody) });
            if (_wb.readDrop > 0) _tip += t('finishInfo.wbTipReadDrop', { v: fmt(_wb.readDrop) });
            if (cbReason) _tip += t('finishInfo.wbTipSeeBreak');
          }
          if (_wb.envelope > 0)    _tip += t('finishInfo.wbTipEnvelope', { v: fmt(_wb.envelope) });
          if (_wb.capped) _tip += t('finishInfo.wbTipCapped');
          // An exact sum does not measure the allocation. Treat legacy
          // breakdowns without allocation:'estimated' as estimates too.
          const _sumLabel = t('finishInfo.wbSumApprox', {
            v: fmt(_wb.write), terms: escapeHtml(_terms.join(' + ')),
          });
          html += `<div class="cp-round-act cp-round-inflow" title="${escapeHtml(_tip)}">${_sumLabel}</div>`;
          _wbShown = true;
        }
        // Show estimated recache allocation even without a cacheBreak banner.
        // Keep it distinct from the provider-reported read drop: an exact
        // allocation sum cannot prove repeated billing or its cause. The
        // existing diagnostic line below avoids duplicating this disclosure.
        if (_wb.recacheBody > 0 && !cbReason) {
          const _wasteTip = t('finishInfo.wbWasteTip', {
            v: fmt(_wb.recacheBody), drop: fmt(_wb.readDrop || 0) });
          html += `<div class="cp-round-waste" title="${escapeHtml(_wasteTip)}">${escapeHtml(t('finishInfo.wbWasteLabel', { v: fmt(_wb.recacheBody), drop: fmt(_wb.readDrop || 0) }))}</div>`;
        }
      }
      if (!_wbShown && _inflowMeta.length) {
        // Legacy fallback (rounds persisted before writeBreakdown shipped):
        // just name the previous round's tool results that flowed in. No `=`,
        // no fake equation — these local counts don't equal write.
        const _inflowStr = _fmtToolMeta(_inflowMeta);
        const _tip = t('finishInfo.inflowTip', { n: _inflowMeta.length });
        html += `<div class="cp-round-act cp-round-inflow" title="${escapeHtml(_tip)}">${escapeHtml(t('finishInfo.inflowLabel', { detail: _inflowStr }))}</div>`;
      }
      // Activity line: what the model DID this round (the tool calls it
      //   emitted). This is the causal driver of the NEXT round's `write`.
      const _tcNames = _roundToolNames[i] || [];
      if (_tcNames.length) {
        const _counts = {};
        for (const n of _tcNames) _counts[n] = (_counts[n] || 0) + 1;
        const _actStr = Object.keys(_counts)
          .map(n => _counts[n] > 1 ? `${n}×${_counts[n]}` : n).join(t('finishInfo.listSepDot'));
        html += `<div class="cp-round-act" title="${escapeHtml(t('finishInfo.actTip', { n: _tcNames.length }))}">${escapeHtml(t('finishInfo.actLabel', { n: _tcNames.length, tools: _actStr }))}</div>`;
      } else if (i === rounds.length - 1) {
        // Last round with no tool calls = the model's final text answer.
        // Tag it so a user doesn't wonder why the round count (API rounds)
        // exceeds the tool-batch count in the ptool panel.
        html += `<div class="cp-round-act cp-round-final" title="${escapeHtml(t('finishInfo.finalTip'))}">${escapeHtml(t('finishInfo.finalLabel'))}</div>`;
      }
      // Explain a write that's much larger than this round's own output:
      //   the `write` is NOT what the model generated — it's the PREVIOUS
      //   round's output + the tool RESULTS that came back, newly cached.
      //   Only annotate when the gap is real (write ≫ output) to avoid noise.
      const _prev = i > 0 ? rounds[i - 1] : null;
      const _prevTcs = i > 0 ? (_roundToolNames[i - 1] || []).length : 0;
      // Suppress the "healthy warming write" note when this round is flagged
      // as a real cache miss (cbReason) OR the authoritative writeBreakdown
      // equation was already shown (_wbShown). The legacy heuristic note used
      // to fire redundantly ON TOP of the exact breakdown — worse, on a turn's
      // round-1 it claimed "上一轮产出 + 工具结果" for a round that has no
      // previous output, directly contradicting the equation above it. The
      // breakdown row is authoritative; only fall back to the heuristic note
      // when NO breakdown was rendered (legacy rounds persisted before it).
      if (!cbReason && !_wbShown && !_inflowMeta.length && rcw > 2000 && rcw > ro * 2 && (_prev || _prevTcs)) {
        const _why = _prevTcs
          ? t('finishInfo.writeNoteTipTools', { v: fmt(rcw), n: _prevTcs })
          : t('finishInfo.writeNoteTipPlain', { v: fmt(rcw) });
        html += `<div class="cp-round-note" title="${escapeHtml(_why)}">${escapeHtml(t('finishInfo.writeNoteLabel'))}</div>`;
      }
      // Meta line: key + (debug) trace.
      const metaBits = [];
      if (_keyStr) metaBits.push(`<span class="cp-key" title="${escapeHtml('Key: ' + _keyStr + (_model ? '  ·  Model: ' + _model : ''))}">${_CP_KEY_SVG}${escapeHtml(_keyStr)}</span>`);
      if (_dbg && ru.trace_id) metaBits.push(`<span class="cp-trace">${escapeHtml(ru.trace_id.slice(0, 8))}</span>`);
      if (metaBits.length) html += `<div class="cp-round-meta">${metaBits.join('')}</div>`;
      if (cbReason) {
        // State-tagged line: green-ish 'proven server' (not our fault),
        // amber 'unproven' (unknown), red 'culprit' (our fault, actionable).
        const _stCls = cbState ? ` cp-break-${cbState}` : '';
        const _stLabel = cbState ? `<span class="cp-break-badge cp-break-badge-${cbState}">${t('finishInfo.cbState.' + cbState)}</span>` : '';
        // The reason prose MUST be wrapped in its own span: as a bare text
        // node it becomes an anonymous flex item whose CJK min-content is ONE
        // character, so a long state badge (e.g. 'upstream') squeezes it to a
        // 1-char-per-line column (2026-07-24 overflow bug).
        html += `<div class="cp-round-break${_stCls}">${_CP_WARN_SVG}${_stLabel}<span class="cp-break-text">${t('finishInfo.cacheBreakLabel', { reason: cbReason })}</span></div>`;
        // The named culprit — WHICH message(s) broke cache — surfaced on its
        // own line so the user can act on it, not hunt error.log.
        if (cbCulprits) {
          html += `<div class="cp-break-culprit">${t('finishInfo.cbCulpritLabel', { culprits: escapeHtml(cbCulprits) })}</div>`;
        }
      }
      html += `</div>`;
    });
    html += `</div>`;
    // Legend — explains the cache/write/→ semantics so a user isn't
    //   puzzled why "531 output" becomes "1.5k write" next round.
    html += `<div class="cp-legend">`
      + `<span class="cp-legend-item">${t('finishInfo.legendXY')}</span>`
      + `<span class="cp-legend-item">${t('finishInfo.legendCache')}</span>`
      + `<span class="cp-legend-item">${t('finishInfo.legendWrite')}</span>`
      + `</div>`;
  }

  // ── Aggregate cost rows ──
  html += `<div class="cp-totals">`;
  const aggregate = normalizeTokenUsage(u, costInfo);
  const row = (label, val, cls) =>
    `<div class="cp-row${cls ? ' ' + cls : ''}"><span class="cp-row-label">${label}</span><span class="cp-row-val">${escapeHtml(val)}</span></div>`;
  html += row(t('finishInfo.totalInput'), tokenText(aggregate.totalInputTokens));
  html += row('Input', `${tokenText(aggregate.inputTokens)} → ${fCny(costInfo.inputCostCny)}`);
  if (aggregate.cacheWriteTokens > 0) html += row('Cache write', `${tokenText(aggregate.cacheWriteTokens)} → ${fCny(costInfo.cacheWriteCostCny)}`);
  if (aggregate.cacheReadTokens > 0) html += row('Cache read', `${tokenText(aggregate.cacheReadTokens)} → ${fCny(costInfo.cacheReadCostCny)}`);
  html += row('Output', `${tokenText(aggregate.outputTokens)} → ${fCny(costInfo.outputCostCny)}`);
  if (thk > 0) html += row('Thinking', `${fmt(thk)} ${t('finishInfo.thinkingInOutput')}`, 'cp-row-sub');
  if (costInfo.cacheSavingsCny > 0) html += row(t('finishInfo.cacheSavings'), fCny(costInfo.cacheSavingsCny), 'cp-row-save');
  html += `</div>`;

  // ── Total ──
  const _totalLabel = isSubTurn ? `${t('finishInfo.quotaPrefix')} · Total (≈)` : 'Total';
  html += `<div class="cp-total-row"><span>${escapeHtml(_totalLabel)}</span><span class="cp-total-val">${escapeHtml(fCny(costInfo.costCny))}</span></div>`;

  // ── Task ID (the whole user→assistant turn, across ALL tool rounds) ──
  //   Always shown (not debug-gated): this is the single id the user quotes
  //   back to us so we can grep the matching '[Task:<id>]' lines in app.log
  //   for root-cause analysis. Click to copy.
  if (taskId) {
    const _tidSafe = String(taskId).replace(/\\/g, '\\\\').replace(/'/g, "\\'");
    html += `<div class="cp-taskid-row" title="${escapeHtml(t('finishInfo.taskIdTip', { id: taskId }))}" data-tofu-action="event.stopPropagation();_safeClipboardWrite('${_tidSafe}');this.classList.add('cp-copied')">Task ID: <span class="cp-taskid-val">${escapeHtml(taskId)}</span></div>`;
  }

  // ── Trace ids (debug only) ──
  if (_dbg) {
    const traceIds = rounds.map(rd => (rd.usage || {}).trace_id).filter(Boolean);
    const lastTrace = traceIds.length ? traceIds[traceIds.length - 1] : (u.trace_id || '');
    if (lastTrace) {
      html += `<div class="cp-trace-row" title="${escapeHtml(traceIds.join('\n') || lastTrace)}">TraceId: ${escapeHtml(lastTrace)}</div>`;
    }
  }

  return html;
}

// One floating popover element, reused across cost tags.
let _costPopoverEl = null;

function _hideCostPopover() {
  if (_costPopoverEl) { _costPopoverEl.remove(); _costPopoverEl = null; }
  document.removeEventListener('click', _costPopoverOutside, true);
  window.removeEventListener('scroll', _costPopoverScroll, true);
  window.removeEventListener('resize', _hideCostPopover, true);
}

function _costPopoverOutside(e) {
  if (!(e.target instanceof Element)) return;
  if (_costPopoverEl && !_costPopoverEl.contains(e.target) && !e.target.closest('.cost-tag-detail')) {
    _hideCostPopover();
  }
}

// Scroll-dismiss handler. Registered with capture:true so it fires for
// ANY scroll on the page — but a scroll INSIDE the popover (its own
// .cp-rounds / body overflow) must NOT close it, else the panel can never
// be scrolled. Ignore scrolls whose target is within the popover.
function _costPopoverScroll(e) {
  if (_costPopoverEl && e.target instanceof Node && _costPopoverEl.contains(e.target)) return;
  _hideCostPopover();
}

/** Toggle the floating cost popover anchored to the clicked cost tag. */
function _toggleCostPopover(ev, tagEl) {
  ev.stopPropagation();
  const wasOpen = _costPopoverEl && _costPopoverEl._anchor === tagEl;
  _hideCostPopover();
  if (wasOpen) return;

  const data = tagEl.querySelector('.cost-popover-data');
  if (!data) return;
  /* Lazy build (Epic-E sub-8): the core bar no longer embeds pre-built
   * popover HTML — renderFinishInfo stashes the build ctx in the
   * _costCtxByTurnId Map and this module (deferred) builds on FIRST
   * open. Embedded content (a mixed-shape bundle where core still
   * embeds) wins when present. */
  if (!data.innerHTML.trim()) {
    const _turnId = tagEl.closest('[data-turn-id]')?.dataset?.turnId || '';
    const _ctx = _turnId && (typeof _costCtxByTurnId !== 'undefined')
      ? _costCtxByTurnId.get(_turnId) : null;
    if (_ctx) data.innerHTML = _buildCostPopover(_ctx);
  }
  if (!data.innerHTML.trim()) return;

  const pop = document.createElement('div');
  pop.className = 'cost-popover';
  pop._anchor = tagEl;
  pop.innerHTML = data.innerHTML;
  pop.style.position = 'fixed';
  pop.style.top = '-9999px';
  pop.style.left = '-9999px';
  document.body.appendChild(pop);

  const M = 8;                       // viewport margin
  const GAP = 8;                     // gap between tag and popover
  const vh = window.innerHeight;
  const r = tagEl.getBoundingClientRect();
  const pw = pop.offsetWidth || 320;
  let ph = pop.offsetHeight || 200;

  // Horizontal: align left edge to the tag, clamp into the viewport.
  let left = Math.round(r.left);
  const maxLeft = window.innerWidth - pw - M;
  if (left > maxLeft) left = Math.max(M, maxLeft);
  if (left < M) left = M;

  // Vertical: pick the side (above / below) with more room, then cap the
  // popover's max-height to the available space so a tall breakdown gets an
  // internal scrollbar instead of overflowing off-screen.
  const spaceAbove = r.top - GAP - M;
  const spaceBelow = vh - r.bottom - GAP - M;
  let top;
  if (ph <= spaceAbove) {
    top = Math.round(r.top - ph - GAP);          // fits above
  } else if (ph <= spaceBelow) {
    top = Math.round(r.bottom + GAP);            // fits below
  } else if (spaceAbove >= spaceBelow) {
    pop.style.maxHeight = `${Math.max(120, Math.floor(spaceAbove))}px`;
    ph = pop.offsetHeight;
    top = Math.round(Math.max(M, r.top - ph - GAP));
  } else {
    pop.style.maxHeight = `${Math.max(120, Math.floor(spaceBelow))}px`;
    top = Math.round(r.bottom + GAP);
  }
  pop.style.left = `${left}px`;
  pop.style.top = `${top}px`;
  _costPopoverEl = pop;

  setTimeout(() => {
    document.addEventListener('click', _costPopoverOutside, true);
    window.addEventListener('scroll', _costPopoverScroll, true);
    window.addEventListener('resize', _hideCostPopover, true);
  }, 0);
}

// BEGIN GENERATED LAZY RUNTIME PORTS — cost-popover
runtimeScope._cacheBreakReason = _cacheBreakReason;
// END GENERATED LAZY RUNTIME PORTS
// BEGIN GENERATED LAZY RUNTIME ACTIONS — cost-popover
runtimeScope._toggleCostPopover = _toggleCostPopover;
// END GENERATED LAZY RUNTIME ACTIONS
