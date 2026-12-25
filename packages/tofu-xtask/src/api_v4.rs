//! `contracts/api_v4.yaml` (authored) -> API v4 TypeScript, Kotlin, and Swift
//! bootstrap clients:
//!
//! - `clients/typescript/src/api-v4.generated.ts`
//! - `android/app/src/main/java/com/tofu/client/api/ApiV4Generated.kt`
//! - `ios/Sources/TofuClientCore/ApiV4Generated.swift`

use std::collections::HashSet;

use serde_json::Value;

use crate::json::{array, boolean, field, object, string, Object};
use crate::yaml_json::{load_yaml_unique, python_json_compact};

pub const CONTRACT: &str = "contracts/api_v4.yaml";
pub const TYPESCRIPT_OUTPUT: &str = "clients/typescript/src/api-v4.generated.ts";
pub const KOTLIN_OUTPUT: &str = "android/app/src/main/java/com/tofu/client/api/ApiV4Generated.kt";
pub const SWIFT_OUTPUT: &str = "ios/Sources/TofuClientCore/ApiV4Generated.swift";

pub(crate) const MAX_STREAMING_BUDGET_BYTES: i64 = 64 * 1024 * 1024;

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
        .filter(|map| {
            map.keys().all(|path| path.starts_with("/api/v4/"))
                && expected_operations
                    .iter()
                    .all(|(path, _)| map.contains_key(*path))
        })
        .ok_or("API v4 paths must stay under /api/v4/ and declare bootstrap routes")?;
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
        r#"// Generated by tofu-xtask contracts (packages/tofu-xtask); DO NOT EDIT.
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
        r#"// Generated by tofu-xtask contracts (packages/tofu-xtask); DO NOT EDIT.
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
        val comparison = current.getOrElse(index) {{ 0L }}.compareTo(minimum.getOrElse(index) {{ 0L }})
        if (comparison != 0) return comparison > 0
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

