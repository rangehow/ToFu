"""Access-matrix cell-probe engine — server-owned background reachability test.

Moved out of ``routes/config.py`` (2026-06). Sends a tiny real request to
every (key × wire-id) SLOT of a provider and validates its output payload.
The probed (key, id) set is the dispatcher's own slot set
each key's pool resolved through ``resolve_request_ids`` (an explicit
``request_ids`` pool, possibly replaced per key by ``key_access``, else
``[model_id] + aliases``) — because each wire id on a gateway can route to
a genuinely DIFFERENT upstream model, and a (key, id) pair the dispatcher
never routes is not worth a verdict.

The probe starts requested tasks and cell calls on demand.
Progress is persisted to disk (``data/config/probe_cache/``) as a secret-free
snapshot, so closing Settings keeps live progress and a restart preserves the
last evidence while visibly terminalising work the dead process cannot resume.

This module is the only probe-policy owner. New work is admitted through
``submit_provider_probe_task`` and its demand-created task lane; delivery routes call
that public boundary instead of re-exporting private probe functions.

NOTE for tests: ``probe_cell_multi`` / ``run_cell_probe_task`` call
``probe_one_cell`` THROUGH THIS MODULE'S global, so
``mock.patch.object(lib.provider.provider_probe, 'probe_one_cell', ...)`` (or patching
the re-exported name) takes effect. Same for ``probe_cache_path``.
"""

import base64
import io
import json
import re
import threading
import time as _time
from collections import OrderedDict
from concurrent.futures import as_completed
from lib.agent_core.worker_executor import RecoverableAgentExecutor

from lib.agent_core.fair_work_lane import (
    OwnerFairWorkLane,
)
from lib.config_dir import config_path as _config_path
from lib.error_envelope import from_exception
from lib.json_store import locked_path, write_json_atomic
from lib.llm.request import strip_internal_request_fields
from lib.llm.llm_errors import _is_route_missing_error
from lib.log import get_logger
from lib.model_info.capability_taxonomy import is_chat_model as _is_chat_model
from lib.provider.provider_probe_policy import resolve_provider_probe_budget
from lib.tool_results import _rust_bridge

# Verdict for cells whose capabilities have no probe surface we implement
# (anything outside image_gen / embedding / transcription). Chat-probing a
# non-chat model is a guaranteed false positive (the Meituan gateway's Java
# router hits ``Random.nextInt(0)`` → "bound must be positive" when the
# chat-binding candidate list is empty), so unknown non-chat cells are
# skipped rather than chat-probed. Known non-chat modalities are probed via
# their REAL endpoint — see nonchat_probe_fn().
SKIPPED = 'skipped'

# Public snapshot contract. Version 2 is the first version in which ``ok``
# means a semantically valid response payload was observed. Version 1 treated
# HTTP 400 as success and treated any HTTP 200 body as success, which produced
# contradictory UI such as a green pip whose tooltip said ``HTTP 400``.
PROBE_SCHEMA_VERSION = 2

_HTTP_STATUS_RE = re.compile(r'\bHTTP\s+(\d{3})\b', re.IGNORECASE)
_CHAT_PROBE_PROMPT = 'Reply with exactly OK.'
# Reasoning-capable models burn tokens on thinking BEFORE any visible text
# (observed: glm-5.2 spent all 16 on reasoning_tokens under the old budget),
# so the budget must leave room for thinking AND a short answer.
_CHAT_PROBE_MAX_TOKENS = 64
_UNSET = object()

# Image cells generate one real (tiny) billed image per probe, so they get a
# single attempt regardless of the matrix attempts selector — multiplying a
# billed generation to filter a rare transient 429 is a bad trade.
_IMAGE_PROBE_MIN_TIMEOUT = 60  # generation routinely takes 10-40s

logger = get_logger(__name__)


def _probe_transport_failure(error):
    # Transport exception messages can quote header values and request data.
    error_class = type(error).__name__
    logger.warning('[CellProbe] transport error: %s', error_class)
    return 'unavailable', 'network: %s' % error_class


