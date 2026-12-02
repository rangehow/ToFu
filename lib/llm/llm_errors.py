"""lib/llm/llm_errors.py — LLM API exception classes and HTTP error classification (Rust-backed)."""

import base64
import time

from lib.llm._rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)


# ══════════════════════════════════════════════════════════
#  Exception classes
# ══════════════════════════════════════════════════════════

class RetryableAPIError(Exception):
    """A transient provider failure that is worth retrying on the same key."""
    def __init__(self, msg='', status_code=0):
        super().__init__(msg)
        self.status_code = status_code


class ProviderStreamError(Exception):
    """A valid provider error event whose retry/status meaning is unknown."""


class RateLimitError(Exception):
    """HTTP 429 — should NOT retry on the same key; bubble up to dispatch layer to switch keys."""
    def __init__(self, msg='', *, is_quota=False, is_gateway=False, reason='',
                 status_code=0, is_shared_contention=False, is_saturation=False,
                 is_subscription_quota=False, retry_after_s=None,
                 is_credential_delivery_anomaly=False):
        super().__init__(msg)
        self.is_quota = bool(is_quota)
        self.is_saturation = bool(is_saturation)
        if not is_subscription_quota and msg and is_subscription_quota_error(str(msg)):
            is_subscription_quota = True
        if is_subscription_quota and retry_after_s is None:
            retry_after_s = parse_subscription_retry_after(str(msg))
        self.is_subscription_quota = bool(is_subscription_quota)
        self.retry_after_s = (float(retry_after_s)
                              if retry_after_s is not None else None)
        self.is_gateway = bool(is_gateway)
        self.is_credential_delivery_anomaly = bool(is_credential_delivery_anomaly)
        self.is_shared_contention = bool(is_shared_contention)
        self.reason = (reason or (str(msg) if msg else ''))[:200]
        self.status_code = int(status_code or 0)
        self.provider_rate_signals = None


def attach_provider_rate_signals(error, headers):
    """Carry a refused response's request-limit headers on its RateLimitError."""
    if isinstance(error, RateLimitError):
        from lib.http_transport.provider_pacing import response_rate_signals
        error.provider_rate_signals = response_rate_signals(headers)
    return error


class PermissionError_(Exception):
    """HTTP 401/403 — should NOT retry on the same key; bubble up to dispatch layer."""
    def __init__(self, msg='', status_code=0):
        super().__init__(msg)
        self.status_code = int(status_code or 0)

    @property
    def is_credential_error(self) -> bool:
        """Whether this rejection proves a credential problem across models."""
        return bool(_rust_call("error_is_credential", {
            "status_code": self.status_code,
            "message": str(self),
        }))


class ContentFilterError(Exception):
    """HTTP 450 — content policy violation. Should NOT fallback to another model."""


class ProviderInputPolicyError(ContentFilterError):
    """A provider explicitly flagged its assembled input as potentially disallowed."""
    def __init__(self, message: str, *, model: str, status_code: int = 400):
        super().__init__(message)
        self.model = str(model or '')
        self.status_code = status_code


class ModelRefusalError(ContentFilterError):
    """The model itself declined, as a verified finish or provider error."""
    def __init__(self, model: str, refusal: dict | None = None):
        self.model = str(model or '')
        details = refusal if isinstance(refusal, dict) else {}
        self.category = details.get('category') or None
        self.explanation = details.get('explanation') or None
        reason = (f'category: {self.category}' if self.category
                  else 'no category reported')
        message = f'{self.model or "The model"} declined the request ({reason})'
        if self.explanation:
            message = f'{message}: {self.explanation}'
        super().__init__(message)


class AbortedError(Exception):
    """User requested abort — stop all retries immediately."""
    def __init__(self, message, url=''):
        super().__init__(message)
        self.url = str(url or '')


class AdmissionRefused(AbortedError):
    """An authority check refused an effect before it ran."""


