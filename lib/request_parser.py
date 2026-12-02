"""Unified request body parsing with typed extraction (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping
import os
from typing import Any, Optional

from werkzeug.exceptions import BadRequest as WerkzeugBadRequest, HTTPException

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call
from lib.error_envelope import BadRequest

_ENCODED_MARKERS = ('%2f', '%5c', '%25')
_MAX_REDECODE_PASSES = 3


def _rp_call(op: str, payload: dict):
    try:
        return _rust_call(op, payload, sanitize=True, strict=False)
    except RustRpcError as exc:
        if exc.error_type == 'BadRequest':
            raise BadRequest(exc.message, field=exc.extra.get('field')) from None
        raise


def decode_proxy_path_arg(name: str = 'path', *, default: str = '') -> str:
    """Read a filesystem-path query arg, defensively undoing double-encoding."""
    from urllib.parse import unquote
    from quart import request

    raw = (request.args.get(name) or '').strip()
    if not raw:
        return default
    for _ in range(_MAX_REDECODE_PASSES):
        low = raw.lower()
        if not any(m in low for m in _ENCODED_MARKERS):
            break
        try:
            if os.path.exists(raw):
                break
        except (OSError, ValueError) as _e:
            from lib.log import get_logger
            get_logger(__name__).debug(
                '[request_parser] decode_proxy_path_arg os.path.exists(%r) raised %s: %s',
                raw, type(_e).__name__, _e)
        decoded = unquote(raw)
        if decoded == raw:
            break
        raw = decoded.strip()
    return raw


def decode_proxy_json_value(value: str) -> str:
    """Undo a reverse proxy's re-encoding of a JSON-valued query arg."""
    return str(_rp_call('req_parse.decode_proxy_json_value', {'value': str(value)}))


def _reject_unknown_keys(data: dict, exact: tuple[str, ...]) -> dict:
    _rp_call('req_parse.reject_unknown_keys', {
        'keys': [str(k) for k in data],
        'exact': [str(k) for k in exact],
    })
    return data


def _validate_parsed_body(data: Any, exact: tuple[str, ...] | None) -> dict:
    if data is None:
        return {}
    if not isinstance(data, dict):
        raise BadRequest('Request body must be a JSON object')
    if exact is not None:
        _reject_unknown_keys(data, exact)
    return data


def parse_body(*, force: bool = False, strict: bool = False,
               exact: tuple[str, ...] | None = None) -> dict:
    from lib.quart_sync import request_json
    from lib.log import get_logger
    try:
        data = request_json(force=force, silent=not strict)
    except WerkzeugBadRequest as error:
        raise BadRequest('Request body contains malformed JSON') from error
    except HTTPException:
        raise
    except Exception as e:
        get_logger(__name__).debug(
            '[request_parser] parse_body get_json raised %s: %s',
            type(e).__name__, e)
        if strict:
            raise
        return {}
    return _validate_parsed_body(data, exact)


async def async_parse_body(*, force: bool = False,
                           strict: bool = False,
                           exact: tuple[str, ...] | None = None) -> dict:
    from quart import request
    from lib.log import get_logger
    try:
        data = await request.get_json(force=force, silent=not strict)
    except WerkzeugBadRequest as error:
        raise BadRequest('Request body contains malformed JSON') from error
    except HTTPException:
        raise
    except Exception as e:
        get_logger(__name__).debug(
            '[request_parser] async_parse_body get_json raised %s: %s',
            type(e).__name__, e)
        if strict:
            raise
        return {}
    return _validate_parsed_body(data, exact)


def require_str(body: Mapping[str, Any], field: str, *,
                strip: bool = True, max_len: Optional[int] = None,
                allow_empty: bool = False) -> str:
    return str(_rp_call('req_parse.extract_str', {
        'present': field in body, 'value': body.get(field), 'field': field,
        'required': True, 'strip': bool(strip), 'max_len': max_len,
        'allow_empty': bool(allow_empty),
    }))