def probe_one_cell(base_url, api_key, model_id, extra_headers, timeout,
                   protocol='openai', oauth='', adapter=None,
                   owner_user_id: int | None = None, *, on_prepared_headers=None):
    """Send a minimal completion to test one (key, model) pair.

    Returns one of: 'ok', 'rate_limited', 'unauthorized', 'not_found',
    'unavailable', 'error' plus a short human-readable detail string.

    ``ok`` is intentionally strict: the endpoint must return 2xx *and* a
    protocol-valid response containing generated output. Merely reaching the
    gateway is not enough. In particular, HTTP 400 is ``bad_request`` even if
    it proves a route exists — the app cannot consume a request the provider
    rejects, so painting that cell green would be a false promise.

    ``protocol='anthropic'`` probes the Anthropic Messages API
    (``POST /v1/messages`` with ``x-api-key`` + ``anthropic-version``)
    instead of OpenAI Chat Completions. ``protocol='responses'`` probes the
    Responses API (``POST …/responses``). The status→verdict table is
    identical for all protocols.

    ``oauth`` (``'claude'``/``'codex'``) marks a SUBSCRIPTION provider whose
    configured api_key is the 'oauth-managed' SENTINEL — probing with it
    literally would return a 401 and wrongly flag a working subscription as
    recommend-disable. We resolve the live per-request token via
    :func:`lib.oauth.outbound.resolve_oauth_request` and send it as
    ``x-api-key`` (Anthropic's 2026 block rejects ``Authorization: Bearer``
    for subscription tokens). A provider with no usable token is reported as
    the NEUTRAL verdict ``'not_logged_in'`` — never a model fault, never
    recommend-disable. ``owner_user_id`` is optional only for direct-network
    providers; OAuth and adapter probes need the request-captured owner to use
    desktop egress and otherwise fail closed. The optional
    ``on_prepared_headers`` observer receives the final values of explicit
    header names only for a verifiable direct Requests response; the probe
    verdict is independent of whether that observation is available.
    """
    from lib.http_transport.client import http_post, prepared_response_headers
    # Model-routing v2 stores the Responses wire as ``openai_responses``
    # (``contracts/model_routing_v2.schema.json``). Only ``lib/llm_dispatch/
    # slot.py`` normalized that spelling — the probe did not, so a Responses
    # Connection was probed on ``/chat/completions`` and answered 400
    # ``配置不存在``: a false not-found for a model the dispatcher serves.
    # Normalize here, the one choke point every probe surface shares.
    if protocol == 'openai_responses':
        protocol = 'responses'
    owner_scope = ''
    if owner_user_id is not None:
        from lib.identity import require_user_id
        owner_scope = str(require_user_id(
            owner_user_id, context='provider probe owner'))

    # ── Subscription-ADAPTER providers (E4) ─────────────────────────────
    # The provider IS a CLIProxyAPI sidecar on the user's desktop agent;
    # its base_url is loopback-ON-THE-AGENT. Probe the cell through the
    # bridge relay with the provider's api_key (the adapter key, minted
    # server-side) and classify the status exactly like a direct probe.
    if adapter:
        import json as _json
        from urllib.parse import urlparse as _urlparse
        from lib.desktop import adapter as _ad
        from lib.desktop.egress import EgressUnavailable as _EU
        url = base_url.rstrip('/') + '/chat/completions'
        _pu = _urlparse(url)
        path = _pu.path + (('?' + _pu.query) if _pu.query else '')
        headers = {'Authorization': 'Bearer %s' % api_key} if api_key else {}
        if extra_headers:
            headers.update(extra_headers)
        payload = {
            'model': model_id,
            'messages': [{'role': 'user', 'content': _CHAT_PROBE_PROMPT}],
            'max_tokens': _CHAT_PROBE_MAX_TOKENS,
            'stream': False,
        }
        try:
            resp = _ad.relay_http(
                adapter.get('agent_id', ''), int(adapter.get('port') or 0),
                path, method='POST', headers=headers,
                body=_json.dumps(payload).encode(), timeout=timeout,
                user_id=owner_scope)
        except _EU as e:
            logger.debug('[CellProbe] %s @ %s desktop egress unavailable: %s',
                         model_id, base_url, e)
            return 'unavailable', str(e)[:160]
        except Exception as e:
            return _probe_transport_failure(e)
        code = resp.status_code
        try:
            body = resp.text[:65536]
        except (UnicodeDecodeError, ValueError, OSError, AttributeError) as e:
            logger.debug('[CellProbe] %s @ %s: could not read response body: %s',
                         model_id, base_url, e)
            body = ''
        return _classify_verified(
            code, body, validate=lambda parsed, raw, raw_bytes:
            _validate_chat_response(parsed, raw, raw_bytes, 'openai'),
            proof='generated text', surface='/chat/completions',
            secret_values=(api_key,))

    # ── Subscription (OAuth) providers ──────────────────────────────────
    if oauth:
        if oauth == 'codex':
            from lib.oauth.codex import codex_translate_request
            from lib.oauth.outbound import resolve_oauth_request
            canonical = {
                'model': model_id,
                'messages': [{'role': 'user', 'content': _CHAT_PROBE_PROMPT}],
                'max_tokens': _CHAT_PROBE_MAX_TOKENS,
                'stream': True,
            }
            try:
                token, identity_headers, canonical = resolve_oauth_request(
                    'codex', canonical, extra_headers, user_id=owner_scope)
            except RuntimeError:
                return 'not_logged_in', ('Codex subscription not logged in '
                                         '(no valid OAuth token)')
            hdrs = {'Content-Type': 'application/json',
                    **identity_headers, 'Authorization': f'Bearer {token}'}
            account_id = hdrs.get('chatgpt-account-id', '')
            body = strip_internal_request_fields(codex_translate_request(canonical))
            url = f'{base_url.rstrip("/")}/responses'
            import json as _json
            from lib.desktop import egress as _eg
            try:
                route = _eg.route_request(url, user_id=owner_scope)
                if route == 'direct':
                    resp = http_post(url, json=body, headers=hdrs,
                                     timeout=timeout)
                    code = resp.status_code
                    try:
                        resp_body = resp.text[:65536]
                    except (UnicodeDecodeError, ValueError, OSError) as e:
                        logger.debug('[CellProbe] codex %s: could not read response body: %s',
                                     model_id, e)
                        resp_body = ''
                else:
                    reader = _eg.open_stream(url, method='POST', headers=hdrs,
                                             body=_json.dumps(body).encode(),
                                             agent_id=route,
                                             user_id=owner_scope)
                    code = reader.status_code
                    resp_body = reader.read_all_text()[:65536]
            except _eg.EgressUnavailable as e:
                logger.debug('[CellProbe] codex %s desktop egress unavailable: %s',
                             model_id, e)
                return 'unavailable', str(e)[:160]
            except Exception as e:
                return _probe_transport_failure(e)
            return _classify_verified(
                code, resp_body,
                validate=lambda parsed, raw, raw_bytes:
                _validate_chat_response(parsed, raw, raw_bytes, 'responses'),
                proof='generated text', surface='/responses',
                secret_values=(token, account_id))
        from lib.llm.anthropic_outbound import anthropic_messages_url
        from lib.oauth.outbound import claude_oauth_url, resolve_oauth_request
        payload = {
            'model': model_id,
            'messages': [{'role': 'user', 'content': _CHAT_PROBE_PROMPT}],
            'max_tokens': _CHAT_PROBE_MAX_TOKENS,
        }
        try:
            token, hdrs, body = resolve_oauth_request(
                oauth, payload, extra_headers, user_id=owner_scope)
        except RuntimeError as e:
            # Not logged in / refresh failed — a SESSION state, not a model
            # fault. Distinct from an authenticated 401.
            logger.info('[CellProbe] %s @ %s oauth token unavailable: %s',
                        model_id, base_url, e)
            return 'not_logged_in', str(e)[:160]
        url = claude_oauth_url(anthropic_messages_url(base_url))
        headers = {
            'Content-Type': 'application/json',
            'anthropic-version': '2023-06-01',
        }
        headers.update(hdrs or {})          # beta flags, x-app, User-Agent
        headers.pop('Authorization', None)  # subscription tokens ride x-api-key
        headers['x-api-key'] = token
        payload = body                      # resolve prepends the identity block
        import json as _json
        from lib.desktop import egress as _eg
        try:
            route = _eg.route_request(url, user_id=owner_scope)
        except _eg.EgressUnavailable as e:
            logger.debug('[CellProbe] %s @ %s egress route unavailable: %s',
                         model_id, base_url, e)
            return 'unavailable', str(e)[:160]
        try:
            if route == 'direct':
                resp = http_post(url, json=payload, headers=headers,
                                 timeout=timeout)
            else:
                resp = _eg.egress_http(url, method='POST', headers=headers,
                                       body=_json.dumps(payload).encode(),
                                       timeout=timeout, user_id=owner_scope,
                                       agent_id=route)
        except _eg.EgressUnavailable as e:
            logger.debug('[CellProbe] %s @ %s desktop egress unavailable: %s',
                         model_id, base_url, e)
            return 'unavailable', str(e)[:160]
        except Exception as e:
            return _probe_transport_failure(e)
        code = resp.status_code
        try:
            resp_body = resp.text[:65536]
        except (UnicodeDecodeError, ValueError, OSError) as e:
            logger.debug('[CellProbe] %s @ %s: could not read response body: %s',
                         model_id, base_url, e)
            resp_body = ''
        return _classify_verified(
            code, resp_body,
            validate=lambda parsed, raw, raw_bytes:
            _validate_chat_response(parsed, raw, raw_bytes, 'anthropic'),
            proof='generated text', surface='/v1/messages',
            secret_values=(token,))

    # Keep the output budget tiny but large enough for reasoning-capable
    # providers to produce visible text. A successful HTTP envelope without
    # generated content is deliberately not sufficient evidence.
    if protocol == 'responses':
        # Responses API providers (DeepSeek …) — minimal stateless payload.
        from lib.llm.responses_outbound import (
            openai_body_to_responses, responses_url,
        )
        url = responses_url(base_url)
        headers = {'Authorization': 'Bearer %s' % api_key} if api_key else {}
        if extra_headers:
            headers.update(extra_headers)
        payload, _rev = openai_body_to_responses(
            {'model': model_id,
             'messages': [{'role': 'user', 'content': _CHAT_PROBE_PROMPT}],
             'max_tokens': _CHAT_PROBE_MAX_TOKENS},
            profile='default', stream=False)
    elif protocol == 'anthropic':
        from lib.llm.anthropic_outbound import (
            anthropic_headers, anthropic_messages_url,
        )
        url = anthropic_messages_url(base_url)
        headers = anthropic_headers(api_key, extra_headers)
        payload = {
            'model': model_id,
            'messages': [{'role': 'user', 'content': _CHAT_PROBE_PROMPT}],
            'max_tokens': _CHAT_PROBE_MAX_TOKENS,
        }
        from lib.llm.gateway_shape import (
            apply_gateway_anthropic_shape, gateway_anthropic_headers,
        )
        headers.update(gateway_anthropic_headers(base_url))
        payload = apply_gateway_anthropic_shape(payload, base_url)
    else:
        url = base_url.rstrip('/') + '/chat/completions'
        headers = {'Authorization': 'Bearer %s' % api_key} if api_key else {}
        if extra_headers:
            headers.update(extra_headers)
        payload = {
            'model': model_id,
            'messages': [{'role': 'user', 'content': _CHAT_PROBE_PROMPT}],
            'max_tokens': _CHAT_PROBE_MAX_TOKENS,
            'stream': False,
        }
    payload = strip_internal_request_fields(payload)
    try:
        resp = http_post(url, json=payload, headers=headers, timeout=timeout)
    except Exception as e:
        return _probe_transport_failure(e)

    if on_prepared_headers is not None:
        observed = prepared_response_headers(
            resp, method='POST', url=url, names=extra_headers or ())
        if observed is not None:
            on_prepared_headers(observed)
    code = resp.status_code
    try:
        body = resp.text[:65536]
    except (UnicodeDecodeError, ValueError, OSError) as e:
        logger.debug('[CellProbe] %s @ %s: could not read response body: %s',
                     model_id, base_url, e)
        body = ''
    return _classify_verified(
        code, body,
        validate=lambda parsed, raw, raw_bytes:
        _validate_chat_response(parsed, raw, raw_bytes, protocol),
        proof='generated text',
        surface=('/responses' if protocol == 'responses'
                 else '/v1/messages' if protocol == 'anthropic'
                 else '/chat/completions'),
        secret_values=(api_key,))


