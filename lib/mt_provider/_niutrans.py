"""lib/mt_provider/_niutrans.py — NiuTrans v1/v2 API adapters."""

import time

import requests

from lib.http_transport.client import http_post
from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

from ._config import _REQUEST_TIMEOUT

logger = get_logger(__name__)


class MtProviderError(RuntimeError):
    """The MT provider failed or rejected the request."""


def _niutrans_translate(text, source, target, cfg):
    plan = _tail_call('mt_provider.niutrans_plan', {
        'source': source or '', 'target': target or '', 'cfg': cfg or {},
    }, sanitize=True)
    if plan['version'] == 'v2':
        return _niutrans_v2(
            text, plan['src_lang'], plan['tgt_lang'],
            plan['api_key'], plan['app_id'], plan['api_url'])
    return _niutrans_v1(
        text, plan['src_lang'], plan['tgt_lang'], plan['api_key'], plan['api_url'])


def _niutrans_v1(text, src_lang, tgt_lang, api_key, api_url=''):
    req = _tail_call('mt_provider.build_niutrans_v1_request', {
        'text': text, 'src_lang': src_lang, 'tgt_lang': tgt_lang,
        'api_key': api_key, 'api_url': api_url,
    })
    try:
        resp = http_post(req['url'], data=req['payload'], timeout=_REQUEST_TIMEOUT)
        resp.raise_for_status()
        data = resp.json()
    except requests.Timeout:
        logger.warning('[MT:niutrans-v1] Timeout after %ds', _REQUEST_TIMEOUT)
        raise MtProviderError('NiuTrans API timeout')
    except requests.RequestException as e:
        logger.warning('[MT:niutrans-v1] Request failed: %s', e)
        raise MtProviderError('NiuTrans API request failed: %s' % e)
    except (ValueError, TypeError) as e:
        logger.warning('[MT:niutrans-v1] Invalid response: %s', e)
        raise MtProviderError('NiuTrans API invalid response')
    parsed = _tail_call('mt_provider.parse_niutrans_v1_response', {'data': data}, sanitize=True)
    if not parsed.get('ok'):
        raise MtProviderError(parsed['error'])
    return parsed['result']


def _niutrans_v2(text, src_lang, tgt_lang, api_key, app_id, api_url=''):
    req = _tail_call('mt_provider.build_niutrans_v2_request', {
        'text': text, 'src_lang': src_lang, 'tgt_lang': tgt_lang,
        'api_key': api_key, 'app_id': app_id, 'api_url': api_url,
        'timestamp': str(int(time.time() * 1000)),
    })
    try:
        resp = http_post(req['url'], json=req['payload'], timeout=_REQUEST_TIMEOUT)
        resp.raise_for_status()
        data = resp.json()
    except requests.Timeout:
        logger.warning('[MT:niutrans-v2] Timeout after %ds', _REQUEST_TIMEOUT)
        raise MtProviderError('NiuTrans v2 API timeout')
    except requests.RequestException as e:
        logger.warning('[MT:niutrans-v2] Request failed: %s', e)
        raise MtProviderError('NiuTrans v2 API request failed: %s' % e)
    except (ValueError, TypeError) as e:
        logger.warning('[MT:niutrans-v2] Invalid response: %s', e)
        raise MtProviderError('NiuTrans v2 API invalid response')
    parsed = _tail_call('mt_provider.parse_niutrans_v2_response', {'data': data}, sanitize=True)
    if not parsed.get('ok'):
        raise MtProviderError(parsed['error'])
    return parsed['result']
