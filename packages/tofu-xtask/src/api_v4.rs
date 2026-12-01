//! `contracts/api_v4.yaml` (authored) -> API v4 server constants/types and
//! Python, TypeScript, Kotlin, and Swift bootstrap clients:
//!
//! - `lib/generated_api_v4_constants.py`
//! - `lib/generated_api_v4.py`
//! - `clients/python/tofu_sdk/api_v4_generated.py`
//! - `clients/typescript/src/api-v4.generated.ts`
//! - `android/app/src/main/java/com/tofu/client/api/ApiV4Generated.kt`
//! - `ios/Sources/TofuClientCore/ApiV4Generated.swift`

use std::collections::HashSet;

use serde_json::Value;

use crate::json::{array, boolean, field, object, string, Object};
use crate::python::{
    load_yaml_unique, python_json_compact, python_pformat, python_string, python_string_tuple,
};

pub const CONTRACT: &str = "contracts/api_v4.yaml";
pub const SERVER_CONSTANTS_OUTPUT: &str = "lib/generated_api_v4_constants.py";
pub const SERVER_OUTPUT: &str = "lib/generated_api_v4.py";
pub const PYTHON_OUTPUT: &str = "clients/python/tofu_sdk/api_v4_generated.py";
pub const TYPESCRIPT_OUTPUT: &str = "clients/typescript/src/api-v4.generated.ts";
pub const KOTLIN_OUTPUT: &str = "android/app/src/main/java/com/tofu/client/api/ApiV4Generated.kt";
pub const SWIFT_OUTPUT: &str = "ios/Sources/TofuClientCore/ApiV4Generated.swift";

const MAX_STREAMING_BUDGET_BYTES: i64 = 64 * 1024 * 1024;

fn exact_keys(map: &Object, expected: &[&str]) -> bool {
    if map.len() != expected.len() {
        return false;
    }
    let actual: HashSet<&str> = map.keys().map(String::as_str).collect();
    expected.iter().all(|key| actual.contains(key))
}

fn require_int(value: &Value, what: &str) -> Result<i64, String> {
    value
        .as_i64()
        .ok_or_else(|| format!("{what}: expected an integer"))
}