def _redact_probe_text(body, secret_values=()):
    return str(_rust_bridge.call('prov_redact_probe_text', {
        'body': str(body or ''),
        'secret_values': [str(s or '') for s in (secret_values or ())],
    }))


def _classify_status(code: int, body: str):
    """Map an HTTP status (+body excerpt) to a (verdict, detail) pair."""
    redacted = _redact_probe_text(body)
    status, detail = _rust_bridge.call('prov_classify_status', {
        'code': int(code),
        'body': redacted,
        'route_missing': bool(_is_route_missing_error(redacted)),
    })
    return str(status), str(detail)


def _json_or_none(body: str):
    try:
        return json.loads(body)
    except (json.JSONDecodeError, TypeError, ValueError) as exc:
        logger.debug('[CellProbe] response is not JSON: %s', exc)
        return None


def _chat_json_text(parsed, protocol: str) -> str:
    """Extract generated text from OpenAI, Anthropic, or Responses JSON."""
    return str(_rust_bridge.call('prov_chat_json_text', {
        'parsed': parsed,
        'protocol': str(protocol or 'openai'),
    }, strict=False))


def _sse_generated_text(raw: str) -> str:
    """Extract a text delta from a Responses/Anthropic SSE transcript."""
    return str(_rust_bridge.call('prov_sse_generated_text', {'raw': str(raw or '')}))


def _validate_chat_response(parsed, raw, _raw_bytes, protocol):
    return _rust_bridge.call('prov_validate_chat_response', {
        'parsed': parsed,
        'raw': str(raw or ''),
        'protocol': str(protocol or 'openai'),
    }, strict=False)


def _classify_verified(code, body, *, validate, proof, surface,
                       raw_bytes=None, parsed=_UNSET, secret_values=()):
    """Require both a successful HTTP envelope and semantic output proof."""
    body = _redact_probe_text(body, secret_values)
    status, detail = _classify_status(code, body)
    if status != 'ok':
        return status, detail
    if parsed is _UNSET:
        parsed = _json_or_none(body)
    reason = validate(parsed, body, raw_bytes)
    if reason:
        return 'invalid_response', (
            'HTTP %d via %s — invalid response (%s) %.120s'
            % (code, surface, reason, body))
    return 'ok', 'HTTP %d · verified %s via %s' % (code, proof, surface)


