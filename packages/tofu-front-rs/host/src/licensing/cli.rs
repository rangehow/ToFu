//! Offline operator CLI for ToFu Studio commercial license issuance and verification.
//!
//! Invoked via `tofu license <ACTION>` (dispatched to `tofu-server license <ACTION>`).
//! Reuses [`LicenseStore`] directly as the single authority for key storage
//! (`issuer_key.json`, `public_keys.json`), cross-process locking (`issuer.lock`),
//! order deduplication (`issued.json`), revocations (`revoked.json`), and
//! offline Ed25519 verification — keeping 100% file-format parity with the
//! private `/admin#subscriptions` web console.
//!
//! Security boundary:
//! - Commercial distribution builds (compiled with `TOFU_DISTRIBUTION_PUBLIC_KEYS`)
//!   refuse every issuer mutation and ledger inspection subcommand fail-closed;
//!   only `verify` and `build-info` remain available on commercial binaries.
//! - Default issuer vault lives outside any Git checkout (`$TOFU_ISSUER_DIR` or
//!   `~/.tofu-issuer`), with `0o700` directory and `0o600` file permissions on Unix.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::DateTime;
use serde_json::{json, Value};

use crate::licensing::admin::fulfillment::Action;
use crate::licensing::admin::{
    AdminMintRequest, AdminOverview, Currency, IssuedLicenseRecord, Payment, PaymentSource,
};
use crate::licensing::crypto::verify_and_evaluate_for_tenant;
use crate::licensing::distribution;
use crate::licensing::model::{CommercialTier, LicenseStatus, LicenseSubject};
use crate::licensing::store::LicenseStore;

#[derive(Clone, Copy)]
struct Preset {
    id: &'static str,
    tier: CommercialTier,
    seats: u32,
    days: u64,
    owner_prefix: &'static str,
    note: &'static str,
}

const PRESETS: &[Preset] = &[
    Preset {
        id: "early-bird",
        tier: CommercialTier::Pro,
        seats: 1,
        days: 365,
        owner_prefix: "pro_earlybird",
        note: "Early Bird Annual Pro",
    },
    Preset {
        id: "pro-annual",
        tier: CommercialTier::Pro,
        seats: 1,
        days: 365,
        owner_prefix: "pro_annual",
        note: "Annual Pro",
    },
    Preset {
        id: "pro-monthly",
        tier: CommercialTier::Pro,
        seats: 1,
        days: 30,
        owner_prefix: "pro_monthly",
        note: "Monthly Pro Studio",
    },
    Preset {
        id: "pro-student",
        tier: CommercialTier::Pro,
        seats: 1,
        days: 365,
        owner_prefix: "pro_student",
        note: "Student Annual Pro",
    },
    Preset {
        id: "lab",
        tier: CommercialTier::Lab,
        seats: 25,
        days: 365,
        owner_prefix: "lab_annual",
        note: "Research Lab Annual (25 seats)",
    },
    Preset {
        id: "department",
        tier: CommercialTier::Lab,
        seats: 100,
        days: 365,
        owner_prefix: "department",
        note: "Department Annual (100 seats)",
    },
    Preset {
        id: "lab-pilot",
        tier: CommercialTier::Lab,
        seats: 25,
        days: 14,
        owner_prefix: "lab_pilot",
        note: "14-Day Research Lab Pilot",
    },
    Preset {
        id: "enterprise",
        tier: CommercialTier::Enterprise,
        seats: 50,
        days: 365,
        owner_prefix: "ent_private",
        note: "Enterprise Private Deployment",
    },
];

fn find_preset(raw: &str) -> Option<Preset> {
    let normalized = raw.trim().to_ascii_lowercase().replace('_', "-");
    PRESETS.iter().copied().find(|p| p.id == normalized)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn default_vault_dir() -> Result<PathBuf, String> {
    if let Some(env_dir) = std::env::var_os("TOFU_ISSUER_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(env_dir));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            "cannot resolve default issuer vault: HOME/USERPROFILE is unset (pass --vault DIR or set TOFU_ISSUER_DIR)".to_owned()
        })?;
    Ok(PathBuf::from(home).join(".tofu-issuer"))
}

fn ensure_private_vault_dirs(vault: &Path) -> Result<(), String> {
    let licensing_dir = vault.join("licensing");
    fs::create_dir_all(&licensing_dir).map_err(|e| {
        format!(
            "failed to create vault directory {}: {e}",
            licensing_dir.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::Permissions::from_mode(0o700);
        let _ = fs::set_permissions(vault, mode.clone());
        let _ = fs::set_permissions(&licensing_dir, mode);
    }
    Ok(())
}

fn parse_minor_units(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    let (units, fraction) = match trimmed.split_once('.') {
        Some((u, f)) => (u, f),
        None => (trimmed, ""),
    };
    if units.is_empty()
        || fraction.len() > 2
        || !units
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(format!(
            "invalid monetary amount `{raw}`: expected non-negative number with at most 2 decimals"
        ));
    }
    let frac_minor = match fraction.len() {
        0 => 0u64,
        1 => {
            fraction
                .parse::<u64>()
                .map_err(|_| format!("invalid monetary amount `{raw}`"))?
                * 10
        }
        _ => fraction
            .parse::<u64>()
            .map_err(|_| format!("invalid monetary amount `{raw}`"))?,
    };
    let units_minor = units
        .parse::<u64>()
        .map_err(|_| format!("invalid monetary amount `{raw}`"))?
        .checked_mul(100)
        .ok_or_else(|| format!("monetary amount `{raw}` overflows safe integer range"))?;
    units_minor
        .checked_add(frac_minor)
        .ok_or_else(|| format!("monetary amount `{raw}` overflows safe integer range"))
}

fn parse_currency(raw: &str) -> Result<Currency, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "CNY" | "RMB" => Ok(Currency::Cny),
        "USD" => Ok(Currency::Usd),
        other => Err(format!(
            "unsupported currency `{other}`: expected CNY or USD"
        )),
    }
}

fn fmt_money(currency: Currency, minor: i128) -> String {
    let sign = if minor < 0 { "-" } else { "" };
    let abs = minor.unsigned_abs();
    let symbol = match currency {
        Currency::Cny => "¥",
        Currency::Usd => "$",
    };
    format!("{sign}{symbol}{}.{:02}", abs / 100, abs % 100)
}

fn fmt_utc_date(ts: Option<u64>, lang: &str) -> String {
    match ts {
        None => {
            if lang == "en" {
                "Perpetual".to_owned()
            } else {
                "永久".to_owned()
            }
        }
        Some(secs) => DateTime::from_timestamp(secs as i64, 0)
            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_else(|| secs.to_string()),
    }
}

fn tier_display_name(tier: CommercialTier) -> &'static str {
    match tier {
        CommercialTier::Lab => "ToFu Studio Research Lab",
        CommercialTier::Enterprise => "ToFu Studio Enterprise",
        CommercialTier::Pro => "ToFu Studio Pro",
        CommercialTier::Community => "ToFu Studio Community",
        CommercialTier::SelfHosted => "ToFu Studio Self-Hosted",
    }
}