class ToolAdmissionRefused(AdmissionRefused):
    """An authority check refused a tool call before it ran."""
    def __init__(self, message, *, tool_name=''):
        super().__init__(message)
        self.tool_name = str(tool_name or '')


class ModelAdmissionRefused(AdmissionRefused):
    """An authority check refused a model request before any provider saw it."""


class SubscriptionLoginRequiredError(RuntimeError):
    """The selected subscription needs user sign-in before provider ingress."""


class SubscriptionCredentialUnavailableError(RuntimeError):
    """A bound subscription source cannot be read; expiry is not established."""
    def __init__(self, *, reason: str, credential_source: str, transient: bool):
        self.reason = reason
        self.credential_source = credential_source
        self.transient = transient
        super().__init__(f'Codex shared credential unavailable: {reason} '
                         f'(source={credential_source})')


class LocalRequestPreparationError(Exception):
    """A provider request failed before any network attempt was made."""
    def __init__(self, message: str, *, stage: str = 'request_prepare'):
        super().__init__(message)
        self.stage = str(stage or 'request_prepare')[:80]
        self.provider_reached = False


class ModelLimitError(Exception):
    """HTTP 400 indicating max_tokens exceeds model's limit — auto-learnable."""
    def __init__(self, message, model, detected_limit, requested_limit):
        super().__init__(message)
        self.model = model
        self.detected_limit = detected_limit
        self.requested_limit = requested_limit


class PromptTooLongError(Exception):
    """Provider context overflow or an explicitly marked local admission refusal."""
    LOCAL_REASONS = frozenset({
        'tool_schema_floor', 'summary_route_unavailable', 'prompt_budget_exceeded',
    })
    TOKEN_COUNT_FIELDS = (
        'tool_schema_tokens', 'prompt_budget_tokens', 'total_tokens',
        'context_window_tokens',
    )
    MAX_TOKEN_COUNT = 2**53 - 1

    def __init__(self, *args, origin=None, reason=None,
                 tool_schema_tokens=None, prompt_budget_tokens=None,
                 total_tokens=None, context_window_tokens=None):
        super().__init__(*args)
        self.origin = 'local' if origin == 'local' else None
        self.provider_reached = False if self.origin == 'local' else None
        self.reason = None
        if self.origin == 'local':
            self.reason = (reason if isinstance(reason, str) and reason in self.LOCAL_REASONS
                           else 'prompt_budget_exceeded')
        for name, value in zip(self.TOKEN_COUNT_FIELDS, (
                tool_schema_tokens, prompt_budget_tokens, total_tokens,
                context_window_tokens)):
            setattr(self, name, value if type(value) is int
                    and 0 <= value <= self.MAX_TOKEN_COUNT else None)


class ContextCompactionError(Exception):
    """The local final-admission compaction pipeline failed to converge."""
    def __init__(self, *args, reason=''):
        super().__init__(*args)
        self.reason = str(reason or '')[:64]


class InvalidImageError(Exception):
    """HTTP 400 indicating image content is invalid (too large, corrupt, etc.)."""


class StreamOnlyError(Exception):
    """HTTP 400 indicating the model only supports stream mode."""
    def __init__(self, message, model):
        super().__init__(message)
        self.model = model


class RequestScopedError(Exception):
    """HTTP 404/422 — request-scoped semantic rejection."""
    def __init__(self, msg='', *, status_code=0):
        super().__init__(msg)
        self.status_code = int(status_code or 0)


class InvalidEncryptedContentError(RequestScopedError):
    """Exact Responses state rejection, not provider/key availability."""

    code = 'invalid_encrypted_content'
    retryable = False
    failure_stage = 'provider_response'

    def __init__(self, *, param=None):
        self.param = (
            _rust_call("error_normalize_invalid_encrypted_param", {"param": param})
            if isinstance(param, str)
            else None
        )
        super().__init__(
            'Responses encrypted state rejected (invalid_encrypted_content); '
            'stopped without replay or changes to conversation history.',
            status_code=400,
        )


