"""Conversation cancellation attribution on the existing durable control port.

Entry: encode_cancellation at Stop, decode_cancellation at the claimed worker.
The worker-job authority retains the first opaque reason. This versioned domain
envelope preserves the same cause/provenance as local TaskRuntime cancellation;
it adds no storage, polling loop or second cancellation authority.
"""
import json

from lib.durable_worker import WorkerProtocolError

try:
    import tofu_conversation_sync as _native
except ImportError:  # source checkout / pure install: Python oracle below.
    _native = None

_CONTRACT = 'tofu.conversation-cancel/v1'


def _python_encode_cancellation(reason='', detail=''):
    if not isinstance(reason, str) or not isinstance(detail, str):
        raise TypeError('conversation cancellation cause must be text')
    if not reason:
        return 'user_stop'
    return json.dumps({'contract': _CONTRACT, 'reason': reason, 'detail': detail},
                      ensure_ascii=False, separators=(',', ':'))


def _python_decode_cancellation(value):
    if not isinstance(value, str):
        raise WorkerProtocolError('conversation cancellation cause must be text')
    if value in ('', 'user_stop'):
        return '', ''
    if not value.startswith('{'):
        return value, ''
    try:
        payload = json.loads(value)
    except ValueError as error:
        raise WorkerProtocolError('invalid conversation cancellation envelope') from error
    if (not isinstance(payload, dict) or payload.get('contract') != _CONTRACT
            or not isinstance(payload.get('reason'), str) or not payload['reason']
            or not isinstance(payload.get('detail'), str)):
        raise WorkerProtocolError('invalid conversation cancellation envelope')
    return payload['reason'], payload['detail']

def encode_cancellation(reason='', detail=''):
    if not isinstance(reason, str) or not isinstance(detail, str):
        raise TypeError('conversation cancellation cause must be text')
    if _native is not None:
        return _native.encode_cancellation(reason, detail)
    return _python_encode_cancellation(reason, detail)


def decode_cancellation(value):
    if not isinstance(value, str):
        raise WorkerProtocolError('conversation cancellation cause must be text')
    if _native is not None:
        try:
            return _native.decode_cancellation(value)
        except ValueError as error:
            raise WorkerProtocolError('invalid conversation cancellation envelope') from error
    return _python_decode_cancellation(value)