def _post_and_classify(url, headers, timeout, *, json_body=None, files=None,
                       data=None, validate=None, surface='', proof='output',
                       secret_values=()):
    """POST one modality probe and classify the answer.

    Shared tail for every non-chat probe: same transport error handling and
    status→verdict ladder as :func:`probe_one_cell`, plus an optional
    ``validate(parsed_json, raw_body, raw_bytes)`` hook that inspects a 2xx
    response's shape (None = verified). A 2xx whose shape fails validation is
    ``invalid_response``: the endpoint answered, but not in a dialect the app
    can consume.
    ``surface`` names the endpoint in the ok detail (e.g. '/embeddings').
    """
    from lib.http_transport.client import http_post

    try:
        resp = http_post(url, json=json_body, files=files, data=data,
                         headers=headers, timeout=timeout)
    except Exception as e:
        return _probe_transport_failure(e)
    code = resp.status_code
    try:
        body = resp.text[:65536]
    except (UnicodeDecodeError, ValueError, OSError) as e:
        logger.debug('[CellProbe] %s: could not read response body: %s',
                     surface or url, e)
        body = ''
    raw_bytes = getattr(resp, 'content', None)
    if not isinstance(raw_bytes, bytes):
        raw_bytes = None
    try:
        parsed = resp.json()
    except (AttributeError, json.JSONDecodeError, TypeError, ValueError) as exc:
        logger.debug('[CellProbe] response.json unavailable; parsing body: %s', exc)
        parsed = _json_or_none(body)
    return _classify_verified(
        code, body, validate=validate or (lambda parsed, raw, raw_b: None),
        proof=proof, surface=surface or url, raw_bytes=raw_bytes,
        parsed=parsed, secret_values=secret_values)


# ── Non-chat modality probes ──────────────────────────────────────────

_SILENCE_WAV: bytes | None = None


def _silence_wav_bytes(duration_s: float = 0.3, rate: int = 16000) -> bytes:
    """A minimal valid PCM WAV of digital silence (16-bit mono)."""
    global _SILENCE_WAV
    if duration_s == 0.3 and rate == 16000 and _SILENCE_WAV is not None:
        return _SILENCE_WAV
    data = base64.b64decode(_rust_bridge.call('prov_silence_wav_b64', {
        'duration_s': float(duration_s),
        'rate': int(rate),
    }))
    if duration_s == 0.3 and rate == 16000:
        _SILENCE_WAV = data
    return data


def _auth_headers(api_key, extra_headers):
    headers = {'Authorization': 'Bearer %s' % api_key} if api_key else {}
    if extra_headers:
        headers.update(extra_headers)
    return headers


def _validate_modality(kind: str, parsed, raw, raw_bytes):
    return _rust_bridge.call('prov_validate_modality', {
        'kind': kind,
        'parsed': parsed,
        'raw': str(raw or ''),
        'raw_bytes_b64': (base64.b64encode(raw_bytes).decode('ascii')
                          if isinstance(raw_bytes, (bytes, bytearray)) else None),
    }, strict=False)


def _validate_embedding(parsed, raw, raw_bytes):
    return _validate_modality('embedding', parsed, raw, raw_bytes)


def _validate_transcription(parsed, raw, raw_bytes):
    return _validate_modality('transcription', parsed, raw, raw_bytes)


def _validate_images_api(parsed, raw, raw_bytes):
    return _validate_modality('images_api', parsed, raw, raw_bytes)


def _validate_image_chat(parsed, raw, raw_bytes):
    return _validate_modality('image_chat', parsed, raw, raw_bytes)


def probe_embedding_cell(base_url, api_key, model_id, extra_headers, timeout,
                         protocol='openai'):
    """Probe an embedding model via ``POST /embeddings`` (one short input).

    Same (base_url, api_key, model_id, extra_headers, timeout, protocol)
    signature as :func:`probe_one_cell` so ``probe_cell_multi`` can drive it;
    ``protocol`` is accepted and ignored (embeddings are OpenAI-shaped here).
    """
    url = base_url.rstrip('/') + '/embeddings'
    return _post_and_classify(
        url, _auth_headers(api_key, extra_headers), timeout,
        json_body={'model': model_id, 'input': 'ping'},
        validate=_validate_embedding, surface='/embeddings',
        proof='embedding vector', secret_values=(api_key,))


def probe_transcription_cell(base_url, api_key, model_id, extra_headers,
                             timeout, protocol='openai'):
    """Probe an ASR model via multipart ``POST /audio/transcriptions``
    carrying a 0.3s silence WAV (no real speech leaves the box)."""
    url = base_url.rstrip('/') + '/audio/transcriptions'
    files = {'file': ('probe.wav', io.BytesIO(_silence_wav_bytes()), 'audio/wav')}
    data = {'model': model_id, 'response_format': 'json'}
    return _post_and_classify(
        url, _auth_headers(api_key, extra_headers), timeout,
        files=files, data=data,
        validate=_validate_transcription, surface='/audio/transcriptions',
        proof='transcript payload', secret_values=(api_key,))


def probe_image_cell(base_url, api_key, model_id, extra_headers, timeout,
                     protocol='openai'):
    """Probe an image_gen model by generating one tiny image — the only
    definitive test, and it bills ~1 generation.

    Surface mirrors the app's own image path (:func:`lib.image_gen._slots`):
    ``openai_image`` slots POST ``/images/generations``; everything else
    POSTs ``/chat/completions`` with ``modalities: ['TEXT','IMAGE']``
    (gemini-style). Image models rejected by a plain chat probe (the
    'bound must be positive' incident) answer here because the gateway
    routes modalities-carrying requests to the image binding.
    """
    headers = _auth_headers(api_key, extra_headers)
    if protocol == 'openai_image':
        url = base_url.rstrip('/') + '/images/generations'
        payload = {'model': model_id,
                   'prompt': 'a single small red dot on a white background',
                   'n': 1}
        return _post_and_classify(url, headers, timeout, json_body=payload,
                                  validate=_validate_images_api,
                                  surface='/images/generations',
                                  proof='image payload',
                                  secret_values=(api_key,))
    url = base_url.rstrip('/') + '/chat/completions'
    payload = {
        'model': model_id,
        'messages': [{'role': 'user', 'content': [
            {'type': 'text', 'text': 'Draw a single small red dot.'}]}],
        'modalities': ['TEXT', 'IMAGE'],
        'stream': False,
    }
    return _post_and_classify(url, headers, timeout, json_body=payload,
                              validate=_validate_image_chat,
                              surface='image chat', proof='image payload',
                              secret_values=(api_key,))