class ProviderToolCallFloodError(RequestScopedError):
    """Runaway repeated provider output; no retry, fallback or health penalty."""

    failure_stage = 'provider_response'

    def __init__(self, *, tool_name: str, count: int, limit: int):
        self.tool_name, self.count, self.limit = tool_name, count, limit
        super().__init__(
            f'Provider tool-call flood: {tool_name[:512]} appeared {count} '
            f'times with identical arguments in one response (limit {limit}). '
            'The response was stopped; remaining tool calls were not '
            'dispatched. Retry explicitly or select another provider.')


class RequestTransportError(RequestScopedError):
    """A transport failure with no evidence of credential/model failure."""

    def __init__(self, *, failure_stage, reason, base_url='',
                 timeout_seconds=None, request_bytes=None, cause_type=''):
        self.base_url = _rust_call(
            "error_sanitize_transport_base_url", {"base_url": base_url or ""}
        )
        self.failure_stage = failure_stage
        self.transport_reason = reason
        self.timeout_seconds = timeout_seconds
        self.request_bytes = request_bytes
        self.cause_type = cause_type
        self.error_kind = 'timeout' if reason == 'timeout' else 'network'
        labels = {'upload': 'Request upload', 'read': 'Response read',
                  'pool': 'Local connection pool wait', 'tls': 'TLS handshake',
                  'connection': 'Transport connection'}
        message = labels.get(failure_stage, 'Request transport')
        message += ' timed out' if reason == 'timeout' else ' failed'
        if timeout_seconds is not None:
            message += f' (timeout budget: {timeout_seconds:g}s)'
        if request_bytes is not None:
            message += f'; request body: {request_bytes} bytes'
        if self.base_url:
            message += f'; endpoint: {self.base_url}'
        if reason != 'timeout':
            message += f'; reason: {reason}'
        super().__init__(message)


class RequestUploadTimeoutError(RequestTransportError, RetryableAPIError):
    """The HTTP request did not finish writing after a connection existed."""
    def __init__(self, *, base_url='', timeout_seconds=None,
                 request_bytes=None, cause_type=''):
        super().__init__(failure_stage='upload', reason='timeout',
                         base_url=base_url, timeout_seconds=timeout_seconds,
                         request_bytes=request_bytes, cause_type=cause_type)


class ResponseReadTimeoutError(RequestTransportError, RetryableAPIError):
    """A read timeout retains the existing bounded same-slot retry behavior."""
    def __init__(self, *, base_url='', timeout_seconds=None, cause_type=''):
        super().__init__(failure_stage='read', reason='timeout',
                         base_url=base_url, timeout_seconds=timeout_seconds,
                         cause_type=cause_type)


class SubscriptionConnectionError(RequestTransportError, RetryableAPIError):
    """All selected subscription routes failed before sending the request."""
    def __init__(self, *, base_url=''):
        super().__init__(failure_stage='connect',
                         reason='subscription_routes_unavailable', base_url=base_url)


class BadRequestError(Exception):
    """HTTP 400 deterministic payload rejection (not any specific shape)."""


class ModelRouteMissingError(BadRequestError):
    """The gateway's own verdict that it has NO route for the model."""
    def __init__(self, message, model='', *, status_code=0):
        super().__init__(message)
        self.model = model
        self.status_code = int(status_code or 0)


class ModelRouteUnavailableError(RateLimitError):
    """Gateway 5xx proving that no enabled channel serves one wire model."""
    def __init__(self, message, *, model='', status_code=503, error_code='',
                 gateway_message=''):
        super().__init__(message, is_gateway=True, status_code=status_code,
                         reason=f'HTTP {status_code}: {str(message)[:180]}')
        self.model = str(model or '')
        self.error_code = str(error_code or '')
        self.gateway_message = str(gateway_message or message or '')[:160]