pub fn build_delivery_message(record: &IssuedLicenseRecord, lang: &str) -> String {
    let tier_name = tier_display_name(record.tier);
    let expires = fmt_utc_date(record.expires_at, lang);
    if lang.eq_ignore_ascii_case("en") {
        let greeting = match record.display_name.as_deref() {
            Some(name) if !name.is_empty() => format!("Hi {name},"),
            _ => "Hi,".to_owned(),
        };
        [
            greeting,
            String::new(),
            format!(
                "Thank you for supporting ToFu Studio! Here is your signed offline Ed25519 license for {tier_name}:"
            ),
            String::new(),
            record.token.clone(),
            String::new(),
            "How to activate (works 100% offline):".to_owned(),
            "1. Open ToFu Studio -> Settings -> Edition & License.".to_owned(),
            "2. Paste the license token above and click \"Activate Offline License\".".to_owned(),
            format!(
                "3. Seats: {} | License ID: {} | Valid until: {expires}",
                record.seats, record.license_id
            ),
            String::new(),
            "Reply anytime if you need help pairing devices or deploying on a lab server!"
                .to_owned(),
        ]
        .join("\n")
    } else {
        let greeting = match record.display_name.as_deref() {
            Some(name) if !name.is_empty() => format!("{name} 你好："),
            _ => "你好：".to_owned(),
        };
        [
            greeting,
            String::new(),
            format!(
                "感谢支持 ToFu Studio！以下是你的 {tier_name} 离线 Ed25519 授权码（本地验签，断网也可用）："
            ),
            String::new(),
            record.token.clone(),
            String::new(),
            "激活步骤：".to_owned(),
            "1. 打开 ToFu Studio → 左下角「设置」→「版本与授权」；".to_owned(),
            "2. 将上方授权码完整粘贴到激活框并点击「激活离线授权」，核对版本和到期日期；"
                .to_owned(),
            format!(
                "3. 席位：{} | 证书号：{} | 有效期至：{expires}",
                record.seats, record.license_id
            ),
            String::new(),
            "部署或使用中有任何问题随时直接找我！".to_owned(),
        ]
        .join("\n")
    }
}

fn csv_cell(raw: &str) -> String {
    let trimmed = raw.trim_start();
    let prefixed = matches!(trimmed.as_bytes().first(), Some(b'=' | b'+' | b'@' | b'-'));
    let escaped = raw.replace('"', "\"\"");
    if prefixed {
        format!("\"'{escaped}\"")
    } else {
        format!("\"{escaped}\"")
    }
}

/// Export a code-pool CSV (matches `buildCsvExport` in `frontend/src/admin/studio-console.ts`).
/// Contains bearer license tokens — callers must store with private permissions (`0o600`).
pub fn build_code_pool_csv(records: &[IssuedLicenseRecord]) -> String {
    let mut lines = Vec::with_capacity(records.len() + 1);
    lines.push(
        "license_id,tier,seats,owner_user_id,billing_email,order_ref,expires_at,token".to_owned(),
    );
    for r in records {
        let row = [
            csv_cell(&r.license_id),
            csv_cell(r.tier.as_str()),
            csv_cell(&r.seats.to_string()),
            csv_cell(&r.owner_user_id),
            csv_cell(r.billing_email.as_deref().unwrap_or("")),
            csv_cell(r.order_ref.as_deref().unwrap_or("")),
            csv_cell(&r.expires_at.map(|v| v.to_string()).unwrap_or_default()),
            csv_cell(&r.token),
        ]
        .join(",");
        lines.push(row);
    }
    lines.join("\n") + "\n"
}

/// Export a paid-order reconciliation CSV without bearer license tokens
/// (matches `buildSalesCsv` in `frontend/src/admin/studio-console.ts`).
pub fn build_sales_csv(records: &[IssuedLicenseRecord]) -> String {
    let mut lines = Vec::new();
    lines.push(
        "order_ref,source,issued_at_unix,tier,seats,currency,amount_minor,cost_minor,revoked,expires_at_unix,delivered_at_unix,refunded_at_unix,renewed_from"
            .to_owned(),
    );
    for r in records {
        let Some(payment) = &r.payment else {
            continue;
        };
        let source = match r.payment_source {
            Some(PaymentSource::Afdian) => "afdian",
            Some(PaymentSource::Manual) | None => "manual",
        };
        let currency = match payment.currency {
            Currency::Cny => "CNY",
            Currency::Usd => "USD",
        };
        let row = [
            csv_cell(r.order_ref.as_deref().unwrap_or("")),
            csv_cell(source),
            csv_cell(&r.issued_at.to_string()),
            csv_cell(r.tier.as_str()),
            csv_cell(&r.seats.to_string()),
            csv_cell(currency),
            csv_cell(&payment.amount_minor.to_string()),
            csv_cell(
                &payment
                    .cost_minor
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
            ),
            csv_cell(if r.revoked { "true" } else { "false" }),
            csv_cell(&r.expires_at.map(|v| v.to_string()).unwrap_or_default()),
            csv_cell(&r.delivered_at.map(|v| v.to_string()).unwrap_or_default()),
            csv_cell(&r.refunded_at.map(|v| v.to_string()).unwrap_or_default()),
            csv_cell(r.renewed_from.as_deref().unwrap_or("")),
        ]
        .join(",");
        lines.push(row);
    }
    lines.join("\n") + "\n"
}

fn require_issuer_capable_binary() -> Result<(), String> {
    if distribution::is_embedded_commercial() || !distribution::public_keys().is_empty() {
        return Err(
            "issuer operations are disabled on verification-only commercial builds (TOFU_DISTRIBUTION_PUBLIC_KEYS / TOFU_LICENSE_PUBLIC_KEYS is set); use a source-built operator CLI for issuing licenses"
                .to_owned(),
        );
    }
    Ok(())
}

fn summarize_currency(
    issued: &[IssuedLicenseRecord],
    currency: Currency,
) -> (usize, i128, i128, i128, usize) {
    let mut orders = 0usize;
    let mut gross = 0i128;
    let mut refunded = 0i128;
    let mut cost = 0i128;
    let mut missing_cost = 0usize;
    for r in issued {
        if let Some(p) = &r.payment {
            if p.currency == currency {
                orders += 1;
                gross += i128::from(p.amount_minor);
                if r.refunded_at.is_some() {
                    refunded += i128::from(p.amount_minor);
                }
                match p.cost_minor {
                    Some(c) => cost += i128::from(c),
                    None => missing_cost += 1,
                }
            }
        }
    }
    (orders, gross, refunded, cost, missing_cost)
}

fn is_pending_delivery(r: &IssuedLicenseRecord, now: u64) -> bool {
    r.payment.is_some()
        && !r.revoked
        && r.refunded_at.is_none()
        && r.delivered_at.is_none()
        && r.expires_at.is_none_or(|exp| now < exp)
}