def _validate_tts(_parsed, raw, raw_bytes):
    return _validate_modality('tts', _parsed, raw, raw_bytes)


def probe_tts_cell(base_url, api_key, model_id, extra_headers, timeout,
                   protocol='openai'):
    """Probe a TTS model via ``POST /audio/speech`` (one word of input)."""
    from lib.tts import default_voice
    url = base_url.rstrip('/') + '/audio/speech'
    payload = {'model': model_id, 'input': 'ping',
               'voice': default_voice(), 'response_format': 'wav'}
    return _post_and_classify(
        url, _auth_headers(api_key, extra_headers), timeout,
        json_body=payload, validate=_validate_tts, surface='/audio/speech',
        proof='audio bytes', secret_values=(api_key,))


def nonchat_probe_fn(caps):
    """Return the modality probe function for a non-chat caps list."""
    if not caps:
        return None
    surface = _rust_bridge.call('prov_nonchat_surface', {'caps': list(caps)}, strict=False)
    return {
        'image': probe_image_cell,
        'transcription': probe_transcription_cell,
        'tts': probe_tts_cell,
        'embedding': probe_embedding_cell,
    }.get(surface)


# probe_fn → probe_surface stamp. Every cell records WHICH surface produced
# its verdict so the frontend can tell a FRESH modality verdict (e.g. an
# image-surface not_found — meaningful, must reach the user) from a STALE
# chat-probe false positive on a non-chat model (must heal on ingest).
# Cells without the stamp (pre-stamp snapshots) or stamped 'chat' are the
# stale kind; 'none' marks a skipped (unprobed) cell.
_PROBE_SURFACE_NAMES = {
    probe_image_cell: 'image',
    probe_transcription_cell: 'transcription',
    probe_tts_cell: 'tts',
    probe_embedding_cell: 'embedding',
}


# Verdicts that warrant a retry (could be a transient blip), versus ones
# that are definitive on the first attempt (no point re-asking).
_PROBE_TRANSIENT = {'rate_limited', 'unavailable', 'error'}
_PROBE_DEFINITIVE = {
    'unauthorized', 'not_found', 'bad_request', 'invalid_response',
}


def probe_cell_multi(base_url, api_key, model_id, extra_headers, timeout,
                     attempts=3, retry_delay=0.8, protocol='openai',
                     probe_fn=None, oauth='', adapter=None,
                     owner_user_id: int | None = None, cancelled=None):
    """Probe a cell up to ``attempts`` times to filter out FALSE 429s.

    ``probe_fn`` defaults to :func:`probe_one_cell` (chat surface); the
    modality probes share its signature so the same multi-attempt policy
    drives them unchanged. ``oauth`` is forwarded to the chat surface only —
    modality probes keep the 6-arg signature.
    """
    attempts = max(1, int(attempts))
    fn = probe_fn or probe_one_cell
    last_status, last_detail = 'error', ''
    for i in range(attempts):
        if cancelled is not None and cancelled():
            raise RuntimeError('provider probe cancelled before dispatch')
        # Call through the module global so tests can patch probe_one_cell.
        if probe_fn is None:
            status, detail = fn(base_url, api_key, model_id, extra_headers,
                                timeout, protocol, oauth=oauth,
                                **({'adapter': adapter} if adapter else {}),
                                **({'owner_user_id': owner_user_id}
                                   if owner_user_id is not None else {}))
        else:
            status, detail = fn(base_url, api_key, model_id, extra_headers,
                                timeout, protocol)
        if status == 'ok':
            note = '' if i == 0 else ' (ok on attempt %d/%d)' % (i + 1, attempts)
            return 'ok', detail + note
        # A session verdict is final — retrying can't conjure a login.
        if status in _PROBE_DEFINITIVE or status in ('not_logged_in', SKIPPED):
            return status, detail
        last_status, last_detail = status, detail
        if i < attempts - 1:
            _time.sleep(retry_delay)
    suffix = ' (%d/%d attempts failed)' % (attempts, attempts) if attempts > 1 else ''
    return last_status, '%.120s%s' % (last_detail, suffix)


# ══════════════════════════════════════════════════════
#  Background task state
# ══════════════════════════════════════════════════════
_PROBE_BUDGET = resolve_provider_probe_budget()
CELL_PROBE_TASKS: OrderedDict[str, dict] = OrderedDict()
CELL_PROBE_LOCK = threading.Lock()
_CELL_PROBE_LANE = OwnerFairWorkLane(
    max_workers=_PROBE_BUDGET.task_workers,
    queue_capacity=_PROBE_BUDGET.queue_capacity,
    idle_seconds=_PROBE_BUDGET.idle_seconds,
    thread_name_prefix='provider-probe',
    metric_pool='provider-probe',
)
_PROBE_DISABLE_STATUSES = {
    'rate_limited', 'unauthorized', 'not_found', 'unavailable',
    'bad_request', 'invalid_response', 'error',
}


def _recommend_disable(status, detail) -> bool:
    return bool(_rust_bridge.call('prov_recommend_disable', {
        'status': str(status or ''),
        'detail': str(detail or ''),
    }))


def provider_probe_runtime_snapshot() -> dict[str, int | float | bool]:
    """Expose identity-free lane/resource evidence for diagnostics and tests."""
    snapshot = _CELL_PROBE_LANE.snapshot()
    snapshot.update({
        'cellWorkersPerTask': _PROBE_BUDGET.cell_workers_per_task,
        'totalCellWorkers': _PROBE_BUDGET.total_cell_workers,
        'terminalFallbackCapacity': 0,
    })
    return snapshot


def _retire_registered_probe_task(task: dict, *, persisted: bool) -> None:
    """Drop durable terminal work; retain every unsaved secret-free outcome."""
    provider_id = str(task.get('provider_id') or '')
    with CELL_PROBE_LOCK:
        if CELL_PROBE_TASKS.get(provider_id) is not task:
            return
        if persisted:
            CELL_PROBE_TASKS.pop(provider_id, None)
            return
        CELL_PROBE_TASKS[provider_id] = public_probe_snapshot(task)
        CELL_PROBE_TASKS.move_to_end(provider_id)


