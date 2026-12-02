"""Content-free transformation lineage tracking backed by `tofu-core-utils`."""
from copy import deepcopy

from lib.conversation_sync.settled_rows import is_settled, memo_get, memo_put
from lib.error_envelope._rust_bridge import call as _rust_call
from lib.llm_sanitize.context_sections import context_sections, memoized_text

SPAN_FIELD = '_contextLineageSpans'
BODY_FIELD = '_context_lineage'
_SPAN_HASH_KEY = 'lineage-span-hash'


def text_parts(content):
    return [(i, t) for i, t in _rust_call('ls_text_parts', {'content': content})]


def span_hash(text):
    return _rust_call('ls_span_hash', {'text': text})


def range_hash(text, start, end):
    return memoized_text(('span-sha256', text, start, end),
                         lambda: span_hash(text[start:end]))


def _locate_target(document, location):
    if not isinstance(location, dict):
        return None, None, None, None, None
    region = location.get('region')
    part, start, end = (location.get(k) for k in ('part', 'start', 'end'))
    if any(type(v) is not int for v in (part, start, end)):
        return None, None, None, None, None
    carrier = memo_key = None
    if region in ('messages', 'input'):
        index, messages = location.get('message'), document.get(region)
        if (type(index) is not int or not isinstance(messages, list)
                or not 0 <= index < len(messages) or not isinstance(messages[index], dict)):
            return None, None, None, None, None
        row = messages[index]
        if is_settled(row):
            carrier, memo_key = row, (_SPAN_HASH_KEY, part, start, end)
        content = row.get('content')
    elif region in ('system', 'instructions'):
        content = document.get(region)
        if isinstance(content, list) and 0 <= part < len(content) and is_settled(content[part]):
            carrier, memo_key = content[part], (_SPAN_HASH_KEY, start, end)
    else:
        return None, None, None, None, None
    parts = content if isinstance(content, list) else [content]
    selected = parts[part] if 0 <= start <= end and 0 <= part < len(parts) else None
    return selected, carrier, memo_key, start, end


def _slice_part(selected, start, end):
    if selected is None:
        return None
    res = _rust_call('ls_slice_part_text', {'part': selected, 'start': start, 'end': end})
    return None if res['slice'] is None else (res['text'], res['slice'])


def observed_span(document, location):
    selected, _carrier, _key, start, end = _locate_target(document, location)
    sliced = _slice_part(selected, start, end)
    return None if sliced is None else sliced[1]


def observed_span_hash(document, location):
    selected, carrier, key, start, end = _locate_target(document, location)
    if carrier is None:
        sliced = _slice_part(selected, start, end)
        return None if sliced is None else range_hash(sliced[0], start, end)
    held = memo_get(carrier, key)
    if held is None:
        sliced = _slice_part(selected, start, end)
        held = memo_put(carrier, key, (None if sliced is None else span_hash(sliced[1]),))
    return held[0]


def copy_trace(trace):
    return deepcopy(trace)


def verify_lineage(trace, document, stage):
    sources = trace.get('sources')
    if not sources:
        return
    observed = {
        str(i): observed_span_hash(document, src.get('output'))
        for i, src in enumerate(sources) if src.get('status') == 'located'
    }
    if observed:
        trace['sources'] = _rust_call('ls_verify_lineage', {
            'sources': sources, 'stage': stage, 'observed_hashes': observed,
        })