fn print_usage() {
    println!(
        "\
Usage: tofu license <ACTION> [OPTIONS]

Offline commercial license issuer, ledger manager, and Ed25519 verifier.
Shares the exact same `<vault>/licensing/` files and lock as `/admin#subscriptions`.

Actions:
  init        Initialize (or --rotate) the Ed25519 issuer keypair in the private vault
  status      Show issuer key, TOFU_DISTRIBUTION_PUBLIC_KEYS value, build fingerprint & revenue
  mint        Issue one license or a CSV code pool (supports --preset and --message zh|en)
  renew       Extend an existing paid license from max(old_expires_at, now)
  deliver     Record delivery timestamp for a paid license
  refund      Record full refund and permanently revoke a paid license
  revoke      Revoke a license ID in revoked.json
  unrevoke    Restore a non-refunded revoked license ID
  list        List issued licenses (--filter all|pending|delivered|expiring|refunded|revoked)
  export-csv  Export paid-order reconciliation CSV (excludes bearer tokens)
  verify      Verify an offline license token against embedded, vault, or explicit public keys
  build-info  Report whether this binary embeds commercial verification public keys

Common options:
  --vault DIR   Issuer vault root (default: $TOFU_ISSUER_DIR or ~/.tofu-issuer)
  --json        Emit structured JSON
  -h, --help    Show help

Presets for `mint`:
  early-bird   Pro 1 seat, 365 days    |  pro-annual   Pro 1 seat, 365 days
  pro-monthly  Pro 1 seat, 30 days     |  pro-student  Pro 1 seat, 365 days
  lab          Lab 25 seats, 365 days  |  department   Lab 100 seats, 365 days
  lab-pilot    Lab 25 seats, 14 days   |  enterprise   Enterprise 50 seats, 365 days

Examples:
  tofu license init
  tofu license mint --preset early-bird --order WX-20261224-01 --currency CNY --amount 199 --name \"张同学\" --message zh
  tofu license mint --preset early-bird --order CREEM-9041 --currency USD --amount 99 --email user@example.com --message en
  tofu license mint --preset lab-pilot --name \"NLP Lab\" --message zh
  tofu license verify tofu.license.v1.<payload>.<sig>"
    );
}

fn take_arg<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn run_inner(args: &[String], now: u64) -> Result<(i32, String), String> {
    let Some(action) = args.first().map(String::as_str) else {
        print_usage();
        return Ok((2, String::new()));
    };
    if matches!(action, "-h" | "--help" | "help") {
        print_usage();
        return Ok((0, String::new()));
    }
    let rest = &args[1..];
    match action {
        "build-info" => cmd_build_info(rest),
        "verify" => cmd_verify(rest, now),
        "init" => cmd_init(rest, now),
        "status" => cmd_status(rest, now),
        "mint" => cmd_mint(rest, now),
        "renew" => cmd_renew(rest, now),
        "deliver" => cmd_fulfill(rest, Action::Delivered, now),
        "refund" => cmd_fulfill(rest, Action::Refunded, now),
        "revoke" => cmd_set_revoked(rest, true, now),
        "unrevoke" => cmd_set_revoked(rest, false, now),
        "list" | "ls" => cmd_list(rest, now),
        "export-csv" => cmd_export_csv(rest, now),
        other => Err(format!(
            "unknown `tofu license` action `{other}` (run `tofu license --help`)"
        )),
    }
}

fn cmd_build_info(args: &[String]) -> Result<(i32, String), String> {
    let mut json_out = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json_out = true,
            "-h" | "--help" => {
                return Ok((0, "Usage: tofu license build-info [--json]\n".to_owned()));
            }
            other => return Err(format!("unknown option `{other}` for `build-info`")),
        }
    }
    let embedded = distribution::embedded_public_keys();
    let effective = distribution::public_keys();
    let verification = distribution::verification(&effective);
    let mode = if !embedded.is_empty() {
        "commercial"
    } else if !effective.is_empty() {
        "runtime"
    } else {
        "unrestricted"
    };
    if json_out {
        let payload = json!({
            "mode": mode,
            "commercial_embedded": distribution::is_embedded_commercial(),
            "verification": verification,
            "embedded_public_keys": embedded,
            "effective_public_keys_count": effective.len(),
        });
        Ok((
            0,
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())? + "\n",
        ))
    } else {
        Ok((
            0,
            format!(
                "mode: {mode}\nverification: {verification}\nembedded_keys: {}\n",
                embedded.len()
            ),
        ))
    }
}

fn cmd_init(args: &[String], now: u64) -> Result<(i32, String), String> {
    require_issuer_capable_binary()?;
    let mut vault: Option<PathBuf> = None;
    let mut rotate = false;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => vault = Some(PathBuf::from(take_arg(args, &mut i, "--vault")?)),
            "--rotate" => rotate = true,
            "--json" => json_out = true,
            "-h" | "--help" => {
                return Ok((
                    0,
                    "Usage: tofu license init [--vault DIR] [--rotate] [--json]\n".to_owned(),
                ));
            }
            other => return Err(format!("unknown option `{other}` for `init`")),
        }
        i += 1;
    }
    let vault_dir = match vault {
        Some(v) => v,
        None => default_vault_dir()?,
    };
    ensure_private_vault_dirs(&vault_dir)?;
    let store = LicenseStore::new(&vault_dir, vec![]);
    let summary = store
        .init_issuer_key(rotate, now)
        .map_err(|e| e.to_string())?;
    let overview = store.admin_overview(now).map_err(|e| e.to_string())?;
    let (status_label, expected_verification) = overview.verification_check();
    let dist_env = overview.trusted_public_keys.join(",");

    if json_out {
        let payload = json!({
            "vault": vault_dir.to_string_lossy(),
            "rotated": rotate,
            "issuer": summary,
            "status": status_label,
            "trusted_public_keys": overview.trusted_public_keys,
            "distribution_env": format!("TOFU_DISTRIBUTION_PUBLIC_KEYS={dist_env}"),
            "expected_verification": expected_verification,
        });
        return Ok((
            0,
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())? + "\n",
        ));
    }

    let action_desc = if rotate {
        "Rotated Ed25519 issuer keypair"
    } else {
        "Issuer Ed25519 keypair ready"
    };
    let expected = expected_verification.unwrap_or_else(|| "invalid".to_owned());
    Ok((
        0,
        format!(
            "{action_desc}\n\
             vault:                  {}\n\
             key_id:                 {}\n\
             public_key:             {}\n\
             expected_verification:  {expected}\n\n\
             1) Encrypt & back up:   {}/licensing/\n\
             2) Commercial builds / GitHub Repository Variable:\n\
                TOFU_DISTRIBUTION_PUBLIC_KEYS={dist_env}\n",
            vault_dir.display(),
            summary.key_id,
            summary.public_key_b64,
            vault_dir.display(),
        ),
    ))
}