pub fn load(text: &str) -> Result<Value, String> {
    let document = load_yaml_unique(text, CONTRACT)?;
    let root = object(&document, CONTRACT).map_err(|_| "API v4 contract must be an object")?;
    if root.get("openapi").and_then(Value::as_str) != Some("3.1.0") {
        return Err("API v4 contract must use OpenAPI 3.1.0".into());
    }
    if root.get("x-tofu-contract").and_then(Value::as_str) != Some("tofu.api/v4") {
        return Err("unexpected API v4 contract id".into());
    }
    if root.get("x-tofu-api-major").and_then(Value::as_i64) != Some(4) {
        return Err("API v4 contract must declare major 4".into());
    }
    if root.get("x-tofu-release-stage").and_then(Value::as_str) != Some("cutover") {
        return Err(
            "API v4 must be in cutover stage: product routes and all client \
             preflight checks are now generated and the release assembly \
             advances the active major"
                .into(),
        );
    }

    let streaming = root
        .get("x-tofu-sdk-streaming")
        .and_then(Value::as_object)
        .filter(|map| {
            exact_keys(
                map,
                &[
                    "maximumLineBytes",
                    "maximumEventBytes",
                    "readChunkBytes",
                    "overflowStatus",
                    "overflowCode",
                ],
            )
        })
        .ok_or("SDK streaming must declare explicit bounds and overflow behavior")?;
    let mut budgets = [0i64; 3];
    for (idx, key) in ["readChunkBytes", "maximumLineBytes", "maximumEventBytes"]
        .iter()
        .enumerate()
    {
        let value = streaming
            .get(*key)
            .and_then(Value::as_i64)
            .filter(|n| (1..=MAX_STREAMING_BUDGET_BYTES).contains(n))
            .ok_or_else(|| format!("invalid SDK streaming byte budget: {key}"))?;
        budgets[idx] = value;
    }
    if !(budgets[0] <= budgets[1] && budgets[1] <= budgets[2]) {
        return Err("SDK streaming chunk/line/event budgets must be ordered".into());
    }
    if streaming.get("overflowStatus").and_then(Value::as_i64) != Some(413)
        || streaming.get("overflowCode").and_then(Value::as_str)
            != Some("stream_resource_exhausted")
    {
        return Err("SDK streaming overflow must be a non-retryable typed failure".into());
    }

    let expected_operations = [
        ("/api/v4/meta", "getApiMeta"),
        ("/api/v4/openapi.json", "getApiV4OpenApi"),
    ];
    let paths = root
        .get("paths")
        .and_then(Value::as_object)
        .filter(|map| exact_keys(map, &["/api/v4/meta", "/api/v4/openapi.json"]))
        .ok_or("API v4 bootstrap paths must exactly match server routes")?;
    for (path, operation_id) in expected_operations {
        let ok = paths
            .get(path)
            .and_then(Value::as_object)
            .and_then(|item| item.get("get"))
            .and_then(Value::as_object)
            .and_then(|op| op.get("operationId"))
            .and_then(Value::as_str)
            == Some(operation_id);
        if !ok {
            return Err(format!("{path} must declare GET {operation_id}"));
        }
    }

    let builds = root
        .get("x-tofu-minimum-builds")
        .and_then(Value::as_object)
        .filter(|map| exact_keys(map, &["desktop", "android"]))
        .ok_or("minimum builds must declare desktop and android")?;
    let desktop = builds
        .get("desktop")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or("desktop minimum build must be a non-empty string")?;
    if desktop
        .split('.')
        .any(|component| component.is_empty() || !component.chars().all(|c| c.is_ascii_digit()))
    {
        return Err("desktop minimum build must be dotted numeric components".into());
    }
    if builds.get("android").and_then(Value::as_i64).is_none() {
        return Err("android minimum build must be an integer version code".into());
    }

    let upgrade = root
        .get("x-tofu-legacy-upgrade")
        .and_then(Value::as_object)
        .filter(|map| {
            exact_keys(
                map,
                &["activeByDefault", "prefixes", "status", "upgradeUrl"],
            )
        })
        .ok_or("legacy upgrade policy has an invalid shape")?;
    if !boolean(
        field(upgrade, "activeByDefault", CONTRACT)?,
        "activeByDefault",
    )? {
        return Err("the completed v4 cutover must be active by default".into());
    }
    let prefixes: Vec<&str> = array(field(upgrade, "prefixes", CONTRACT)?, "prefixes")?
        .iter()
        .map(|item| string(item, "prefix"))
        .collect::<Result<_, _>>()?;
    if prefixes != ["/api/v1", "/api/v3"] {
        return Err("legacy prefixes must be /api/v1 and /api/v3".into());
    }
    if upgrade.get("status").and_then(Value::as_i64) != Some(426)
        || upgrade.get("upgradeUrl").and_then(Value::as_str) != Some("/api/v4/meta")
    {
        return Err("legacy clients must receive 426 and the v4 meta URL".into());
    }

    let schemas = root
        .get("components")
        .and_then(Value::as_object)
        .and_then(|components| components.get("schemas"))
        .and_then(Value::as_object)
        .ok_or("API v4 contract is missing required schemas")?;
    for required in ["ApiMeta", "ResponseMeta", "ApiMetaResponse", "Problem"] {
        if !schemas.contains_key(required) {
            return Err("API v4 contract is missing required schemas".into());
        }
    }

    Ok(document)
}