def _settle_registered_runner_exit(
    task: dict,
    error: BaseException | None,
) -> None:
    """Make an injected/crashed runner terminal when it did not settle itself."""
    provider_id = str(task.get('provider_id') or '')
    with CELL_PROBE_LOCK:
        if CELL_PROBE_TASKS.get(provider_id) is not task:
            return
        if task.get('status') == 'running':
            failure = error or RuntimeError(
                'provider probe runner exited without terminal state')
            task['status'] = 'error'
            task['error'] = from_exception(
                failure,
                context='provider-cell-probe',
                source='provider-probe',
            )
            task['finished_at'] = _time.time()
    persisted = persist_probe_task(task)
    _retire_registered_probe_task(task, persisted=persisted)


def _scrub_probe_work_owner(task: dict, work: list) -> None:
    """Release credentials even if an idle lane worker retains its closure."""
    work.clear()
    with CELL_PROBE_LOCK:
        for key in tuple(task):
            if isinstance(key, str) and key.startswith('_'):
                task.pop(key, None)

_PROOF_BY_SURFACE = {
    'chat': 'generated_text',
    'image': 'image_payload',
    'transcription': 'transcript_payload',
    'tts': 'audio_bytes',
    'embedding': 'embedding_vector',
}


def _http_status_from_detail(detail) -> int | None:
    return _rust_bridge.call('prov_http_status_from_detail', {'detail': str(detail or '')})


def normalize_probe_snapshot(snapshot: dict) -> dict:
    """Upgrade old probe snapshots to the strict v2 public contract."""
    if not isinstance(snapshot, dict):
        return snapshot
    return dict(_rust_bridge.call('prov_normalize_probe_snapshot', {'snapshot': snapshot}, strict=False))


def align_probe_snapshot(snapshot: dict, credential_ids) -> dict:
    """Re-key persisted probe evidence to the CURRENT credential columns."""
    if not isinstance(snapshot, dict):
        return snapshot
    return dict(_rust_bridge.call('prov_align_probe_snapshot', {
        'snapshot': snapshot,
        'credential_ids': [str(v) for v in (credential_ids or ())],
    }, strict=False))


def build_probe_work(
    provider: dict,
    models: list,
    api_keys: list,
    *,
    maximum_cells: int | None = None,
    request_contexts: dict | None = None,
    credential_contexts: list | None = None,
) -> list:
    """Build the probe work list: one item per (key × wire id) SLOT —
    exactly the pairs the dispatcher can route.

    Each item is ``(key_idx, api_key, root_id, wire_id, caps, base_url,
    protocol[, request_context])``. V2 plans supply explicit per-wire Connection
    and per-column credential contexts: endpoint, protocol, headers, adapter,
    and OAuth mode then come from those records without face guessing. The
    optional eighth field stays private and never enters a public snapshot.
    The planner owns eligibility: automatic plans omit disabled Connections;
    explicit manual plans include them on their own saved endpoint.

    ``root_id`` is the LOGICAL model id (row grouping +
    recommend-disable attribution); ``wire_id`` is what actually goes on
    the wire for THAT key, resolved per key through the dispatcher's own
    contract (:func:`lib.llm_dispatch.model_entry.resolve_request_ids`)
    — never re-derived here, so the probe can never test a different id
    set than the dispatcher sends:

      * an explicit ``request_ids`` pool wins (a ``key_access`` cell
        REPLACES the pool for its key), so the logical ``model_id`` of an
        explicit-pool entry — a preset-facing identity no real request
        carries — is never probed;
      * ``disabled_ids`` is popped before resolving: a disabled id still
        routes the moment the user re-enables it, so it keeps its verdict
        (the matrix shows the pip on its toggleable row).

    Without explicit contexts, URL and protocol are resolved PER MODEL via
    :func:`lib.llm_dispatch.provider_face.resolve_face`, because one account
    can expose several wire faces — probing a Claude cell on the OpenAI face
    of a dual-face gateway returns a false ``not_found`` and the matrix then
    recommends disabling a model that works.

    THE SEAM: the route and the tests both call this, so a regression in the
    resolution is visible to a test rather than hiding behind a re-implemented
    copy of the loop.

    ``maximum_cells`` is an optional explicit helper slice. Production manual
    and daily probes request the complete matrix without a count sentinel.

    A REFUSED entry (Claude with no anthropic face on a dual-face gateway)
    still gets probed on the provider default: the matrix reports
    reachability, and the refusal itself is surfaced by the dispatcher.
    """
    from lib.llm_dispatch.model_entry import resolve_request_ids
    from lib.llm_dispatch.provider_face import resolve_face

    base_url = provider.get('base_url') or ''
    protocol = (provider.get('protocol') or 'openai') or 'openai'
    provider_profile = dict(provider.get('inference_profile') or {})
    if maximum_cells is not None:
        maximum_cells = int(maximum_cells)
        if maximum_cells <= 0:
            raise ValueError('maximum_cells must be positive')

    work = []
    for key_idx, api_key in enumerate(api_keys or []):
        if credential_contexts:
            credential = credential_contexts[key_idx]
            if not credential.get('enabled', True):
                continue
        for m in (models or []):
            root = (m.get('model_id') or '').strip()
            if not root:
                continue
            caps = m.get('capabilities') or []
            provider_headers = dict(provider.get('extra_headers') or {})
            cell = (m.get('key_access') or {}).get(str(key_idx))
            probe_cell = dict(cell) if isinstance(cell, dict) else None
            if probe_cell:
                probe_cell.pop('disabled_ids', None)
            for mid in resolve_request_ids(m, probe_cell):
                # Per-WIRE face: one logical model may need a different face
                # per spelling (a gateway can expose a deployment only
                # through a specific provider selector).
                face = resolve_face(provider, m, wire_id=mid)
                cell_url = (face.base_url if (face.ok and face.base_url)
                            else base_url)
                cell_proto = ((face.protocol if face.ok else protocol)
                              or 'openai')
                face_headers = dict(face.extra_headers or {}) if face.ok else {}
                if request_contexts is None:
                    context = None
                    if face_headers or provider_profile:
                        # Only a face that actually requires a selector
                        # carries one — sending it on another face is
                        # rejected upstream. The provider profile carries
                        # carriers every face inherits.
                        context = {'extra_headers': {**provider_headers,
                                                     **face_headers}}
                        if provider_profile:
                            context['inference_profile'] = provider_profile
                    if context is not None:
                        work.append((key_idx, api_key, root, mid, caps,
                                     cell_url, cell_proto, context))
                    else:
                        work.append((key_idx, api_key, root, mid, caps,
                                     cell_url, cell_proto))
                else:
                    connection = request_contexts.get(mid)
                    if connection is None:
                        # An excluded wire must not fall back to a different
                        # Connection's endpoint (e.g. automatic disabled skips).
                        continue
                    credential = credential_contexts[key_idx]
                    context = {
                        'extra_headers': {**connection['extra_headers'],
                                          **credential['extra_headers']},
                        'inference_profile': dict(
                            connection.get('inference_profile') or {}),
                        'oauth': credential['oauth'],
                        'adapter': connection['adapter'],
                    }
                    work.append((key_idx, api_key, root, mid, caps,
                                 connection['base_url'], connection['protocol'],
                                 context))
                if (maximum_cells is not None
                        and len(work) >= maximum_cells):
                    return work
    return work