fn cmd_status(args: &[String], now: u64) -> Result<(i32, String), String> {
    require_issuer_capable_binary()?;
    let mut vault: Option<PathBuf> = None;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => vault = Some(PathBuf::from(take_arg(args, &mut i, "--vault")?)),
            "--json" => json_out = true,
            "-h" | "--help" => {
                return Ok((
                    0,
                    "Usage: tofu license status [--vault DIR] [--json]\n".to_owned(),
                ));
            }
            other => return Err(format!("unknown option `{other}` for `status`")),
        }
        i += 1;
    }
    let vault_dir = match vault {
        Some(v) => v,
        None => default_vault_dir()?,
    };
    let store = LicenseStore::new(&vault_dir, vec![]);
    let overview = store.admin_overview(now).map_err(|e| e.to_string())?;
    let (status_label, expected_verification) = overview.verification_check();
    let pending = overview
        .issued
        .iter()
        .filter(|r| is_pending_delivery(r, now))
        .count();
    let (cny_orders, cny_gross, cny_ref, cny_cost, cny_missing) =
        summarize_currency(&overview.issued, Currency::Cny);
    let (usd_orders, usd_gross, usd_ref, usd_cost, usd_missing) =
        summarize_currency(&overview.issued, Currency::Usd);
    let dist_env = overview.trusted_public_keys.join(",");

    if json_out {
        let payload = json!({
            "vault": vault_dir.to_string_lossy(),
            "issuer_status": status_label,
            "issuer": overview.issuer,
            "trusted_public_keys": overview.trusted_public_keys,
            "distribution_env": if dist_env.is_empty() { Value::Null } else { json!(format!("TOFU_DISTRIBUTION_PUBLIC_KEYS={dist_env}")) },
            "expected_verification": expected_verification,
            "stats": overview.stats,
            "pending_deliveries": pending,
            "receipts": {
                "CNY": {
                    "orders": cny_orders,
                    "gross_minor": cny_gross,
                    "refunded_minor": cny_ref,
                    "net_minor": cny_gross - cny_ref,
                    "cost_minor": cny_cost,
                    "missing_cost_orders": cny_missing,
                },
                "USD": {
                    "orders": usd_orders,
                    "gross_minor": usd_gross,
                    "refunded_minor": usd_ref,
                    "net_minor": usd_gross - usd_ref,
                    "cost_minor": usd_cost,
                    "missing_cost_orders": usd_missing,
                },
            },
        });
        return Ok((
            0,
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())? + "\n",
        ));
    }

    let mut out = String::new();
    out.push_str(&format!("vault:                 {}\n", vault_dir.display()));
    out.push_str(&format!("issuer_status:         {status_label}\n"));
    if let Some(issuer) = &overview.issuer {
        out.push_str(&format!("key_id:                {}\n", issuer.key_id));
        out.push_str(&format!(
            "expected_verification: {}\n",
            expected_verification.as_deref().unwrap_or("none")
        ));
        out.push_str(&format!(
            "distribution_env:      TOFU_DISTRIBUTION_PUBLIC_KEYS={dist_env}\n"
        ));
    } else {
        out.push_str("hint:                  run `tofu license init` to generate your Ed25519 issuer keypair\n");
    }
    out.push_str(&format!(
        "licenses:              total={} active(pro={}, lab={}, enterprise={}) pending_delivery={} revoked={}\n",
        overview.stats.total_issued,
        overview.stats.active_pro,
        overview.stats.active_lab,
        overview.stats.active_enterprise,
        pending,
        overview.stats.revoked_count,
    ));
    out.push_str(&format!(
        "receipts CNY:          {} orders | net {} (gross {}, refunded {})\n",
        cny_orders,
        fmt_money(Currency::Cny, cny_gross - cny_ref),
        fmt_money(Currency::Cny, cny_gross),
        fmt_money(Currency::Cny, cny_ref),
    ));
    out.push_str(&format!(
        "receipts USD:          {} orders | net {} (gross {}, refunded {})\n",
        usd_orders,
        fmt_money(Currency::Usd, usd_gross - usd_ref),
        fmt_money(Currency::Usd, usd_gross),
        fmt_money(Currency::Usd, usd_ref),
    ));
    Ok((0, out))
}

fn cmd_mint(args: &[String], now: u64) -> Result<(i32, String), String> {
    require_issuer_capable_binary()?;
    let mut vault: Option<PathBuf> = None;
    let mut preset: Option<Preset> = None;
    let mut tier: Option<CommercialTier> = None;
    let mut owner_prefix: Option<String> = None;
    let mut tenant_id: Option<String> = None;
    let mut display_name: Option<String> = None;
    let mut billing_email: Option<String> = None;
    let mut seats: Option<u32> = None;
    let mut max_devices: Option<u32> = None;
    let mut days: Option<u64> = None;
    let mut grace_days: u64 = 0;
    let mut order_ref: Option<String> = None;
    let mut note: Option<String> = None;
    let mut count: usize = 1;
    let mut currency: Option<Currency> = None;
    let mut amount_minor: Option<u64> = None;
    let mut cost_minor: Option<u64> = None;
    let mut out_csv: Option<PathBuf> = None;
    let mut message_lang: Option<String> = None;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => vault = Some(PathBuf::from(take_arg(args, &mut i, "--vault")?)),
            "--preset" => {
                let raw = take_arg(args, &mut i, "--preset")?;
                preset = Some(find_preset(raw).ok_or_else(|| {
                    format!(
                        "unknown preset `{raw}` (expected early-bird|pro-annual|pro-monthly|pro-student|lab|department|lab-pilot|enterprise)"
                    )
                })?);
            }
            "--tier" => {
                let raw = take_arg(args, &mut i, "--tier")?;
                tier = Some(CommercialTier::from_str(raw).map_err(|e| e.to_string())?);
            }
            "--owner-prefix" => {
                owner_prefix = Some(take_arg(args, &mut i, "--owner-prefix")?.to_owned());
            }
            "--tenant" => tenant_id = Some(take_arg(args, &mut i, "--tenant")?.to_owned()),
            "--name" => display_name = Some(take_arg(args, &mut i, "--name")?.to_owned()),
            "--email" => billing_email = Some(take_arg(args, &mut i, "--email")?.to_owned()),
            "--seats" => {
                let raw = take_arg(args, &mut i, "--seats")?;
                seats = Some(
                    raw.parse::<u32>()
                        .map_err(|_| format!("invalid --seats `{raw}`"))?,
                );
            }
            "--max-devices" => {
                let raw = take_arg(args, &mut i, "--max-devices")?;
                max_devices = Some(
                    raw.parse::<u32>()
                        .map_err(|_| format!("invalid --max-devices `{raw}`"))?,
                );
            }
            "--days" => {
                let raw = take_arg(args, &mut i, "--days")?;
                days = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("invalid --days `{raw}`"))?,
                );
            }
            "--grace-days" => {
                let raw = take_arg(args, &mut i, "--grace-days")?;
                grace_days = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --grace-days `{raw}`"))?;
            }
            "--order" => order_ref = Some(take_arg(args, &mut i, "--order")?.to_owned()),
            "--note" => note = Some(take_arg(args, &mut i, "--note")?.to_owned()),
            "--count" => {
                let raw = take_arg(args, &mut i, "--count")?;
                count = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --count `{raw}`"))?;
            }
            "--currency" => {
                let raw = take_arg(args, &mut i, "--currency")?;
                currency = Some(parse_currency(raw)?);
            }
            "--amount" => {
                let raw = take_arg(args, &mut i, "--amount")?;
                amount_minor = Some(parse_minor_units(raw)?);
            }
            "--cost" => {
                let raw = take_arg(args, &mut i, "--cost")?;
                cost_minor = Some(parse_minor_units(raw)?);
            }
            "--out" => out_csv = Some(PathBuf::from(take_arg(args, &mut i, "--out")?)),
            "--message" => {
                let raw = take_arg(args, &mut i, "--message")?.to_ascii_lowercase();
                if !matches!(raw.as_str(), "zh" | "en") {
                    return Err("--message must be `zh` or `en`".to_owned());
                }
                message_lang = Some(raw);
            }
            "--json" => json_out = true,
            "-h" | "--help" => {
                return Ok((
                    0,
                    "Usage: tofu license mint [--preset NAME | --tier pro|lab|enterprise] [--order REF --currency CNY|USD --amount N [--cost N]] [--name STR] [--email STR] [--seats N] [--days N] [--grace-days N] [--max-devices N] [--tenant ID] [--owner-prefix STR] [--note STR] [--count 1..100] [--out FILE.csv] [--message zh|en] [--vault DIR] [--json]\n".to_owned(),
                ));
            }
            other => return Err(format!("unknown option `{other}` for `mint`")),
        }
        i += 1;
    }

    let resolved_tier = tier
        .or_else(|| preset.map(|p| p.tier))
        .ok_or_else(|| "specify --preset <NAME> or --tier <pro|lab|enterprise>".to_owned())?;
    let resolved_seats = seats.or_else(|| preset.map(|p| p.seats));
    let resolved_days = match days {
        Some(0) => None,
        Some(d) => Some(d),
        None => preset.map(|p| p.days),
    };
    let resolved_prefix = owner_prefix
        .or_else(|| preset.map(|p| p.owner_prefix.to_owned()))
        .unwrap_or_else(|| "customer".to_owned());
    let resolved_note = note.or_else(|| preset.map(|p| p.note.to_owned()));

    let payment = if currency.is_some() || amount_minor.is_some() || cost_minor.is_some() {
        let cur = currency.ok_or("--currency is required when recording a payment")?;
        let amt = amount_minor.ok_or("--amount is required when recording a payment")?;
        if amt == 0 {
            return Err(
                "--amount must be greater than 0 (omit payment flags for unpaid trials or pools)"
                    .to_owned(),
            );
        }
        Some(Payment {
            currency: cur,
            amount_minor: amt,
            cost_minor,
        })
    } else {
        None
    };

    let vault_dir = match vault {
        Some(v) => v,
        None => default_vault_dir()?,
    };
    let store = LicenseStore::new(&vault_dir, vec![]);
    let req = AdminMintRequest {
        payment,
        payment_source: PaymentSource::Manual,
        tier: resolved_tier,
        owner_prefix: resolved_prefix,
        tenant_id,
        display_name,
        billing_email,
        seats: resolved_seats,
        max_devices,
        days: resolved_days,
        grace_days: Some(grace_days),
        order_ref,
        note: resolved_note,
        count: Some(count),
    };
    let result = store.admin_mint(req, now).map_err(|e| e.to_string())?;

    if let Some(csv_path) = &out_csv {
        let csv = build_code_pool_csv(&result.minted);
        tofu_bytes_util::fs_safe::write_file_atomic_private(csv_path, csv.as_bytes())
            .map_err(|e| format!("failed to write code pool CSV {}: {e}", csv_path.display()))?;
    }

    if json_out {
        let mut payload = serde_json::to_value(&result).map_err(|e| e.to_string())?;
        if let Some(lang) = &message_lang {
            if let Some(first) = result.minted.first() {
                payload["delivery_message"] = json!(build_delivery_message(first, lang));
            }
        }
        if let Some(csv_path) = &out_csv {
            payload["csv_path"] = json!(csv_path.to_string_lossy());
        }
        return Ok((
            0,
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())? + "\n",
        ));
    }

    let mut out = String::new();
    out.push_str(&format!(
        "Minted {} license(s) with key_id={}\n",
        result.minted.len(),
        result.key_id
    ));
    if result.minted.len() > 1 && resolved_days.is_some() {
        out.push_str(
            "note: pre-minted timed licenses start counting from issuance time; prefer mint-on-payment for annual passes.\n",
        );
    }
    if let Some(csv_path) = &out_csv {
        out.push_str(&format!(
            "wrote private CSV code pool (0600): {}\n",
            csv_path.display()
        ));
    }
    if let Some(lang) = &message_lang {
        if let Some(first) = result.minted.first() {
            out.push_str("\n--- Customer Delivery Message ---\n");
            out.push_str(&build_delivery_message(first, lang));
            out.push_str("\n---------------------------------\n");
        }
    } else {
        for rec in &result.minted {
            out.push_str(&format!(
                "\nlicense_id: {}\ntier:       {} (seats={})\nexpires:    {}\ntoken:      {}\n",
                rec.license_id,
                rec.tier,
                rec.seats,
                fmt_utc_date(rec.expires_at, "en"),
                rec.token
            ));
        }
    }
    Ok((0, out))
}

