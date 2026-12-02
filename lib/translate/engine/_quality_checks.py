"""Pure translation content checks and leading-reasoning cleanup."""

from lib.knowledge import _rust_bridge

_call = _rust_bridge.call


def _strip_model_thinking(text):
    return _call('translate_strip_model_thinking', {'text': text}) if text else text


def _targets_chinese(target):
    return bool(_call('translate_targets_chinese', {'target': target or ''}))


def _verdict(op, payload):
    res = _call(op, payload)
    return bool(res['rejected']), str(res['reason'])


def _translation_truncation_verdict(text, clen, finish, target_is_chinese, model, source_text=''):
    return _verdict('translate_truncation_verdict', {
        'text': text, 'clen': clen, 'finish': finish or '',
        'target_is_chinese': bool(target_is_chinese), 'model': model or '', 'source_text': source_text or '',
    })


def _translation_noop_verdict(output, source_text, target, model):
    return _verdict('translate_noop_verdict', {'output': output, 'source_text': source_text, 'target': target or '', 'model': model or ''})


def _translation_flip_verdict(output, source_text, target_is_chinese, model):
    return _verdict('translate_flip_verdict', {'output': output, 'source_text': source_text, 'target_is_chinese': bool(target_is_chinese), 'model': model or ''})


def overgeneration_verdict(output, clen, model, *, ratio, absolute, minimum_input):
    return _verdict('translate_overgeneration_verdict', {
        'output': output, 'clen': clen, 'model': model or '',
        'ratio': float(ratio), 'absolute': float(absolute), 'minimum_input': int(minimum_input),
    })


def _source_identifiers(source_text):
    return _call('translate_source_identifiers', {'source_text': source_text})


def _translation_identifier_verdict(output, source_text, model):
    return _verdict('translate_identifier_verdict', {'output': output, 'source_text': source_text, 'model': model or ''})


def translation_candidate_verdict(text, source_text, *, clen, target, target_is_chinese, finish, model, overgeneration_verdict):
    base = {
        'text': text, 'source_text': source_text, 'clen': clen, 'target': target or '',
        'target_is_chinese': bool(target_is_chinese), 'finish': finish or '', 'model': model or '',
    }
    params_fn = getattr(overgeneration_verdict, '_engine_overgen_params', None)
    if callable(params_fn):
        ratio, absolute, minimum_input = params_fn()
        res = _call('translate_candidate_verdict', {
            **base, 'overgen_ratio': float(ratio), 'overgen_abs': float(absolute), 'overgen_min_input': int(minimum_input),
        })
        return str(res['verdict']), str(res['reason'])
    pre = _call('translate_candidate_verdict', {**base, 'stop_before_overgen': True})
    if pre['verdict'] != 'ok':
        return str(pre['verdict']), str(pre['reason'])
    rejected, reason = overgeneration_verdict(text, clen, model)
    if rejected:
        return 'over_generated', reason
    rejected, reason = _translation_identifier_verdict(text, source_text, model)
    return ('dropped_identifier', reason) if rejected else ('ok', '')