pub fn render_server_constants(document: &Value) -> Result<String, String> {
    let root = object(document, CONTRACT)?;
    let builds = object(field(root, "x-tofu-minimum-builds", CONTRACT)?, "builds")?;
    let upgrade = object(field(root, "x-tofu-legacy-upgrade", CONTRACT)?, "upgrade")?;
    let contract_id = python_string(string(
        field(root, "x-tofu-contract", CONTRACT)?,
        "contract",
    )?);
    let api_major = require_int(field(root, "x-tofu-api-major", CONTRACT)?, "api major")?;
    let release_stage = python_string(string(
        field(root, "x-tofu-release-stage", CONTRACT)?,
        "release stage",
    )?);
    let min_desktop = python_string(string(field(builds, "desktop", CONTRACT)?, "desktop")?);
    let min_android = require_int(field(builds, "android", CONTRACT)?, "android")?;
    let prefixes: Vec<String> = array(field(upgrade, "prefixes", CONTRACT)?, "prefixes")?
        .iter()
        .map(|item| string(item, "prefix").map(str::to_string))
        .collect::<Result<_, _>>()?;
    let legacy_prefixes = python_string_tuple(&prefixes);
    let legacy_status = require_int(field(upgrade, "status", CONTRACT)?, "status")?;
    let upgrade_url = python_string(string(
        field(upgrade, "upgradeUrl", CONTRACT)?,
        "upgradeUrl",
    )?);

    Ok(format!(
        "# Generated by scripts/gen_api_v4_contract.py; DO NOT EDIT.\n\
\"\"\"Dependency-free API v4 release constants for the server boot boundary.\"\"\"\n\
\n\
API_CONTRACT_ID = {contract_id}\n\
API_MAJOR = {api_major}\n\
API_RELEASE_STAGE = {release_stage}\n\
MIN_DESKTOP_BUILD = {min_desktop}\n\
MIN_ANDROID_BUILD = {min_android}\n\
LEGACY_API_PREFIXES = {legacy_prefixes}\n\
LEGACY_UPGRADE_STATUS = {legacy_status}\n\
UPGRADE_URL = {upgrade_url}\n"
    ))
}

pub fn render_server_python(document: &Value) -> Result<String, String> {
    let openapi_literal = python_pformat(document, 88, false);
    Ok(format!(
        r#"# Generated by scripts/gen_api_v4_contract.py; DO NOT EDIT.
"""Typed server boundary and canonical OpenAPI document for API v4."""

from __future__ import annotations

from typing import Annotated, Any, Literal, NotRequired, TypedDict, cast

from pydantic import ConfigDict, Field, StringConstraints, TypeAdapter

NonEmptyString = Annotated[str, StringConstraints(min_length=1)]
NumericBuildString = Annotated[
    str, StringConstraints(pattern=r'^[0-9]+(?:\.[0-9]+)*$')]
PositiveInteger = Annotated[int, Field(ge=1)]
NonNegativeInteger = Annotated[int, Field(ge=0)]
ProblemStatus = Annotated[int, Field(ge=400, le=599)]
ProblemCode = Annotated[
    str, StringConstraints(pattern=r'^[a-z][a-z0-9_]*$')]


class ApiMeta(TypedDict):
    __pydantic_config__ = ConfigDict(extra='forbid', strict=True)

    apiMajor: Literal[4]
    schemaVersion: PositiveInteger
    serverBuild: NonEmptyString
    minDesktopBuild: NumericBuildString
    minAndroidBuild: PositiveInteger


class ResponseMeta(TypedDict):
    __pydantic_config__ = ConfigDict(extra='forbid', strict=True)

    requestId: NonEmptyString
    serverTimeMs: NonNegativeInteger


class ApiMetaResponse(TypedDict):
    __pydantic_config__ = ConfigDict(extra='forbid', strict=True)

    data: ApiMeta
    meta: ResponseMeta


class Problem(TypedDict):
    __pydantic_config__ = ConfigDict(extra='forbid', strict=True)

    type: NonEmptyString
    title: NonEmptyString
    status: ProblemStatus
    detail: NonEmptyString
    instance: NonEmptyString
    code: ProblemCode
    requestId: NonEmptyString
    upgradeUrl: NotRequired[NonEmptyString]
    # Lifecycle receipts (RFC 7807 extension members on /api/v4/update
    # refusals). Declared in contracts/api_v4.yaml; the boundary forwards
    # only this closed allowlist from route extras.
    needsForce: NotRequired[bool]
    runningTasks: NotRequired[list[dict[str, Any]]]
    restartPreflightFailed: NotRequired[bool]
    retryAfterSec: NotRequired[NonNegativeInteger]
    restartPending: NotRequired[bool]


API_META_RESPONSE_ADAPTER = TypeAdapter(ApiMetaResponse)
PROBLEM_ADAPTER = TypeAdapter(Problem)


def validate_api_meta_response(value: Any) -> ApiMetaResponse:
    """Validate one response at the HTTP boundary and reject extra fields."""
    return cast(ApiMetaResponse, API_META_RESPONSE_ADAPTER.validate_python(value))


def validate_problem(value: Any) -> Problem:
    """Validate one RFC 7807 body at the HTTP boundary."""
    return cast(Problem, PROBLEM_ADAPTER.validate_python(value))


OPENAPI_DOCUMENT: dict[str, Any] = {openapi_literal}
"#
    ))
}