def probe_cache_path(provider_id: str) -> str:
    """Disk path for a provider's persisted probe snapshot."""
    safe = str(_rust_bridge.call('prov_probe_cache_hash', {'provider_id': str(provider_id or '')}))
    return _config_path('probe_cache', '%s.json' % safe)


def probe_cell_key(key_idx, model_id) -> str:
    return '%s::%s' % (key_idx, model_id)


def persist_probe_task(task: dict) -> bool:
    """Atomically write a public (key-free) snapshot; report durability."""
    try:
        path = probe_cache_path(task['provider_id'])
        with locked_path(path):
            write_json_atomic(path, public_probe_snapshot(task), fsync=False)
        return True
    except Exception as e:
        logger.warning('[CellProbe] persist failed for %s: %s',
                       task.get('provider_id'), e)
        return False


def probe_dispatch_cancelled(task):
    """Check local withdrawal without storage I/O under the probe lock."""
    cancelled = task.get('_dispatch_cancelled')
    return bool(task.get('_abort') or (cancelled is not None and cancelled()))


def submit_provider_probe_task(
    task: dict,
    work: list,
    timeout: int,
    *,
    runner=None,
):
    """Start one provider task through the publication fence without a race window.

    The worker waits behind a tiny publication gate until the initial durable
    snapshot exists.  This prevents a fast probe from persisting ``done`` and
    then being overwritten by a late ``running`` snapshot in the route.
    """
    provider_id = str(task.get('provider_id') or '')
    if not provider_id:
        raise ValueError('provider_id must be non-empty')
    run = runner or run_cell_probe_task
    owned_work = list(work)
    publication_gate = threading.Event()
    task['_cell_workers'] = _PROBE_BUDGET.cell_workers_per_task

    def execute():
        publication_gate.wait()
        try:
            result = run(task, owned_work, timeout)
        except BaseException as error:
            _settle_registered_runner_exit(task, error)
            raise
        else:
            _settle_registered_runner_exit(task, None)
            return result
        finally:
            _scrub_probe_work_owner(task, owned_work)

    if probe_dispatch_cancelled(task):
        raise TimeoutError('provider probe cancelled before submission')
    future = _CELL_PROBE_LANE.submit_task(
        f'provider-probe:{provider_id}:{id(task)}',
        # TODO(enterprise): include the authenticated owner when the legacy
        # global provider configuration becomes an owner-scoped repository.
        provider_id,
        execute,
    )
    try:
        persist_probe_task(task)
    finally:
        publication_gate.set()
    return future


def _recount_summary(task: dict):
    """Recompute task['summary'] over ALL current cells."""
    task['summary'] = dict(_rust_bridge.call('prov_recount_summary', {'cells': task['cells']}, strict=False))


def _credential_id_at(task: dict, key_idx: int) -> str:
    """The credential measured in one column, or '' when unknown."""
    credential_ids = task.get('credential_ids') or ()
    return (str(credential_ids[key_idx])
            if isinstance(key_idx, int) and 0 <= key_idx < len(credential_ids)
            else '')


def public_probe_snapshot(task: dict) -> dict:
    """The serialisable, secret-free view of a probe task (for poll + disk)."""
    return normalize_probe_snapshot({
        'probe_schema_version': PROBE_SCHEMA_VERSION,
        'provider_id': task['provider_id'],
        # Ordered credential column identities. Cell keys use positional
        # indices for compactness, so the snapshot must carry the identity of
        # each column: a deleted/reordered credential otherwise shifts every
        # later index onto a different key and misattributes its evidence.
        'credential_ids': [str(value) for value in (task.get('credential_ids') or ())],
        'status': task['status'],
        'started_at': task['started_at'],
        'finished_at': task['finished_at'],
        'total': task['total'],
        'done_count': task['done_count'],
        'attempts': task.get('attempts', 1),
        'cells': task['cells'],
        'summary': task['summary'],
        'error': task['error'],
    })