class UnsupportedRequestParameterError(BadRequestError):
    """HTTP 400 naming one optional request parameter the route rejects."""
    def __init__(self, message, *, param, error_code=''):
        super().__init__(message)
        self.param = param
        self.error_code = error_code


class ThinkingBlockBindingError(BadRequestError):
    """Anthropic rejected a replayed thinking block bound to another prefix."""


class MissingRequestHeaderError(BadRequestError):
    """HTTP 400 naming one request header the route requires."""
    def __init__(self, message, *, header, error_code=''):
        super().__init__(message)
        self.header = header
        self.error_code = error_code


REQUEST_REPAIR_ERRORS = (UnsupportedRequestParameterError,
                         ThinkingBlockBindingError,
                         MissingRequestHeaderError)


class EndpointUnreachableError(Exception):
    """The model endpoint could not be reached at the connect phase."""
    def __init__(self, message='', *, base_url=''):
        super().__init__(message)
        self.base_url = base_url or ''


# ══════════════════════════════════════════════════════════
#  Shared error constants & lazy retryable tuple
# ══════════════════════════════════════════════════════════

ROUTE_MISSING_MARKERS = (
    'model_not_found', 'no such model',
    'unsupported model', 'unsupported_model',
    'model not supported', 'invalid model name',
    '不支持的模型类型',
)
GATEWAY_PROTOCOL_UNSUPPORTED_MARKERS = (
    '不支持协议',
    'does not support protocol',
)

_RETRYABLE_STATUS_CODES = {500, 529}
_GATEWAY_THROTTLE_STATUS = {502, 503, 504}
_PERMISSION_STATUS_CODES = {401, 403}
_REQUEST_SCOPED_STATUS_CODES = {404, 422}

_PROVIDER_ERROR_STATUS = {
    'rate_limit_exceeded': 429, 'rate_limit_error': 429,
    'insufficient_quota': 429, 'usage_limit_reached': 429,
    'server_error': 500, 'api_error': 500, 'internal_error': 500,
    'overloaded': 529, 'overloaded_error': 529,
    'invalid_api_key': 401, 'authentication_error': 401,
    'permission_error': 403, 'permission_denied': 403,
    'not_found_error': 404,
    'invalid_request_error': 400, 'context_length_exceeded': 400,
    'invalid_encrypted_content': 400,
    'content_filter': 450, 'content_policy_violation': 450,
    'request_too_large': 413,
}

PROVIDER_RESPONSE_ERRORS = (
    ProviderStreamError, RateLimitError, PermissionError_, ContentFilterError,
    PromptTooLongError, ModelLimitError, RetryableAPIError, BadRequestError,
    RequestScopedError, InvalidImageError, StreamOnlyError,
)

_BASE_RETRYABLE = (
    BrokenPipeError,
    ConnectionResetError,
    RetryableAPIError,
)

_ERR_BODY_LIMIT = 4000
_MAX_SUBSCRIPTION_RESET_S = 366 * 86400

REPAIRABLE_PARAMETER_WIRE_NAMES = {
    'temperature': 'temperature',
    'top_p': 'top_p',
    'top_k': 'top_k',
    'presence_penalty': 'presence_penalty',
    'frequency_penalty': 'frequency_penalty',
    'stop': 'stop',
    'stop_sequences': 'stop',
    'seed': 'seed',
    'parallel_tool_calls': 'parallel_tool_calls',
    'logprobs': 'logprobs',
    'effort': 'reasoning_effort',
    'reasoning_effort': 'reasoning_effort',
    'thinking.display': 'thinking.display',
    'thinking.enabled.display': 'thinking.display',
    'thinking.adaptive.display': 'thinking.display',
}


def __getattr__(name: str):
    if name != '_RETRYABLE':
        raise AttributeError(f'module {__name__!r} has no attribute {name!r}')
    from requests.exceptions import ChunkedEncodingError, ConnectionError

    retryable = (ConnectionError, ChunkedEncodingError, *_BASE_RETRYABLE)
    globals()['_RETRYABLE'] = retryable
    return retryable