def optional_str(body: Mapping[str, Any], field: str, *,
                 default: str = '', strip: bool = True,
                 max_len: Optional[int] = None) -> str:
    return str(_rp_call('req_parse.extract_str', {
        'present': field in body, 'value': body.get(field), 'field': field,
        'required': False, 'default': default, 'strip': bool(strip),
        'max_len': max_len,
    }))


def query_str(args: Mapping[str, Any], field: str, *,
              default: str = '', strip: bool = True) -> str:
    val = args.get(field)
    if not isinstance(val, str):
        return default
    return val.strip() if strip else val


def require_int(body: Mapping[str, Any], field: str, *,
                min: Optional[int] = None,
                max: Optional[int] = None) -> int:
    return int(_rp_call('req_parse.extract_int', {
        'present': field in body, 'value': body.get(field), 'field': field,
        'required': True, 'min': min, 'max': max,
    }))


def optional_int(body: Mapping[str, Any], field: str, *,
                 default: Optional[int] = None,
                 min: Optional[int] = None,
                 max: Optional[int] = None) -> Optional[int]:
    return _rp_call('req_parse.extract_int', {
        'present': field in body, 'value': body.get(field), 'field': field,
        'required': False, 'default': default, 'min': min, 'max': max,
    })


def require_bool(body: Mapping[str, Any], field: str) -> bool:
    return bool(_rp_call('req_parse.extract_bool', {
        'present': field in body, 'value': body.get(field), 'field': field,
        'required': True,
    }))


def optional_bool(body: Mapping[str, Any], field: str, *,
                  default: bool = False) -> bool:
    return bool(_rp_call('req_parse.extract_bool', {
        'present': field in body, 'value': body.get(field), 'field': field,
        'required': False, 'default': bool(default),
    }))


def _check_list(val: Any, field: str, *, item_type: Optional[type],
                 max_len: Optional[int]) -> list:
    if not isinstance(val, list):
        raise BadRequest(f'{field} must be a list', field=field)
    if max_len is not None and len(val) > max_len:
        raise BadRequest(f'{field} too long (max {max_len} items)', field=field)
    if item_type is not None:
        for i, item in enumerate(val):
            if not isinstance(item, item_type):
                raise BadRequest(f'{field}[{i}] must be a {item_type.__name__}', field=field)
    return val


def require_list(body: Mapping[str, Any], field: str, *,
                 item_type: Optional[type] = None,
                 max_len: Optional[int] = None) -> list:
    if field not in body or body[field] is None:
        raise BadRequest(f'{field} is required', field=field)
    return _check_list(body[field], field, item_type=item_type, max_len=max_len)


def optional_list(body: Mapping[str, Any], field: str, *,
                  default: Optional[list] = None,
                  item_type: Optional[type] = None,
                  max_len: Optional[int] = None) -> list:
    val = body.get(field)
    if val is None:
        return default if default is not None else []
    return _check_list(val, field, item_type=item_type, max_len=max_len)


def require_dict(body: Mapping[str, Any], field: str) -> dict:
    if field not in body or body[field] is None:
        raise BadRequest(f'{field} is required', field=field)
    val = body[field]
    if not isinstance(val, dict):
        raise BadRequest(f'{field} must be an object', field=field)
    return val


def optional_dict(body: Mapping[str, Any], field: str, *,
                  default: Optional[dict] = None) -> dict:
    val = body.get(field)
    if val is None:
        return default if default is not None else {}
    if not isinstance(val, dict):
        raise BadRequest(f'{field} must be an object', field=field)
    return val


__all__ = [
    'BadRequest', 'parse_body', 'async_parse_body', 'decode_proxy_path_arg',
    'decode_proxy_json_value',
    'require_str', 'optional_str', 'query_str',
    'require_int', 'optional_int',
    'require_bool', 'optional_bool',
    'require_list', 'optional_list',
    'require_dict', 'optional_dict',
]