pub fn render_python_client(document: &Value) -> Result<String, String> {
    let root = object(document, CONTRACT)?;
    let builds = object(field(root, "x-tofu-minimum-builds", CONTRACT)?, "builds")?;
    let streaming = object(field(root, "x-tofu-sdk-streaming", CONTRACT)?, "streaming")?;
    let min_desktop = python_string(string(field(builds, "desktop", CONTRACT)?, "desktop")?);
    let min_android = require_int(field(builds, "android", CONTRACT)?, "android")?;
    let max_line = require_int(
        field(streaming, "maximumLineBytes", CONTRACT)?,
        "maximumLineBytes",
    )?;
    let max_event = require_int(
        field(streaming, "maximumEventBytes", CONTRACT)?,
        "maximumEventBytes",
    )?;
    let read_chunk = require_int(
        field(streaming, "readChunkBytes", CONTRACT)?,
        "readChunkBytes",
    )?;
    let overflow_status = require_int(
        field(streaming, "overflowStatus", CONTRACT)?,
        "overflowStatus",
    )?;
    let overflow_code = python_string(string(
        field(streaming, "overflowCode", CONTRACT)?,
        "overflowCode",
    )?);

    Ok(format!(
        r#"# Generated by scripts/gen_api_v4_contract.py; DO NOT EDIT.
"""Dependency-free API v4 bootstrap DTOs for Python/desktop clients."""

from __future__ import annotations

from typing import Any, Literal, TypedDict, cast


API_V4_MAJOR = 4
MIN_DESKTOP_BUILD = {min_desktop}
MIN_ANDROID_BUILD = {min_android}
API_META_PATH = '/api/v4/meta'
SDK_SSE_MAX_LINE_BYTES = {max_line}
SDK_SSE_MAX_EVENT_BYTES = {max_event}
SDK_SSE_READ_CHUNK_BYTES = {read_chunk}
SDK_SSE_OVERFLOW_STATUS = {overflow_status}
SDK_SSE_OVERFLOW_CODE = {overflow_code}


class ApiMeta(TypedDict):
    apiMajor: Literal[4]
    schemaVersion: int
    serverBuild: str
    minDesktopBuild: str
    minAndroidBuild: int


class ResponseMeta(TypedDict):
    requestId: str
    serverTimeMs: int


class ApiMetaResponse(TypedDict):
    data: ApiMeta
    meta: ResponseMeta


def _require_int(value: Any, field: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f'{{field}} must be an integer')
    return value


def _require_string(value: Any, field: str) -> str:
    if not isinstance(value, str) or not value:
        raise ValueError(f'{{field}} must be a non-empty string')
    return value


def _numeric_build(build: str) -> tuple[int, ...]:
    components = build.split('.')
    if not components or any(
        not component or not component.isdigit()
        for component in components
    ):
        raise ValueError('build must contain only dotted numeric components')
    return tuple(int(component) for component in components)


def parse_api_meta_response(value: Any) -> ApiMetaResponse:
    """Fail closed when a server does not speak the generated v4 contract."""
    if not isinstance(value, dict) or set(value) != {{'data', 'meta'}}:
        raise ValueError('API v4 meta response must contain exactly data and meta')
    data = value.get('data')
    meta = value.get('meta')
    expected_data = {{
        'apiMajor', 'schemaVersion', 'serverBuild',
        'minDesktopBuild', 'minAndroidBuild',
    }}
    if not isinstance(data, dict) or set(data) != expected_data:
        raise ValueError('API v4 data has an invalid shape')
    if not isinstance(meta, dict) or set(meta) != {{'requestId', 'serverTimeMs'}}:
        raise ValueError('API v4 response meta has an invalid shape')
    if _require_int(data.get('apiMajor'), 'apiMajor') != API_V4_MAJOR:
        raise ValueError('server API major is not compatible with this client')
    if _require_int(data.get('schemaVersion'), 'schemaVersion') < 1:
        raise ValueError('schemaVersion must be positive')
    _require_string(data.get('serverBuild'), 'serverBuild')
    _numeric_build(_require_string(
        data.get('minDesktopBuild'), 'minDesktopBuild'))
    if _require_int(data.get('minAndroidBuild'), 'minAndroidBuild') < 1:
        raise ValueError('minAndroidBuild must be positive')
    _require_string(meta.get('requestId'), 'requestId')
    if _require_int(meta.get('serverTimeMs'), 'serverTimeMs') < 0:
        raise ValueError('serverTimeMs must be non-negative')
    return cast(ApiMetaResponse, value)


def desktop_build_is_compatible(
    current_build: str,
    minimum_build: str = MIN_DESKTOP_BUILD,
) -> bool:
    current = _numeric_build(current_build)
    minimum = _numeric_build(minimum_build)
    width = max(len(current), len(minimum))
    return current + (0,) * (width - len(current)) >= (
        minimum + (0,) * (width - len(minimum)))


def require_desktop_api_compatibility(
    value: Any,
    current_build: str,
) -> ApiMetaResponse:
    """Validate live metadata and reject a desktop build below its minimum."""
    parsed = parse_api_meta_response(value)
    minimum_build = parsed['data']['minDesktopBuild']
    if not desktop_build_is_compatible(current_build, minimum_build):
        raise ValueError(
            f'desktop build {{current_build!r}} is below server minimum '
            f'{{minimum_build!r}}')
    return parsed


def android_build_is_compatible(
    current_version_code: int,
    minimum_version_code: int = MIN_ANDROID_BUILD,
) -> bool:
    return current_version_code >= minimum_version_code
"#
    ))
}