fn cmd_renew(args: &[String], now: u64) -> Result<(i32, String), String> {
    require_issuer_capable_binary()?;
    let mut vault: Option<PathBuf> = None;
    let mut license_id: Option<String> = None;
    let mut order_ref: Option<String> = None;
    let mut currency: Option<Currency> = None;
    let mut amount_minor: Option<u64> = None;
    let mut cost_minor: Option<u64> = None;
    let mut days: Option<u64> = None;
    let mut grace_days: u64 = 0;
    let mut note: Option<String> = None;
    let mut message_lang: Option<String> = None;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => vault = Some(PathBuf::from(take_arg(args, &mut i, "--vault")?)),
            "--order" => order_ref = Some(take_arg(args, &mut i, "--order")?.to_owned()),
            "--currency" => currency = Some(parse_currency(take_arg(args, &mut i, "--currency")?)?),
            "--amount" => {
                amount_minor = Some(parse_minor_units(take_arg(args, &mut i, "--amount")?)?);
            }
            "--cost" => cost_minor = Some(parse_minor_units(take_arg(args, &mut i, "--cost")?)?),
            "--days" => {
                let raw = take_arg(args, &mut i, "--days")?;
                days = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("invalid --days `{raw}`"))?,
                );
            }
            "--grace-days" => {
                let raw = take_arg(args, &mut i, "--grace-days")?;
                grace_days = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --grace-days `{raw}`"))?;
            }
            "--note" => note = Some(take_arg(args, &mut i, "--note")?.to_owned()),
            "--message" => {
                let raw = take_arg(args, &mut i, "--message")?.to_ascii_lowercase();
                if !matches!(raw.as_str(), "zh" | "en") {
                    return Err("--message must be `zh` or `en`".to_owned());
                }
                message_lang = Some(raw);
            }
            "--json" => json_out = true,
            "-h" | "--help" => {
                return Ok((
                    0,
                    "Usage: tofu license renew <LICENSE_ID> --order REF --currency CNY|USD --amount N --days N [--cost N] [--grace-days N] [--note STR] [--message zh|en] [--vault DIR] [--json]\n".to_owned(),
                ));
            }
            other if !other.starts_with('-') && license_id.is_none() => {
                license_id = Some(other.to_owned());
            }
            other => return Err(format!("unknown option `{other}` for `renew`")),
        }
        i += 1;
    }

    let prev_id = license_id.ok_or_else(|| "missing <LICENSE_ID> to renew".to_owned())?;
    let order = order_ref.ok_or_else(|| "--order is required for renewal".to_owned())?;
    let cur = currency.ok_or_else(|| "--currency is required for renewal".to_owned())?;
    let amt = amount_minor.ok_or_else(|| "--amount is required for renewal".to_owned())?;
    let term_days = days
        .filter(|d| *d > 0)
        .ok_or_else(|| "--days must be a positive integer for renewal".to_owned())?;

    let vault_dir = match vault {
        Some(v) => v,
        None => default_vault_dir()?,
    };
    let store = LicenseStore::new(&vault_dir, vec![]);
    let overview = store.admin_overview(now).map_err(|e| e.to_string())?;
    let prior = overview
        .issued
        .iter()
        .find(|r| r.license_id == prev_id)
        .ok_or_else(|| format!("unknown prior license_id `{prev_id}`"))?;

    let req = AdminMintRequest {
        payment: Some(Payment {
            currency: cur,
            amount_minor: amt,
            cost_minor,
        }),
        payment_source: PaymentSource::Manual,
        tier: prior.tier,
        owner_prefix: prior.owner_user_id.clone(),
        tenant_id: prior.tenant_id.clone(),
        display_name: prior.display_name.clone(),
        billing_email: prior.billing_email.clone(),
        seats: Some(prior.seats),
        max_devices: prior.max_devices,
        days: Some(term_days),
        grace_days: Some(grace_days),
        order_ref: Some(order),
        note,
        count: Some(1),
    };
    let result = store
        .admin_mint_with_renewal(req, Some(&prev_id), now)
        .map_err(|e| e.to_string())?;

    if json_out {
        let mut payload = serde_json::to_value(&result).map_err(|e| e.to_string())?;
        if let Some(lang) = &message_lang {
            if let Some(first) = result.minted.first() {
                payload["delivery_message"] = json!(build_delivery_message(first, lang));
            }
        }
        return Ok((
            0,
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())? + "\n",
        ));
    }

    let rec = &result.minted[0];
    let mut out = format!(
        "Renewed {prev_id} -> {}\ntier:    {} (seats={})\nexpires: {}\ntoken:   {}\n",
        rec.license_id,
        rec.tier,
        rec.seats,
        fmt_utc_date(rec.expires_at, "en"),
        rec.token
    );
    if let Some(lang) = &message_lang {
        out.push_str("\n--- Customer Delivery Message ---\n");
        out.push_str(&build_delivery_message(rec, lang));
        out.push_str("\n---------------------------------\n");
    }
    Ok((0, out))
}