# ══════════════════════════════════════════════════════════
#  Rust-backed predicates, decoding, & classification
# ══════════════════════════════════════════════════════════

def repair_mojibake(text: str) -> str:
    """Reverse a latin-1-misdecoded-UTF-8 string back to its intended text."""
    if not text:
        return text
    return _rust_call("error_repair_mojibake", {"text": text})


def decode_error_body(resp) -> str:
    """Decode a non-200 HTTP response body for error reporting."""
    content = getattr(resp, 'content', b'') or b''
    if not content:
        return ''
    encoding = (getattr(resp, 'encoding', None) or '').lower().replace('_', '-')
    if encoding and encoding not in ('iso-8859-1', 'latin-1', 'latin1', 'ascii', 'utf-8'):
        try:
            return _project_error_body(repair_mojibake(content.decode(encoding)))
        except (LookupError, UnicodeDecodeError):
            pass
    try:
        return _rust_call("error_decode_body", {
            "raw_b64": base64.b64encode(content).decode("ascii"),
            "encoding": encoding or "utf-8",
        })
    except Exception:
        apparent = getattr(resp, 'apparent_encoding', None) or 'utf-8'
        try:
            return _project_error_body(repair_mojibake(content.decode(apparent, errors='replace')))
        except (LookupError, UnicodeDecodeError):
            return _project_error_body(repair_mojibake(content.decode('utf-8', errors='replace')))


def invalid_encrypted_content_error_object(error) -> bool:
    """True when a structured provider error dict is ``invalid_encrypted_content``."""
    if not isinstance(error, dict):
        return False
    return bool(_rust_call("error_invalid_encrypted_object", {"error": error}))


def _invalid_encrypted_content_error(text):
    res = _rust_call("error_parse_invalid_encrypted", {"text": str(text or "")})
    if res.get("matched"):
        return InvalidEncryptedContentError(param=res.get("param"))
    return None


def _project_error_body(text) -> str:
    if not text:
        return ''
    return _rust_call("error_project_body", {"text": str(text)})


def summarize_error_body(text: str) -> str:
    """Extract a clean human-readable message from a provider error string."""
    if not text:
        return ''
    return _rust_call("error_summarize_body", {"text": str(text)})


def _provider_error_projection(text):
    res = _rust_call("error_provider_projection", {"text": str(text or "")})
    return res.get("error_object"), res.get("summary", "")


def _is_provider_input_policy_error(error) -> bool:
    if not isinstance(error, dict):
        return False
    return bool(_rust_call("error_is_input_policy", {"error": error}))


def _is_plain_provider_input_policy_error(text: str) -> bool:
    return bool(_rust_call("error_is_plain_input_policy", {"text": str(text or "")}))


def provider_error_http_status(error) -> int | None:
    if not isinstance(error, dict):
        return None
    return _rust_call("error_provider_http_status", {"error": error})


def _unsupported_request_parameter(text):
    res = _rust_call("error_unsupported_parameter", {"text": str(text or "")})
    if not res:
        return None
    return res["param"], res["error_code"]


def _safe_generated_header_name(name) -> str:
    if not isinstance(name, str):
        return ''
    return _rust_call("error_safe_header_name", {"name": name})


def _missing_request_header(text):
    res = _rust_call("error_missing_header", {"text": str(text or "")})
    if not res:
        return None
    return res["header"], res["error_code"]


def _is_thinking_binding_mismatch(text) -> bool:
    return bool(_rust_call("error_is_thinking_binding_mismatch", {"text": str(text or "")}))


def _is_image_error(err_msg: str) -> bool:
    return bool(_rust_call("error_is_image", {"err_msg": str(err_msg or "")}))


def _is_prompt_too_long(err_msg: str) -> bool:
    return bool(_rust_call("error_is_prompt_too_long", {"err_msg": str(err_msg or "")}))