pub fn render_typescript_client(document: &Value) -> Result<String, String> {
    let root = object(document, CONTRACT)?;
    let builds = object(field(root, "x-tofu-minimum-builds", CONTRACT)?, "builds")?;
    let streaming = object(field(root, "x-tofu-sdk-streaming", CONTRACT)?, "streaming")?;
    let desktop = python_json_compact(field(builds, "desktop", CONTRACT)?)?;
    let min_android = require_int(field(builds, "android", CONTRACT)?, "android")?;
    let max_line = require_int(
        field(streaming, "maximumLineBytes", CONTRACT)?,
        "maximumLineBytes",
    )?;
    let max_event = require_int(
        field(streaming, "maximumEventBytes", CONTRACT)?,
        "maximumEventBytes",
    )?;
    let read_chunk = require_int(
        field(streaming, "readChunkBytes", CONTRACT)?,
        "readChunkBytes",
    )?;
    let overflow_status = require_int(
        field(streaming, "overflowStatus", CONTRACT)?,
        "overflowStatus",
    )?;
    let overflow_code = python_json_compact(field(streaming, "overflowCode", CONTRACT)?)?;

    Ok(format!(
        r#"// Generated by scripts/gen_api_v4_contract.py; DO NOT EDIT.
// Canonical API v4 bootstrap DTOs and compatibility probe.

export const API_V4_MAJOR = 4 as const;
export const MIN_DESKTOP_BUILD = {desktop};
export const MIN_ANDROID_BUILD = {min_android};
export const API_META_PATH = '/api/v4/meta';
export const SDK_SSE_MAX_LINE_BYTES = {max_line};
export const SDK_SSE_MAX_EVENT_BYTES = {max_event};
export const SDK_SSE_READ_CHUNK_BYTES = {read_chunk};
export const SDK_SSE_OVERFLOW_STATUS = {overflow_status};
export const SDK_SSE_OVERFLOW_CODE = {overflow_code};

export interface ApiMeta {{
  apiMajor: typeof API_V4_MAJOR;
  schemaVersion: number;
  serverBuild: string;
  minDesktopBuild: string;
  minAndroidBuild: number;
}}

export interface ResponseMeta {{
  requestId: string;
  serverTimeMs: number;
}}

export interface ApiMetaResponse {{
  data: ApiMeta;
  meta: ResponseMeta;
}}

function isRecord(value: unknown): value is Record<string, unknown> {{
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}}

function hasExactKeys(value: Record<string, unknown>, keys: readonly string[]): boolean {{
  const actual = Object.keys(value).sort();
  const expected = [...keys].sort();
  return actual.length === expected.length && actual.every((key, index) => key === expected[index]);
}}

export function parseApiMetaResponse(value: unknown): ApiMetaResponse {{
  if (!isRecord(value) || !hasExactKeys(value, ['data', 'meta'])) {{
    throw new Error('API v4 meta response must contain exactly data and meta');
  }}
  const data = value.data;
  const meta = value.meta;
  if (!isRecord(data) || !hasExactKeys(data, [
    'apiMajor', 'schemaVersion', 'serverBuild', 'minDesktopBuild', 'minAndroidBuild',
  ])) {{
    throw new Error('API v4 data has an invalid shape');
  }}
  if (!isRecord(meta) || !hasExactKeys(meta, ['requestId', 'serverTimeMs'])) {{
    throw new Error('API v4 response meta has an invalid shape');
  }}
  if (data.apiMajor !== API_V4_MAJOR || !Number.isInteger(data.schemaVersion)
      || (data.schemaVersion as number) < 1
      || typeof data.serverBuild !== 'string' || data.serverBuild.length === 0
      || typeof data.minDesktopBuild !== 'string' || data.minDesktopBuild.length === 0
      || !Number.isInteger(data.minAndroidBuild) || (data.minAndroidBuild as number) < 1
      || typeof meta.requestId !== 'string' || meta.requestId.length === 0
      || !Number.isInteger(meta.serverTimeMs) || (meta.serverTimeMs as number) < 0) {{
    throw new Error('API v4 meta response contains invalid field values');
  }}
  numericBuild(data.minDesktopBuild as string);
  return value as unknown as ApiMetaResponse;
}}

function numericBuild(build: string): number[] {{
  const components = build.split('.');
  if (components.length === 0 || components.some((component) => !/^\d+$/.test(component))) {{
    throw new Error('build must contain only dotted numeric components');
  }}
  const values = components.map((component) => Number.parseInt(component, 10));
  if (values.some((component) => !Number.isSafeInteger(component))) {{
    throw new Error('build contains an unsafe numeric component');
  }}
  return values;
}}

export function desktopBuildIsCompatible(
  currentBuild: string,
  minimumBuild = MIN_DESKTOP_BUILD,
): boolean {{
  const current = numericBuild(currentBuild);
  const minimum = numericBuild(minimumBuild);
  const length = Math.max(current.length, minimum.length);
  for (let index = 0; index < length; index += 1) {{
    const difference = (current[index] ?? 0) - (minimum[index] ?? 0);
    if (difference !== 0) return difference > 0;
  }}
  return true;
}}

export function requireDesktopApiCompatibility(
  value: unknown,
  currentBuild: string,
): ApiMetaResponse {{
  const parsed = parseApiMetaResponse(value);
  if (!desktopBuildIsCompatible(currentBuild, parsed.data.minDesktopBuild)) {{
    throw new Error(
      `desktop build ${{currentBuild}} is below server minimum ${{parsed.data.minDesktopBuild}}`,
    );
  }}
  return parsed;
}}

export function androidBuildIsCompatible(
  currentVersionCode: number,
  minimumVersionCode = MIN_ANDROID_BUILD,
): boolean {{
  return Number.isInteger(currentVersionCode) && currentVersionCode >= minimumVersionCode;
}}

export async function fetchApiMeta(
  baseUrl: string,
  init: RequestInit = {{}},
): Promise<ApiMetaResponse> {{
  const response = await fetch(`${{baseUrl.replace(/\/+$/, '')}}${{API_META_PATH}}`, {{
    ...init,
    method: 'GET',
    headers: {{ Accept: 'application/json', ...(init.headers ?? {{}}) }},
  }});
  if (!response.ok) throw new Error(`API v4 meta request failed with ${{response.status}}`);
  return parseApiMetaResponse(await response.json());
}}

export async function fetchCompatibleApiMeta(
  baseUrl: string,
  currentBuild: string,
  init: RequestInit = {{}},
): Promise<ApiMetaResponse> {{
  return requireDesktopApiCompatibility(
    await fetchApiMeta(baseUrl, init),
    currentBuild,
  );
}}
"#
    ))
}