fn cmd_fulfill(args: &[String], action: Action, now: u64) -> Result<(i32, String), String> {
    require_issuer_capable_binary()?;
    let label = match action {
        Action::Delivered => "deliver",
        Action::Refunded => "refund",
    };
    let mut vault: Option<PathBuf> = None;
    let mut license_id: Option<String> = None;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => vault = Some(PathBuf::from(take_arg(args, &mut i, "--vault")?)),
            "--json" => json_out = true,
            "-h" | "--help" => {
                return Ok((
                    0,
                    format!("Usage: tofu license {label} <LICENSE_ID> [--vault DIR] [--json]\n"),
                ));
            }
            other if !other.starts_with('-') && license_id.is_none() => {
                license_id = Some(other.to_owned());
            }
            other => return Err(format!("unknown option `{other}` for `{label}`")),
        }
        i += 1;
    }
    let id = license_id.ok_or_else(|| format!("missing <LICENSE_ID> for `{label}`"))?;
    let vault_dir = match vault {
        Some(v) => v,
        None => default_vault_dir()?,
    };
    let store = LicenseStore::new(&vault_dir, vec![]);
    let overview = store
        .confirm_fulfillment(&id, action, now)
        .map_err(|e| e.to_string())?;
    let updated = overview.issued.iter().find(|r| r.license_id == id);
    if json_out {
        return Ok((
            0,
            serde_json::to_string_pretty(&json!({
                "action": label,
                "license_id": id,
                "record": updated,
            }))
            .map_err(|e| e.to_string())?
                + "\n",
        ));
    }
    let msg = match action {
        Action::Delivered => format!("Recorded delivery for {id}.\n"),
        Action::Refunded => format!(
            "Recorded full refund and permanently revoked {id}. Sync revoked.json to any online member service.\n"
        ),
    };
    Ok((0, msg))
}

fn cmd_set_revoked(args: &[String], revoked: bool, now: u64) -> Result<(i32, String), String> {
    require_issuer_capable_binary()?;
    let label = if revoked { "revoke" } else { "unrevoke" };
    let mut vault: Option<PathBuf> = None;
    let mut license_id: Option<String> = None;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => vault = Some(PathBuf::from(take_arg(args, &mut i, "--vault")?)),
            "--json" => json_out = true,
            "-h" | "--help" => {
                return Ok((
                    0,
                    format!("Usage: tofu license {label} <LICENSE_ID> [--vault DIR] [--json]\n"),
                ));
            }
            other if !other.starts_with('-') && license_id.is_none() => {
                license_id = Some(other.to_owned());
            }
            other => return Err(format!("unknown option `{other}` for `{label}`")),
        }
        i += 1;
    }
    let id = license_id.ok_or_else(|| format!("missing <LICENSE_ID> for `{label}`"))?;
    let vault_dir = match vault {
        Some(v) => v,
        None => default_vault_dir()?,
    };
    let store = LicenseStore::new(&vault_dir, vec![]);
    let overview = store
        .admin_set_revoked(&id, revoked, now)
        .map_err(|e| e.to_string())?;
    if json_out {
        return Ok((
            0,
            serde_json::to_string_pretty(&json!({
                "action": label,
                "license_id": id,
                "revoked_count": overview.stats.revoked_count,
            }))
            .map_err(|e| e.to_string())?
                + "\n",
        ));
    }
    Ok((
        0,
        if revoked {
            format!("Revoked {id}.\n")
        } else {
            format!("Restored {id}.\n")
        },
    ))
}

fn matches_filter(r: &IssuedLicenseRecord, filter: &str, now: u64) -> bool {
    const EXPIRING_SOON_SECS: u64 = 30 * 86_400;
    match filter {
        "all" => true,
        "pending" => is_pending_delivery(r, now),
        "delivered" => r.delivered_at.is_some() && !r.revoked && r.refunded_at.is_none(),
        "expiring" => {
            !r.revoked
                && r.refunded_at.is_none()
                && r.expires_at
                    .is_some_and(|exp| exp <= now.saturating_add(EXPIRING_SOON_SECS))
        }
        "refunded" => r.refunded_at.is_some(),
        "revoked" => r.revoked,
        _ => false,
    }
}

fn cmd_list(args: &[String], now: u64) -> Result<(i32, String), String> {
    require_issuer_capable_binary()?;
    let mut vault: Option<PathBuf> = None;
    let mut filter = "all".to_owned();
    let mut search: Option<String> = None;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => vault = Some(PathBuf::from(take_arg(args, &mut i, "--vault")?)),
            "--filter" => {
                filter = take_arg(args, &mut i, "--filter")?.to_ascii_lowercase();
                if !matches!(
                    filter.as_str(),
                    "all" | "pending" | "delivered" | "expiring" | "refunded" | "revoked"
                ) {
                    return Err(format!(
                        "invalid --filter `{filter}` (expected all|pending|delivered|expiring|refunded|revoked)"
                    ));
                }
            }
            "--search" => search = Some(take_arg(args, &mut i, "--search")?.to_ascii_lowercase()),
            "--json" => json_out = true,
            "-h" | "--help" => {
                return Ok((
                    0,
                    "Usage: tofu license list [--filter all|pending|delivered|expiring|refunded|revoked] [--search STR] [--vault DIR] [--json]\n".to_owned(),
                ));
            }
            other => return Err(format!("unknown option `{other}` for `list`")),
        }
        i += 1;
    }
    let vault_dir = match vault {
        Some(v) => v,
        None => default_vault_dir()?,
    };
    let store = LicenseStore::new(&vault_dir, vec![]);
    let overview: AdminOverview = store.admin_overview(now).map_err(|e| e.to_string())?;
    let items: Vec<&IssuedLicenseRecord> = overview
        .issued
        .iter()
        .filter(|r| matches_filter(r, &filter, now))
        .filter(|r| {
            let Some(q) = search.as_deref() else {
                return true;
            };
            r.license_id.to_ascii_lowercase().contains(q)
                || r.owner_user_id.to_ascii_lowercase().contains(q)
                || r.order_ref
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_lowercase().contains(q))
                || r.display_name
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_lowercase().contains(q))
                || r.billing_email
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_lowercase().contains(q))
        })
        .collect();

    if json_out {
        return Ok((
            0,
            serde_json::to_string_pretty(&json!({
                "count": items.len(),
                "filter": filter,
                "items": items,
            }))
            .map_err(|e| e.to_string())?
                + "\n",
        ));
    }

    if items.is_empty() {
        return Ok((0, "No matching licenses found.\n".to_owned()));
    }
    let mut out = String::new();
    for r in items {
        let state = if r.refunded_at.is_some() {
            "refunded"
        } else if r.revoked {
            "revoked"
        } else if r.expires_at.is_some_and(|exp| now >= exp) {
            "expired"
        } else if r.delivered_at.is_some() {
            "delivered"
        } else if r.payment.is_some() {
            "pending"
        } else {
            "unpaid"
        };
        let pay = r
            .payment
            .as_ref()
            .map(|p| fmt_money(p.currency, i128::from(p.amount_minor)))
            .unwrap_or_else(|| "-".to_owned());
        out.push_str(&format!(
            "{}\t{}\t{}\tseats={}\t{}\torder={}\texpires={}\t{}\n",
            r.license_id,
            r.tier,
            state,
            r.seats,
            pay,
            r.order_ref.as_deref().unwrap_or("-"),
            fmt_utc_date(r.expires_at, "en"),
            r.display_name
                .as_deref()
                .or(r.billing_email.as_deref())
                .unwrap_or(&r.owner_user_id),
        ));
    }
    Ok((0, out))
}