def _is_quota_exhausted(err_msg: str) -> bool:
    return bool(_rust_call("error_is_quota_exhausted", {"err_msg": str(err_msg or "")}))


def billing_action_required(err_msg: str) -> bool:
    return bool(_rust_call("error_billing_action_required", {"err_msg": str(err_msg or "")}))


def _natural_reset_seconds(err_msg: str) -> float | None:
    return _rust_call("error_natural_reset_seconds", {"err_msg": str(err_msg or "")})


def is_subscription_quota_error(err_msg: str) -> bool:
    return bool(_rust_call("error_is_subscription_quota", {"err_msg": str(err_msg or "")}))


def parse_subscription_retry_after(err_msg: str, *, now: float = None) -> float | None:
    now_val = time.time() if now is None else float(now)
    return _rust_call("error_parse_subscription_retry_after", {
        "err_msg": str(err_msg or ""),
        "now": now_val,
    })


def _is_shared_project_limit(err_msg: str) -> bool:
    return bool(_rust_call("error_is_shared_project_limit", {"err_msg": str(err_msg or "")}))


def _is_wrapped_overload(error_text: str) -> bool:
    return bool(_rust_call("error_is_wrapped_overload", {"error_text": str(error_text or "")}))


def _is_stream_only_error(error_text: str) -> bool:
    return bool(_rust_call("error_is_stream_only", {"error_text": str(error_text or "")}))


def _is_route_missing_error(err_msg: str) -> bool:
    return bool(_rust_call("error_is_route_missing", {"err_msg": str(err_msg or "")}))


def _route_unavailable_evidence(err_msg):
    res = _rust_call("error_route_unavailable_evidence", {"err_msg": str(err_msg or "")})
    if not res:
        return None
    return res["reason"], res["detail"]


def _has_outbound_credential(headers) -> bool:
    if not isinstance(headers, dict):
        return False
    return bool(_rust_call("error_has_outbound_credential", {"headers": headers}))


def _claims_credential_missing(error_text: str) -> bool:
    return bool(_rust_call("error_claims_credential_missing", {"error_text": str(error_text or "")}))


def _is_upstream_vendor_transient(err_msg: str) -> bool:
    return bool(_rust_call("error_is_upstream_vendor_transient", {"err_msg": str(err_msg or "")}))


def _is_multimodal_fetch_transient(err_msg: str) -> bool:
    return bool(_rust_call("error_is_multimodal_fetch_transient", {"err_msg": str(err_msg or "")}))


# ══════════════════════════════════════════════════════════
#  Central HTTP error classifier
# ══════════════════════════════════════════════════════════

_PROVIDER_REFUSAL_ATTR = 'provider_refused_request'


def mark_provider_refusal(error):
    """Witness that a waitable capacity rejection consumed no provider tokens."""
    if not isinstance(error, RateLimitError):
        return error
    try:
        setattr(error, _PROVIDER_REFUSAL_ATTR, True)
    except Exception as exc:
        logger.debug('provider refusal marker not attached to %s: %s',
                     type(error).__name__, exc)
    return error


def provider_refused_request(error) -> bool:
    """True when ``error`` carries proof that no provider token was consumed."""
    return bool(getattr(error, _PROVIDER_REFUSAL_ATTR, False))