private fun numericBuild(build: String): List<Long> {{
    val core = build.substringBefore('+').substringBefore('-')
    val components = core.split('.')
    require(components.isNotEmpty() && components.all {{ component ->
        component.isNotEmpty() && component.all {{ ch -> ch in '0'..'9' }}
    }}) {{ "build must contain only dotted numeric components" }}
    return components.map {{ component ->
        requireNotNull(component.toLongOrNull()) {{
            "build contains a numeric component out of range"
        }}
    }}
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
        r#"// Generated by tofu-xtask contracts (packages/tofu-xtask); DO NOT EDIT.
// Canonical API v4 bootstrap contract for the iOS client (TofuClientCore).

public enum ApiV4Contract {{
    public static let apiMajor = 4
    public static let minDesktopBuild = {desktop}
    public static let minAndroidBuild = {min_android}
    public static let metaPath = "/api/v4/meta"
}}

public struct ApiMeta: Equatable, Sendable, Decodable {{
    public let apiMajor: Int
    public let schemaVersion: Int
    public let serverBuild: String
    public let minDesktopBuild: String
    public let minAndroidBuild: Int
}}

public struct ResponseMeta: Equatable, Sendable, Decodable {{
    public let requestId: String
    public let serverTimeMs: Int64
}}

public struct ApiMetaResponse: Equatable, Sendable, Decodable {{
    public let data: ApiMeta
    public let meta: ResponseMeta
}}

public func desktopBuildIsCompatible(
    _ currentBuild: String,
    minimumBuild: String = ApiV4Contract.minDesktopBuild
) -> Bool {{
    guard let current = _numericBuild(currentBuild),
          let minimum = _numericBuild(minimumBuild) else {{
        return false
    }}
    let length = max(current.count, minimum.count)
    for index in 0..<length {{
        let lhs = index < current.count ? current[index] : 0
        let rhs = index < minimum.count ? minimum[index] : 0
        if lhs != rhs {{ return lhs > rhs }}
    }}
    return true
}}

public func androidBuildIsCompatible(
    _ currentVersionCode: Int,
    minimumVersionCode: Int = ApiV4Contract.minAndroidBuild
) -> Bool {{
    currentVersionCode >= minimumVersionCode
}}

private func _numericBuild(_ build: String) -> [Int64]? {{
    let withoutMeta = build.split(separator: "+", maxSplits: 1, omittingEmptySubsequences: false).first ?? ""
    let core = withoutMeta.split(separator: "-", maxSplits: 1, omittingEmptySubsequences: false).first ?? ""
    let components = core.split(separator: ".", omittingEmptySubsequences: false)
    guard !components.isEmpty else {{ return nil }}
    var parsed: [Int64] = []
    parsed.reserveCapacity(components.count)
    for component in components {{
        guard !component.isEmpty,
              component.allSatisfy({{ ch in ch >= "0" && ch <= "9" && ch.isASCII }}),
              let value = Int64(component) else {{
            return nil
        }}
        parsed.append(value)
    }}
    return parsed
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
        let base = load(&text).expect("committed api_v4.yaml loads");

        let mut bad_budget = base.clone();
        bad_budget["x-tofu-sdk-streaming"]["overflowStatus"] = serde_json::json!(503);
        let err = load(&serde_json::to_string(&bad_budget).unwrap()).unwrap_err();
        assert_eq!(
            err,
            "SDK streaming overflow must be a non-retryable typed failure"
        );

        let mut bad_order = base.clone();
        bad_order["x-tofu-sdk-streaming"]["readChunkBytes"] = serde_json::json!(33_554_432);
        let err = load(&serde_json::to_string(&bad_order).unwrap()).unwrap_err();
        assert_eq!(
            err,
            "SDK streaming chunk/line/event budgets must be ordered"
        );

        let dup = format!("{text}\nopenapi: 3.1.0\n");
        let err = load(&dup).unwrap_err();
        assert!(
            err.contains("duplicate entry with key \"openapi\""),
            "unexpected duplicate-key error: {err}"
        );

        let mut bad_desktop = base.clone();
        bad_desktop["x-tofu-minimum-builds"]["desktop"] = serde_json::json!("latest");
        let err = load(&serde_json::to_string(&bad_desktop).unwrap()).unwrap_err();
        assert_eq!(
            err,
            "desktop minimum build must be dotted numeric components"
        );

        let mut bad_upgrade = base.clone();
        bad_upgrade["x-tofu-legacy-upgrade"]["status"] = serde_json::json!(400);
        let err = load(&serde_json::to_string(&bad_upgrade).unwrap()).unwrap_err();
        assert_eq!(err, "legacy clients must receive 426 and the v4 meta URL");

        let mut bad_stage = base.clone();
        bad_stage["x-tofu-release-stage"] = serde_json::json!("preview");
        let err = load(&serde_json::to_string(&bad_stage).unwrap()).unwrap_err();
        assert!(
            err.contains("API v4 must be in cutover stage"),
            "unexpected release-stage error: {err}"
        );

        let mut missing_schema = base;
        missing_schema["components"]["schemas"]
            .as_object_mut()
            .unwrap()
            .remove("Problem");
        let err = load(&serde_json::to_string(&missing_schema).unwrap()).unwrap_err();
        assert_eq!(err, "API v4 contract is missing required schemas");
    }

    #[test]
    fn generated_swift_and_kotlin_clients_enforce_ascii_digits_and_safe_parsing() {
        let root = repo_root();
        let text = fs::read_to_string(root.join(CONTRACT)).expect("read api_v4.yaml");
        let document = load(&text).expect("load api_v4.yaml");

        let kotlin = render_kotlin_client(&document).unwrap();
        assert!(
            kotlin.contains("in '0'..'9'"),
            "Kotlin build parser must enforce ASCII digits '0'..'9'"
        );
        assert!(
            !kotlin.contains("Char::isDigit") && !kotlin.contains(".toInt()"),
            "Kotlin build parser must not use Unicode Char::isDigit or unchecked toInt()"
        );
        assert!(
            kotlin.contains("substringBefore('-')") && kotlin.contains("toLongOrNull()"),
            "Kotlin build parser must strip pre-release suffixes and parse safely via toLongOrNull()"
        );

        let swift = render_swift_client(&document).unwrap();
        assert!(
            swift.contains("ch >= \"0\" && ch <= \"9\" && ch.isASCII"),
            "Swift build parser must enforce ASCII digits"
        );
        assert!(
            !swift.contains("Int($0)!")
                && !swift.contains("precondition(")
                && !swift.contains("\\.isNumber"),
            "Swift client must not force-unwrap Int($0)!, crash via precondition(), or accept Unicode \\.isNumber"
        );
        assert!(
            swift.contains("public struct ApiMeta: Equatable, Sendable, Decodable")
                && swift.contains("public struct ResponseMeta: Equatable, Sendable, Decodable")
                && swift.contains("public struct ApiMetaResponse: Equatable, Sendable, Decodable"),
            "Swift meta DTOs must conform to Decodable"
        );
    }
}