fn cmd_export_csv(args: &[String], now: u64) -> Result<(i32, String), String> {
    require_issuer_capable_binary()?;
    let mut vault: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => vault = Some(PathBuf::from(take_arg(args, &mut i, "--vault")?)),
            "--out" => out_path = Some(PathBuf::from(take_arg(args, &mut i, "--out")?)),
            "-h" | "--help" => {
                return Ok((
                    0,
                    "Usage: tofu license export-csv --out FILE.csv [--vault DIR]\n".to_owned(),
                ));
            }
            other => return Err(format!("unknown option `{other}` for `export-csv`")),
        }
        i += 1;
    }
    let path = out_path.ok_or_else(|| "--out FILE.csv is required".to_owned())?;
    let vault_dir = match vault {
        Some(v) => v,
        None => default_vault_dir()?,
    };
    let store = LicenseStore::new(&vault_dir, vec![]);
    let overview = store.admin_overview(now).map_err(|e| e.to_string())?;
    let csv = build_sales_csv(&overview.issued);
    tofu_bytes_util::fs_safe::write_file_atomic_private(&path, csv.as_bytes())
        .map_err(|e| format!("failed to write sales CSV {}: {e}", path.display()))?;
    let paid_count = overview
        .issued
        .iter()
        .filter(|r| r.payment.is_some())
        .count();
    Ok((
        0,
        format!(
            "Exported {paid_count} paid order(s) (no bearer tokens) to {}\n",
            path.display()
        ),
    ))
}

fn read_json_string_list(path: &Path) -> Result<Vec<String>, String> {
    let raw =
        fs::read_to_string(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    serde_json::from_str::<Vec<String>>(&raw)
        .map_err(|e| format!("invalid JSON string list in {}: {e}", path.display()))
}

fn cmd_verify(args: &[String], now: u64) -> Result<(i32, String), String> {
    let mut vault: Option<PathBuf> = None;
    let mut explicit_keys: Option<Vec<String>> = None;
    let mut revoked_file: Option<PathBuf> = None;
    let mut tenant: Option<String> = None;
    let mut token: Option<String> = None;
    let mut json_out = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--vault" => vault = Some(PathBuf::from(take_arg(args, &mut i, "--vault")?)),
            "--public-keys" => {
                let raw = take_arg(args, &mut i, "--public-keys")?;
                explicit_keys = Some(
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect(),
                );
            }
            "--revoked-file" => {
                revoked_file = Some(PathBuf::from(take_arg(args, &mut i, "--revoked-file")?));
            }
            "--tenant" => tenant = Some(take_arg(args, &mut i, "--tenant")?.to_owned()),
            "--json" => json_out = true,
            "-h" | "--help" => {
                return Ok((
                    0,
                    "Usage: tofu license verify <TOKEN> [--public-keys K1,K2] [--vault DIR] [--revoked-file PATH] [--tenant ID] [--json]\n".to_owned(),
                ));
            }
            other if !other.starts_with('-') && token.is_none() => token = Some(other.to_owned()),
            other => return Err(format!("unknown option `{other}` for `verify`")),
        }
        i += 1;
    }
    let tok = token.ok_or_else(|| "missing <TOKEN> to verify".to_owned())?;

    let mut keys = match explicit_keys {
        Some(list) => list,
        None => {
            let embedded_or_env = distribution::public_keys();
            if !embedded_or_env.is_empty() && vault.is_none() {
                embedded_or_env
            } else {
                let dir = match &vault {
                    Some(v) => v.clone(),
                    None => default_vault_dir()?,
                };
                let pk_path = dir.join("licensing").join("public_keys.json");
                if pk_path.is_file() {
                    read_json_string_list(&pk_path)?
                } else {
                    embedded_or_env
                }
            }
        }
    };
    keys.retain(|k| !k.trim().is_empty());
    if keys.is_empty() {
        return Err(
            "no trusted public keys found; pass --public-keys <KEYS>, pass --vault <DIR>, or run on a commercial distribution binary"
                .to_owned(),
        );
    }

    let revoked: HashSet<String> = match revoked_file {
        Some(path) => read_json_string_list(&path)?.into_iter().collect(),
        None => {
            let candidate = vault
                .as_ref()
                .map(|v| v.join("licensing").join("revoked.json"))
                .or_else(|| {
                    default_vault_dir()
                        .ok()
                        .map(|v| v.join("licensing").join("revoked.json"))
                });
            match candidate {
                Some(path) if path.is_file() => read_json_string_list(&path)?.into_iter().collect(),
                _ => HashSet::new(),
            }
        }
    };

    let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let report = verify_and_evaluate_for_tenant(
        Some(&tok),
        &key_refs,
        &revoked,
        now,
        tenant.as_deref(),
        LicenseSubject::personal("cli_verify"),
    );
    let valid = matches!(
        report.status,
        LicenseStatus::Active | LicenseStatus::GracePeriod
    );
    let exit_code = if valid { 0 } else { 1 };

    if json_out {
        return Ok((
            exit_code,
            serde_json::to_string_pretty(&json!({
                "valid": valid,
                "report": report,
            }))
            .map_err(|e| e.to_string())?
                + "\n",
        ));
    }

    let mut out = String::new();
    out.push_str(&format!("valid:      {valid}\n"));
    out.push_str(&format!("status:     {:?}\n", report.status));
    out.push_str(&format!("tier:       {}\n", report.tier));
    if let Some(id) = &report.license_id {
        out.push_str(&format!("license_id: {id}\n"));
    }
    if let Some(kid) = &report.key_id {
        out.push_str(&format!("key_id:     {kid}\n"));
    }
    out.push_str(&format!("owner:      {}\n", report.subject.owner_user_id));
    if let Some(t) = &report.subject.tenant_id {
        out.push_str(&format!("tenant_id:  {t}\n"));
    }
    out.push_str(&format!("seats:      {}\n", report.seats));
    out.push_str(&format!(
        "expires_at: {}\n",
        fmt_utc_date(report.expires_at, "en")
    ));
    Ok((exit_code, out))
}