class MessageLineage:
    """One builder's source map; only JSON hashes/positions survive finish()."""

    def __init__(self, original, cleaned):
        self.sources, self._hashes, entries = [], {}, []
        valid = [(i, msg) for i, msg in enumerate(original) if isinstance(msg, dict)]
        for clean_idx, ((input_idx, msg), _clean) in enumerate(zip(valid, cleaned)):
            composer, receipt = bool(msg.get('_contextComposer')), msg.get('_contextInjection')
            if not composer and not isinstance(receipt, dict):
                continue
            content = msg.get('content')
            parts = dict(text_parts(content)) if composer else {}
            sec_rows = [
                {'id': s.id, 'content_hash': s.content_hash, 'part': s.part,
                 'start': s.start, 'end': s.end,
                 'span_hash': self._span_hash(parts[s.part], s.start, s.end)}
                for s in (context_sections(content) if composer else ())
                if isinstance(parts.get(s.part), str)
            ]
            is_str = isinstance(content, str)
            ev_hash = (
                self._span_hash(content, 0, len(content))
                if (is_str and isinstance(receipt, dict)
                    and isinstance(receipt.get('id'), str) and receipt['id']
                    and msg.get('_contextInjectionId') == receipt['id'])
                else None
            )
            if sec_rows or ev_hash is not None:
                blocks = msg.get('_contextBlocks')
                entries.append({
                    'input_index': input_idx, 'clean_index': clean_idx,
                    'context_blocks': blocks if isinstance(blocks, list) else [],
                    'sections': sec_rows,
                    'context_injection': receipt if isinstance(receipt, dict) else None,
                    'context_injection_id': msg.get('_contextInjectionId'),
                    'content_is_str': is_str, 'content_len': len(content) if is_str else 0,
                    'event_span_hash': ev_hash,
                })
        if entries:
            seeded = _rust_call('ls_lineage_seed', {'entries': entries})
            self.sources = seeded['sources']
            for row in seeded['message_spans']:
                cleaned[row['clean_index']][SPAN_FIELD] = row['spans']
        self.observe('field_projection', cleaned)

    def _span_hash(self, text, start, end):
        _, ranges = self._hashes.setdefault(id(text), (text, {}))
        key = (start, end)
        if key not in ranges:
            ranges[key] = range_hash(text, start, end)
        return ranges[key]

    def observe(self, stage, messages):
        if not self.sources:
            return
        observations = []
        for index, message in enumerate(messages):
            if not isinstance(message, dict) or SPAN_FIELD not in message:
                continue
            parts = dict(text_parts(message.get('content')))
            obs_spans = [
                {**sp, 'actualHash': (
                    self._span_hash(parts[sp['part']], sp['start'], sp['end'])
                    if (isinstance(parts.get(sp['part']), str)
                        and type(sp['start']) is int and type(sp['end']) is int
                        and 0 <= sp['start'] <= sp['end'] <= len(parts[sp['part']]))
                    else None
                )}
                for sp in message.get(SPAN_FIELD, ())
            ]
            observations.append({'message': index, 'spans': obs_spans})
        self.sources = _rust_call('ls_lineage_observe', {
            'sources': self.sources, 'stage': stage, 'observations': observations,
        })

    def finish(self, messages, stage='canonical'):
        self.observe(stage, messages)
        for message in messages:
            if isinstance(message, dict):
                message.pop(SPAN_FIELD, None)
        return {'version': 1, 'stage': stage, 'sources': copy_trace(self.sources)}


def merge_spans(left, right, old_content, new_content):
    left_spans, right_spans = left.get(SPAN_FIELD, []), right.get(SPAN_FIELD, [])
    if not left_spans and not right_spans:
        return
    merged = _rust_call('ls_merge_spans', {
        'left_spans': left_spans, 'right_spans': right_spans,
        'old_is_list': isinstance(old_content, list),
        'new_is_list': isinstance(new_content, list),
        'old_len': len(old_content) if isinstance(old_content, (list, str)) else 0,
        'old_truthy': bool(old_content), 'new_truthy': bool(new_content),
    })
    if merged is not None:
        left[SPAN_FIELD] = merged


def replace_spans(spans, part, text, old, new):
    updated = _rust_call('ls_replace_spans', {
        'spans': list(spans), 'part': part, 'text': text, 'old': old, 'new': new,
    })
    for orig, row in zip(spans, updated):
        orig.clear()
        orig.update(row)


class ProjectionLineage:
    """Protocol emitters map one known source message to its emitted content."""

    def __init__(self, body, stage):
        self.trace = copy_trace(body.get(BODY_FIELD) or {})
        verify_lineage(self.trace, body, 'canonical_ingress')
        self.stage, self.by_message, self.mapped = stage, {}, set()
        for ordinal, source in enumerate(self.trace.get('sources', ())):
            loc = source.get('output') or {}
            if source.get('status') == 'located' and loc.get('region') == 'messages':
                self.by_message.setdefault(loc['message'], []).append((ordinal, source))

    def emit(self, source_index, source_content, target_content, *,
             message=None, region='messages', part_offset=0):
        sources = self.by_message.get(source_index)
        if not sources:
            return
        candidates = _rust_call('ls_projection_emit', {
            'source_content': source_content, 'target_content': target_content,
            'sources': [{'ordinal': o, 'source': s} for o, s in sources],
            'message': message, 'region': region, 'part_offset': part_offset,
        })
        by_ord = dict(sources)
        for cand in candidates:
            if range_hash(cand['text'], cand['start'], cand['end']) == cand['expected_hash']:
                by_ord[cand['ordinal']]['output'] = cand['output']
                self.mapped.add(cand['ordinal'])

    def finish(self, output):
        if not self.trace:
            return
        self.trace = _rust_call('ls_projection_finish', {
            'trace': self.trace, 'mapped': sorted(self.mapped), 'stage': self.stage,
        })
        output[BODY_FIELD] = self.trace