pub fn render_kotlin_client(document: &Value) -> Result<String, String> {
    let root = object(document, CONTRACT)?;
    let builds = object(field(root, "x-tofu-minimum-builds", CONTRACT)?, "builds")?;
    let desktop = python_json_compact(field(builds, "desktop", CONTRACT)?)?;
    let min_android = require_int(field(builds, "android", CONTRACT)?, "android")?;

    Ok(format!(
        r#"// Generated by scripts/gen_api_v4_contract.py; DO NOT EDIT.
package com.tofu.client.api

object ApiV4Contract {{
    const val API_MAJOR: Int = 4
    const val MIN_DESKTOP_BUILD: String = {desktop}
    const val MIN_ANDROID_BUILD: Int = {min_android}
    const val META_PATH: String = "/api/v4/meta"
}}

data class ApiMeta(
    val apiMajor: Int,
    val schemaVersion: Int,
    val serverBuild: String,
    val minDesktopBuild: String,
    val minAndroidBuild: Int,
)

data class ResponseMeta(
    val requestId: String,
    val serverTimeMs: Long,
)

data class ApiMetaResponse(
    val data: ApiMeta,
    val meta: ResponseMeta,
)

fun desktopBuildIsCompatible(
    currentBuild: String,
    minimumBuild: String = ApiV4Contract.MIN_DESKTOP_BUILD,
): Boolean {{
    val current = numericBuild(currentBuild)
    val minimum = numericBuild(minimumBuild)
    val length = maxOf(current.size, minimum.size)
    for (index in 0 until length) {{
        val difference = current.getOrElse(index) {{ 0 }} - minimum.getOrElse(index) {{ 0 }}
        if (difference != 0) return difference > 0
    }}
    return true
}}

fun androidBuildIsCompatible(
    currentVersionCode: Int,
    minimumVersionCode: Int = ApiV4Contract.MIN_ANDROID_BUILD,
): Boolean = currentVersionCode >= minimumVersionCode

fun requireAndroidApiCompatibility(
    meta: ApiMetaResponse,
    currentVersionCode: Int,
): ApiMetaResponse {{
    require(meta.data.apiMajor == ApiV4Contract.API_MAJOR) {{
        "server API major is not compatible with this client"
    }}
    require(meta.data.schemaVersion >= 1)
    require(meta.data.serverBuild.isNotBlank())
    require(meta.data.minDesktopBuild.isNotBlank())
    require(meta.data.minAndroidBuild >= 1)
    require(meta.meta.requestId.isNotBlank())
    require(meta.meta.serverTimeMs >= 0)
    require(androidBuildIsCompatible(
        currentVersionCode,
        meta.data.minAndroidBuild,
    )) {{
        "Android build $currentVersionCode is below server minimum " +
            "${{meta.data.minAndroidBuild}}"
    }}
    return meta
}}

private fun numericBuild(build: String): List<Int> {{
    val components = build.split('.')
    require(components.isNotEmpty() && components.all {{ component ->
        component.isNotEmpty() && component.all(Char::isDigit)
    }}) {{ "build must contain only dotted numeric components" }}
    return components.map {{ component -> component.toInt() }}
}}
"#
    ))
}