/// Entry point invoked by `tofu-server license <ARGS...>` (and `tofu license <ARGS...>`).
pub fn run(args: &[String]) -> u8 {
    match run_inner(args, now_unix()) {
        Ok((code, stdout)) => {
            if !stdout.is_empty() {
                print!("{stdout}");
            }
            code as u8
        }
        Err(err) => {
            eprintln!("tofu license: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn minor_units_parser_is_exact_and_rejects_malformed_inputs() {
        assert_eq!(parse_minor_units("199").unwrap(), 19_900);
        assert_eq!(parse_minor_units("199.5").unwrap(), 19_950);
        assert_eq!(parse_minor_units("199.05").unwrap(), 19_905);
        assert_eq!(parse_minor_units("0.01").unwrap(), 1);
        assert!(parse_minor_units("-1").is_err());
        assert!(parse_minor_units("199.001").is_err());
        assert!(parse_minor_units("").is_err());
        assert!(parse_minor_units("abc").is_err());
    }

    #[test]
    fn csv_cell_neutralizes_spreadsheet_formulas() {
        assert_eq!(csv_cell("=SUM(A1)"), "\"'=SUM(A1)\"");
        assert_eq!(csv_cell("+cmd"), "\"'+cmd\"");
        assert_eq!(csv_cell("-1"), "\"'-1\"");
        assert_eq!(csv_cell("@foo"), "\"'@foo\"");
        assert_eq!(csv_cell("normal \"quoted\""), "\"normal \"\"quoted\"\"\"");
    }

    #[test]
    fn full_offline_cli_lifecycle_init_mint_verify_deliver_renew_refund_and_export() {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().to_str().unwrap();
        let now = 1_760_000_000u64;

        // 1. Init issuer keypair
        let (code, init_out) = run_inner(&s(&["init", "--vault", vault, "--json"]), now).unwrap();
        assert_eq!(code, 0);
        let init_json: Value = serde_json::from_str(&init_out).unwrap();
        assert_eq!(init_json["status"], "ready");
        let expected_verification = init_json["expected_verification"].as_str().unwrap();
        assert!(expected_verification.starts_with("embedded/"));
        let pub_key = init_json["issuer"]["public_key_b64"].as_str().unwrap();

        // 2. Mint a paid Early Bird Pro order with bilingual delivery message
        let (code, mint_out) = run_inner(
            &s(&[
                "mint",
                "--vault",
                vault,
                "--preset",
                "early-bird",
                "--order",
                "CREEM-2026-0001",
                "--currency",
                "USD",
                "--amount",
                "99.00",
                "--cost",
                "5.50",
                "--name",
                "Alice",
                "--email",
                "alice@example.com",
                "--message",
                "en",
                "--json",
            ]),
            now + 10,
        )
        .unwrap();
        assert_eq!(code, 0);
        let mint_json: Value = serde_json::from_str(&mint_out).unwrap();
        let rec = &mint_json["minted"][0];
        let license_id = rec["license_id"].as_str().unwrap();
        let token = rec["token"].as_str().unwrap();
        assert!(token.starts_with("tofu.license.v1."));
        assert!(mint_json["delivery_message"]
            .as_str()
            .unwrap()
            .contains(token));

        // Duplicate order must fail closed
        assert!(run_inner(
            &s(&[
                "mint",
                "--vault",
                vault,
                "--preset",
                "early-bird",
                "--order",
                "CREEM-2026-0001",
                "--currency",
                "USD",
                "--amount",
                "99",
            ]),
            now + 20,
        )
        .is_err());

        // 3. Offline verify using explicit public key
        let (code, ver_out) = run_inner(
            &s(&["verify", token, "--public-keys", pub_key, "--json"]),
            now + 30,
        )
        .unwrap();
        assert_eq!(code, 0);
        let ver_json: Value = serde_json::from_str(&ver_out).unwrap();
        assert_eq!(ver_json["valid"], true);
        assert_eq!(ver_json["report"]["tier"], "pro");

        // 4. Mark delivered and verify list filters
        let (code, _) =
            run_inner(&s(&["deliver", license_id, "--vault", vault]), now + 40).unwrap();
        assert_eq!(code, 0);
        let (code, list_out) = run_inner(
            &s(&["list", "--vault", vault, "--filter", "delivered", "--json"]),
            now + 45,
        )
        .unwrap();
        assert_eq!(code, 0);
        let list_json: Value = serde_json::from_str(&list_out).unwrap();
        assert_eq!(list_json["count"], 1);

        // 5. Renew without losing paid days
        let (code, renew_out) = run_inner(
            &s(&[
                "renew",
                license_id,
                "--vault",
                vault,
                "--order",
                "CREEM-2027-0002",
                "--currency",
                "USD",
                "--amount",
                "149",
                "--days",
                "365",
                "--json",
            ]),
            now + 50,
        )
        .unwrap();
        assert_eq!(code, 0);
        let renew_json: Value = serde_json::from_str(&renew_out).unwrap();
        let renewed_id = renew_json["minted"][0]["license_id"].as_str().unwrap();
        let renewed_token = renew_json["minted"][0]["token"].as_str().unwrap();
        assert_eq!(
            renew_json["minted"][0]["expires_at"].as_u64(),
            Some(now + 10 + 730 * 86_400)
        );

        // 6. Export paid sales CSV (must exclude bearer tokens)
        let sales_csv = dir.path().join("sales.csv");
        let (code, _) = run_inner(
            &s(&[
                "export-csv",
                "--vault",
                vault,
                "--out",
                sales_csv.to_str().unwrap(),
            ]),
            now + 60,
        )
        .unwrap();
        assert_eq!(code, 0);
        let csv_text = fs::read_to_string(&sales_csv).unwrap();
        assert!(csv_text.contains("CREEM-2026-0001"));
        assert!(csv_text.contains("CREEM-2027-0002"));
        assert!(!csv_text.contains("tofu.license.v1."));

        // 7. Refund latest renewal -> permanently revoked and fails verify against vault
        let (code, _) = run_inner(&s(&["refund", renewed_id, "--vault", vault]), now + 70).unwrap();
        assert_eq!(code, 0);
        let (code, ver_rev_out) = run_inner(
            &s(&["verify", renewed_token, "--vault", vault, "--json"]),
            now + 80,
        )
        .unwrap();
        assert_eq!(code, 1);
        let ver_rev: Value = serde_json::from_str(&ver_rev_out).unwrap();
        assert_eq!(ver_rev["valid"], false);
        assert_eq!(ver_rev["report"]["status"], "revoked");

        // 8. Export code pool CSV for unpaid trial batch
        let pool_csv = dir.path().join("pool.csv");
        let (code, _) = run_inner(
            &s(&[
                "mint",
                "--vault",
                vault,
                "--preset",
                "lab-pilot",
                "--count",
                "3",
                "--out",
                pool_csv.to_str().unwrap(),
            ]),
            now + 90,
        )
        .unwrap();
        assert_eq!(code, 0);
        let pool_text = fs::read_to_string(&pool_csv).unwrap();
        assert_eq!(pool_text.lines().count(), 4);
        assert!(pool_text.contains("tofu.license.v1."));

        // 9. Build info reports unrestricted on test build
        let (code, bi_out) = run_inner(&s(&["build-info", "--json"]), now + 100).unwrap();
        assert_eq!(code, 0);
        let bi: Value = serde_json::from_str(&bi_out).unwrap();
        assert_eq!(bi["mode"], "unrestricted");
        assert_eq!(bi["verification"], "unrestricted");
    }
}