def run_cell_probe_task(task: dict, work: list, timeout: int, *, on_complete=None):
    """Background worker: fan out cell probes, updating + persisting progress."""
    provider_id = task['provider_id']
    base_url = task['_base_url']
    extra_headers = task['_extra_headers']
    protocol = task.get('_protocol', 'openai')
    oauth = task.get('_oauth', '')
    owner_user_id = task.get('_owner_user_id')
    adapter = task.get('_adapter') or {}
    attempts = task.get('attempts', 3)
    if task['cells']:
        _recount_summary(task)
    logger.info('[CellProbe] Started background probe for %s — %d cell(s) this run, '
                '%d seeded, up to %d attempt(s) each (protocol=%s)', provider_id,
                len(work), len(task['cells']), attempts, protocol)

    def _run(item):
        if probe_dispatch_cancelled(task):
            raise RuntimeError('provider probe cancelled before dispatch')
        key_idx, api_key, root, mid = item[0], item[1], item[2], item[3]
        caps = item[4] if len(item) > 4 else None
        # Per-cell wire face (account/face separation). A work tuple may carry
        # its own (base_url, protocol) because ONE account can expose several
        # wire faces — e.g. the Meituan gateway serves Claude over
        # /v1/anthropic and everything else over /v1/openai/native with the
        # same keys. Probing a cell on the wrong face returns a false
        # 'not_found'. Older 5-tuples fall back to the task-level values.
        cell_base_url = item[5] if len(item) > 5 and item[5] else base_url
        cell_protocol = item[6] if len(item) > 6 and item[6] else protocol
        context = item[7] if len(item) > 7 else {}
        cell_headers = dict(context.get('extra_headers', extra_headers) or {})
        cell_oauth = context.get('oauth', oauth)
        cell_adapter = context.get('adapter', adapter)
        # A gateway that requires a session header rejects diagnostics too.
        # Probes mint a fresh one-request session; an explicitly configured
        # header of the same name still wins.
        from lib.llm.cache_affinity import probe_affinity_headers
        cell_headers = {
            **probe_affinity_headers(context.get('inference_profile'),
                                     protocol=cell_protocol, oauth=cell_oauth),
            **cell_headers,
        }
        cell_attempts = attempts
        cell_timeout = timeout
        probe_fn = None
        surface = 'chat'
        if caps and not _is_chat_model(caps):
            probe_fn = nonchat_probe_fn(caps)
            if probe_fn is None:
                return {
                    'key_idx': key_idx,
                    'credential_id': _credential_id_at(task, key_idx),
                    'model_id': mid,
                    'root_model_id': root,
                    'status': SKIPPED,
                    'detail': 'non-chat model (%s) — no probe surface implemented'
                              % ','.join(caps),
                    'recommend_disable': False,
                    'probe_surface': 'none',
                    'http_status': None,
                    'proof': None,
                }
            surface = _PROBE_SURFACE_NAMES[probe_fn]
            if 'image_gen' in caps:
                # One real image is generated per attempt — a billed call, so
                # don't multiply it for transient-filtering; generation also
                # routinely outlives the chat-probe timeout.
                cell_attempts = 1
                cell_timeout = max(timeout, _IMAGE_PROBE_MIN_TIMEOUT)
        # Multi-attempt so a FALSE 429 / transient 5xx doesn't wrongly flag a
        # reachable cell. A single ok on any attempt wins.
        status, detail = probe_cell_multi(cell_base_url, api_key, mid,
                                          cell_headers,
                                          cell_timeout, attempts=cell_attempts,
                                          protocol=cell_protocol, probe_fn=probe_fn,
                                          oauth=cell_oauth, cancelled=lambda: probe_dispatch_cancelled(task),
                                          **({'adapter': cell_adapter} if cell_adapter else {}),
                                          **({'owner_user_id': owner_user_id}
                                             if owner_user_id is not None else {}))
        http_status = _http_status_from_detail(detail)
        return {
            'key_idx': key_idx,
            'credential_id': _credential_id_at(task, key_idx),
            'model_id': mid,
            'root_model_id': root,
            'status': status,
            'detail': detail,
            'recommend_disable': _recommend_disable(status, detail),
            'probe_surface': surface,
            'http_status': http_status,
            'proof': (_PROOF_BY_SURFACE.get(surface)
                      if status == 'ok' else None),
        }

    last_persist = 0.0
    try:
        if not work:
            raise ValueError('provider probe work must not be empty')
        try:
            configured_workers = int(task.get('_cell_workers') or 0)
        except (TypeError, ValueError, OverflowError):
            configured_workers = 0
        idle_workers = max(1, configured_workers or _PROBE_BUDGET.cell_workers_per_task)
        with RecoverableAgentExecutor(
                max_workers=idle_workers, queue_capacity=0,
                max_abandoned_workers=1, thread_name_prefix='cell-probe',
                metric_pool='provider-probe-cells') as pool:
            futures = [pool.submit(_run, it) for it in work]
            for fut in as_completed(futures):
                if task.get('_abort'):
                    logger.info('[CellProbe] %s aborted', provider_id)
                    break
                try:
                    cell = fut.result()
                except Exception as e:
                    logger.error('[CellProbe] cell task raised: %s', e, exc_info=True)
                    continue
                with CELL_PROBE_LOCK:
                    task['cells'][probe_cell_key(cell['key_idx'], cell['model_id'])] = cell
                    # Progress counts only THIS RUN's completions — cells
                    # seeded from the disk snapshot (scoped probe) are already
                    # done and must not inflate done/total.
                    task['done_count'] = task.get('done_count', 0) + 1
                    _recount_summary(task)
                # Throttle disk writes: at most every ~1.5s during the run.
                now = _time.monotonic()
                if now - last_persist > 1.5:
                    last_persist = now
                    persist_probe_task(task)
        if task.get('_abort'):
            raise RuntimeError('provider probe cancelled before completion')
        if task.get('done_count') != task.get('total'):
            raise RuntimeError('provider probe incomplete after worker failure')
        if on_complete is not None:
            on_complete(task)
        with CELL_PROBE_LOCK:
            task['status'] = 'done'
            task['finished_at'] = _time.time()
        logger.info('[CellProbe] %s done: %d cells, %d flagged',
                    provider_id, task['done_count'], task['summary']['disable'])
    except Exception as e:
        logger.error('[CellProbe] background worker crashed for %s: %s',
                     provider_id, e, exc_info=True)
        with CELL_PROBE_LOCK:
            task['status'] = 'error'
            task['error'] = from_exception(
                e, context='provider-cell-probe', source='provider-probe')
            task['finished_at'] = _time.time()
    persisted = persist_probe_task(task)
    _retire_registered_probe_task(task, persisted=persisted)


__all__ = [
    'probe_one_cell', 'probe_cell_multi', 'run_cell_probe_task',
    'probe_embedding_cell', 'probe_transcription_cell', 'probe_image_cell',
    'probe_tts_cell', 'nonchat_probe_fn',
    'probe_cache_path', 'probe_cell_key', 'persist_probe_task',
    'submit_provider_probe_task',
    'provider_probe_runtime_snapshot',
    'build_probe_work',
    'public_probe_snapshot', 'normalize_probe_snapshot',
    'align_probe_snapshot',
    'CELL_PROBE_TASKS', 'CELL_PROBE_LOCK', 'SKIPPED',
    'PROBE_SCHEMA_VERSION',
]