pub fn render_swift_client(document: &Value) -> Result<String, String> {
    let root = object(document, CONTRACT)?;
    let builds = object(field(root, "x-tofu-minimum-builds", CONTRACT)?, "builds")?;
    let desktop = python_json_compact(field(builds, "desktop", CONTRACT)?)?;
    let min_android = require_int(field(builds, "android", CONTRACT)?, "android")?;

    Ok(format!(
        r#"// Generated by scripts/gen_api_v4_contract.py; DO NOT EDIT.
// Canonical API v4 bootstrap contract for the iOS client (TofuClientCore).

public enum ApiV4Contract {{
    public static let apiMajor = 4
    public static let minDesktopBuild = {desktop}
    public static let minAndroidBuild = {min_android}
    public static let metaPath = "/api/v4/meta"
}}

public struct ApiMeta: Equatable, Sendable {{
    public let apiMajor: Int
    public let schemaVersion: Int
    public let serverBuild: String
    public let minDesktopBuild: String
    public let minAndroidBuild: Int
}}

public struct ResponseMeta: Equatable, Sendable {{
    public let requestId: String
    public let serverTimeMs: Int64
}}

public struct ApiMetaResponse: Equatable, Sendable {{
    public let data: ApiMeta
    public let meta: ResponseMeta
}}

public func desktopBuildIsCompatible(
    _ currentBuild: String,
    minimumBuild: String = ApiV4Contract.minDesktopBuild
) -> Bool {{
    let current = _numericBuild(currentBuild)
    let minimum = _numericBuild(minimumBuild)
    let length = max(current.count, minimum.count)
    for index in 0..<length {{
        let difference = (index < current.count ? current[index] : 0)
            - (index < minimum.count ? minimum[index] : 0)
        if difference != 0 {{ return difference > 0 }}
    }}
    return true
}}

public func androidBuildIsCompatible(
    _ currentVersionCode: Int,
    minimumVersionCode: Int = ApiV4Contract.minAndroidBuild
) -> Bool {{
    currentVersionCode >= minimumVersionCode
}}

private func _numericBuild(_ build: String) -> [Int] {{
    let components = build.split(separator: ".", omittingEmptySubsequences: false)
    precondition(
        !components.isEmpty && components.allSatisfy {{ component in
            !component.isEmpty && component.allSatisfy(\.isNumber)
        }},
        "build must contain only dotted numeric components"
    )
    return components.map {{ Int($0)! }}
}}
"#
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;

    fn repo_root() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("packages/tofu-xtask sits two levels below repository root")
    }

    #[test]
    fn committed_outputs_match_byte_for_byte() {
        let root = repo_root();
        let text = fs::read_to_string(root.join(CONTRACT)).expect("read api_v4.yaml");
        let document = load(&text).expect("load api_v4.yaml");

        let cases = [
            (
                SERVER_CONSTANTS_OUTPUT,
                render_server_constants(&document).unwrap(),
            ),
            (SERVER_OUTPUT, render_server_python(&document).unwrap()),
            (PYTHON_OUTPUT, render_python_client(&document).unwrap()),
            (
                TYPESCRIPT_OUTPUT,
                render_typescript_client(&document).unwrap(),
            ),
            (KOTLIN_OUTPUT, render_kotlin_client(&document).unwrap()),
            (SWIFT_OUTPUT, render_swift_client(&document).unwrap()),
        ];
        for (path, rendered) in cases {
            let committed = fs::read_to_string(root.join(path))
                .unwrap_or_else(|error| panic!("read {path}: {error}"));
            assert_eq!(rendered, committed, "byte mismatch in {path}");
        }
    }

    #[test]
    fn rejects_invalid_streaming_and_duplicate_keys() {
        let root = repo_root();
        let text = fs::read_to_string(root.join(CONTRACT)).expect("read api_v4.yaml");

        let bad_budget = text.replace("overflowStatus: 413", "overflowStatus: 503");
        assert!(load(&bad_budget).is_err());

        let bad_order = text.replace("readChunkBytes: 512", "readChunkBytes: 33554432");
        assert!(load(&bad_order).is_err());

        let dup = format!("{text}\nopenapi: 3.1.0\n");
        assert!(load(&dup).is_err());

        let bad_desktop = text.replace("desktop: \"0.16.0\"", "desktop: \"latest\"");
        assert!(load(&bad_desktop).is_err());

        let bad_upgrade = text.replace("status: 426", "status: 400");
        assert!(load(&bad_upgrade).is_err());
    }
}