def _classify_http_error(status_code: int, err_msg: str, model: str,
                         log_prefix: str, *, max_tokens: int = 0,
                         credential_present: bool = False,
                         route_limit_key: str = '') -> None:
    """Classify an HTTP error in pure-Rust `tofu-llm` and raise the typed exception."""
    from lib.model_info import _learn_model_limit, _parse_token_limit_from_error

    detected_limit = (
        _parse_token_limit_from_error(err_msg, model)
        if status_code == 400
        else None
    )
    res = _rust_call("error_classify", {
        "status_code": int(status_code),
        "err_msg": str(err_msg or ""),
        "model": str(model or ""),
        "max_tokens": int(max_tokens or 0),
        "credential_present": bool(credential_present),
        "detected_token_limit": int(detected_limit) if detected_limit else None,
        "now": time.time(),
    })

    exc_class = res["exception_class"]
    display_msg = res["display_msg"]
    code = int(res.get("status_code") or 0)
    log_level = res.get("log_level") or ""
    log_tag = res.get("log_tag") or ""

    if log_level == "warning":
        logger.warning('%s HTTP %d (%s): %s', log_prefix, status_code, log_tag,
                       (display_msg if exc_class == 'InvalidEncryptedContentError'
                        else str(err_msg or ''))[:_ERR_BODY_LIMIT])
    elif log_level == "debug":
        logger.debug('%s HTTP %d (%s): %s', log_prefix, status_code, log_tag,
                     str(err_msg or '')[:_ERR_BODY_LIMIT])
    elif log_level == "error":
        logger.error('%s Non-retryable API error (HTTP %d, %s): %s',
                     log_prefix, status_code, log_tag, str(err_msg or '')[:_ERR_BODY_LIMIT])

    if exc_class == "InvalidEncryptedContentError":
        raise InvalidEncryptedContentError(param=res.get("param"))
    if exc_class == "RateLimitError":
        raise RateLimitError(
            display_msg,
            is_quota=bool(res.get("is_quota")),
            is_gateway=bool(res.get("is_gateway")),
            reason=res.get("reason") or "",
            status_code=code,
            is_shared_contention=bool(res.get("is_shared_contention")),
            is_subscription_quota=bool(res.get("is_subscription_quota")),
            retry_after_s=res.get("retry_after_s"),
            is_credential_delivery_anomaly=bool(res.get("is_credential_delivery_anomaly")),
        )
    if exc_class == "ContentFilterError":
        raise ContentFilterError(display_msg)
    if exc_class == "PermissionError_":
        raise PermissionError_(display_msg, status_code=code)
    if exc_class == "PromptTooLongError":
        raise PromptTooLongError(display_msg)
    if exc_class == "ProviderInputPolicyError":
        raise ProviderInputPolicyError(display_msg, model=model, status_code=code or 400)
    if exc_class == "ModelRouteMissingError":
        raise ModelRouteMissingError(display_msg, model, status_code=code)
    if exc_class == "ModelLimitError":
        lim = int(res.get("detected_limit") or detected_limit or 0)
        if lim:
            _learn_model_limit(model, lim, route_key=route_limit_key)
        raise ModelLimitError(display_msg, model, lim, max_tokens)
    if exc_class == "ThinkingBlockBindingError":
        raise ThinkingBlockBindingError(display_msg)
    if exc_class == "UnsupportedRequestParameterError":
        raise UnsupportedRequestParameterError(
            display_msg, param=res.get("param") or "", error_code=res.get("error_code") or "",
        )
    if exc_class == "MissingRequestHeaderError":
        raise MissingRequestHeaderError(
            display_msg, header=res.get("header") or "", error_code=res.get("error_code") or "",
        )
    if exc_class == "InvalidImageError":
        raise InvalidImageError(display_msg)
    if exc_class == "StreamOnlyError":
        raise StreamOnlyError(display_msg, model)
    if exc_class == "RetryableAPIError":
        raise RetryableAPIError(display_msg, status_code=code)
    if exc_class == "BadRequestError":
        raise BadRequestError(display_msg)
    if exc_class == "ModelRefusalError":
        raise ModelRefusalError(model, {
            'category': res.get("refusal_category"),
            'explanation': res.get("refusal_explanation"),
        })
    if exc_class == "ModelRouteUnavailableError":
        raise ModelRouteUnavailableError(
            display_msg,
            model=model,
            status_code=code or status_code,
            error_code=res.get("error_code") or "",
            gateway_message=res.get("gateway_message") or "",
        )
    if exc_class == "RequestScopedError":
        raise RequestScopedError(display_msg, status_code=code)
    raise Exception(display_msg)
