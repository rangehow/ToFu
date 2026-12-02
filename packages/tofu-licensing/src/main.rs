//! CLI for minting and verifying offline Ed25519 ToFu Studio commercial licenses.
//!
//! Commands:
//!   tofu-license keygen
//!   tofu-license mint --private-key <b64> --tier <pro|lab|enterprise> --owner <id> [options]
//!   tofu-license verify --public-key <b64> --token <token> [--now <unix>] [--revoked <ids>]
//!   tofu-license entitlements --tier <community|pro|lab|enterprise>

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::env;
use std::process::ExitCode;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;
use tofu_licensing::{
    evaluate_features, verify_and_evaluate, CommercialTier, LicensePayload, LicenseSubject,
    SigningKeypair, ENTITLEMENTS_SCHEMA, LICENSE_PAYLOAD_SCHEMA,
};

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn flag_value(args: &[String], name: &str) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == name {
            return iter.next().cloned();
        }
        if let Some(val) = arg.strip_prefix(&format!("{name}=")) {
            return Some(val.to_string());
        }
    }
    None
}

fn usage() {
    eprintln!(
        "Usage:\n  tofu-license keygen\n  tofu-license mint --private-key <b64> --tier <pro|lab|enterprise> --owner <id> [--tenant <id>] [--email <email>] [--name <name>] [--seats <n>] [--max-devices <n>] [--days <n>] [--grace-days <n>] [--order-ref <ref>] [--license-id <id>]\n  tofu-license mint-batch --private-key <b64> --tier <pro|lab|enterprise> --count <n> [--prefix <id>] [--seats <n>] [--days <n>] [--grace-days <n>] [--order-ref <ref>]\n  tofu-license verify --public-key <b64> --token <token> [--now <unix>] [--revoked <id1,id2>]\n  tofu-license entitlements --tier <community|pro|lab|enterprise>\n  tofu-license quote --org <name> [--seats <10..500>] [--currency <usd|cny>] [--years <1..5>]"
    );
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        usage();
        return Err("missing command".to_string());
    };
    let rest = &args[1..];

    match cmd {
        "keygen" => {
            let kp = SigningKeypair::generate().map_err(|e| e.to_string())?;
            let out = json!({
                "key_id": kp.key_id(),
                "public_key_b64": kp.public_key_b64(),
                "private_key_pkcs8_b64": kp.private_pkcs8_b64(),
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "mint" => {
            let priv_b64 = flag_value(rest, "--private-key")
                .ok_or_else(|| "missing --private-key".to_string())?;
            let tier_str =
                flag_value(rest, "--tier").ok_or_else(|| "missing --tier".to_string())?;
            let owner = flag_value(rest, "--owner").ok_or_else(|| "missing --owner".to_string())?;
            let tier = CommercialTier::from_str(&tier_str).map_err(|e| e.to_string())?;
            let seats: u32 = flag_value(rest, "--seats")
                .map(|v| v.parse().map_err(|_| "invalid --seats".to_string()))
                .transpose()?
                .unwrap_or(1);
            let max_devices: Option<u32> = flag_value(rest, "--max-devices")
                .map(|v| v.parse().map_err(|_| "invalid --max-devices".to_string()))
                .transpose()?;
            let issued_at = now_unix();
            let days: Option<u64> = flag_value(rest, "--days")
                .map(|v| v.parse().map_err(|_| "invalid --days".to_string()))
                .transpose()?;
            let grace_days: u64 = flag_value(rest, "--grace-days")
                .map(|v| v.parse().map_err(|_| "invalid --grace-days".to_string()))
                .transpose()?
                .unwrap_or(7);

            let expires_at = days.map(|d| issued_at.saturating_add(d.saturating_mul(86_400)));
            let grace_until =
                expires_at.map(|e| e.saturating_add(grace_days.saturating_mul(86_400)));
            let license_id = flag_value(rest, "--license-id")
                .unwrap_or_else(|| format!("lic_{}_{}", tier.as_str(), issued_at));

            let payload = LicensePayload {
                schema: LICENSE_PAYLOAD_SCHEMA.to_string(),
                license_id: license_id.clone(),
                issuer: flag_value(rest, "--issuer").unwrap_or_else(|| "tofu.studio".to_string()),
                subject: LicenseSubject {
                    owner_user_id: owner,
                    tenant_id: flag_value(rest, "--tenant"),
                    display_name: flag_value(rest, "--name"),
                    billing_email: flag_value(rest, "--email"),
                },
                tier,
                seats,
                max_devices,
                issued_at,
                expires_at,
                grace_until,
                extra_features: vec![],
                denied_features: vec![],
                order_ref: flag_value(rest, "--order-ref"),
            };

            let kp = SigningKeypair::from_pkcs8_b64(&priv_b64).map_err(|e| e.to_string())?;
            let token = kp.sign_license(&payload).map_err(|e| e.to_string())?;
            let out = json!({
                "license_id": license_id,
                "key_id": kp.key_id(),
                "tier": tier,
                "issued_at": issued_at,
                "expires_at": expires_at,
                "grace_until": grace_until,
                "token": token,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "verify" => {
            let pk_b64 = flag_value(rest, "--public-key")
                .ok_or_else(|| "missing --public-key".to_string())?;
            let token = flag_value(rest, "--token").ok_or_else(|| "missing --token".to_string())?;
            let now: u64 = flag_value(rest, "--now")
                .map(|v| v.parse().map_err(|_| "invalid --now".to_string()))
                .transpose()?
                .unwrap_or_else(now_unix);
            let revoked: HashSet<String> = flag_value(rest, "--revoked")
                .map(|csv| {
                    csv.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let report = verify_and_evaluate(
                Some(&token),
                &[pk_b64.as_str()],
                &revoked,
                now,
                LicenseSubject::personal("unverified"),
            );
            println!(
                "{}",
                serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "mint-batch" => {
            let priv_b64 = flag_value(rest, "--private-key")
                .ok_or_else(|| "missing --private-key".to_string())?;
            let tier_str =
                flag_value(rest, "--tier").ok_or_else(|| "missing --tier".to_string())?;
            let count: usize = flag_value(rest, "--count")
                .ok_or_else(|| "missing --count".to_string())?
                .parse()
                .map_err(|_| "invalid --count".to_string())?;
            if count == 0 || count > 1000 {
                return Err("--count must be between 1 and 1000".to_string());
            }
            let tier = CommercialTier::from_str(&tier_str).map_err(|e| e.to_string())?;
            let prefix = flag_value(rest, "--prefix").unwrap_or_else(|| "earlybird".to_string());
            let seats: u32 = flag_value(rest, "--seats")
                .map(|v| v.parse().map_err(|_| "invalid --seats".to_string()))
                .transpose()?
                .unwrap_or(if tier == CommercialTier::Lab { 25 } else { 1 });
            let issued_at = now_unix();
            let days: Option<u64> = flag_value(rest, "--days")
                .map(|v| v.parse().map_err(|_| "invalid --days".to_string()))
                .transpose()?;
            let grace_days: u64 = flag_value(rest, "--grace-days")
                .map(|v| v.parse().map_err(|_| "invalid --grace-days".to_string()))
                .transpose()?
                .unwrap_or(7);
            let expires_at = days.map(|d| issued_at.saturating_add(d.saturating_mul(86_400)));
            let grace_until =
                expires_at.map(|e| e.saturating_add(grace_days.saturating_mul(86_400)));
            let order_ref = flag_value(rest, "--order-ref");
            let kp = SigningKeypair::from_pkcs8_b64(&priv_b64).map_err(|e| e.to_string())?;

            let mut items = Vec::with_capacity(count);
            for i in 1..=count {
                let license_id = format!("lic_{prefix}_{issued_at}_{i:04}");
                let owner_id = format!("{prefix}_{i:04}");
                let payload = LicensePayload {
                    schema: LICENSE_PAYLOAD_SCHEMA.to_string(),
                    license_id: license_id.clone(),
                    issuer: "tofu.studio".to_string(),
                    subject: LicenseSubject::personal(owner_id),
                    tier,
                    seats,
                    max_devices: None,
                    issued_at,
                    expires_at,
                    grace_until,
                    extra_features: vec![],
                    denied_features: vec![],
                    order_ref: order_ref.clone(),
                };
                let token = kp.sign_license(&payload).map_err(|e| e.to_string())?;
                items.push(json!({
                    "index": i,
                    "license_id": license_id,
                    "token": token,
                }));
            }
            let out = json!({
                "key_id": kp.key_id(),
                "tier": tier,
                "count": items.len(),
                "issued_at": issued_at,
                "expires_at": expires_at,
                "licenses": items,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "quote" => {
            let org =
                flag_value(rest, "--org").unwrap_or_else(|| "Research Laboratory".to_string());
            let seats: u32 = flag_value(rest, "--seats")
                .map(|v| v.parse().map_err(|_| "invalid --seats".to_string()))
                .transpose()?
                .unwrap_or(25);
            if seats == 0 || seats > 10_000 {
                return Err("--seats must be between 1 and 10000".to_string());
            }
            let years: u32 = flag_value(rest, "--years")
                .map(|v| v.parse().map_err(|_| "invalid --years".to_string()))
                .transpose()?
                .unwrap_or(1)
                .clamp(1, 5);
            let currency = flag_value(rest, "--currency")
                .unwrap_or_else(|| "usd".to_string())
                .to_ascii_lowercase();
            let extra_seats = seats.saturating_sub(25);
            let (base_annual, extra_seat_annual, symbol) = match currency.as_str() {
                "cny" | "rmb" => (19_800u64, 590u64, "CNY"),
                _ => (2_900u64, 89u64, "USD"),
            };
            let annual_total = base_annual + (extra_seats as u64) * extra_seat_annual;
            let multi_year_discount_pct: u64 = if years >= 3 {
                15
            } else if years == 2 {
                10
            } else {
                0
            };
            let gross_total = annual_total * (years as u64);
            let net_total = gross_total - (gross_total * multi_year_discount_pct / 100);
            let now = now_unix();
            let out = json!({
                "schema": "tofu.lab-quote/v1",
                "quote_id": format!("Q-LAB-{now}"),
                "organization": org,
                "edition": "ToFu Studio Research Lab Edition",
                "seats": seats,
                "term_years": years,
                "currency": symbol,
                "annual_subtotal": annual_total,
                "multi_year_discount_pct": multi_year_discount_pct,
                "total_due": net_total,
                "delivery": "Offline Ed25519 signed license bundle (zero telemetry, intranet/air-gap ready)",
                "included": [
                    "Unlimited Resource Fabric GPU/SSH nodes",
                    "Zero-Hallucination 11-stage CCF-A Paper & Citation Studio (clean export)",
                    "Layout-preserving bilingual PDF relayout + Morph PPTX + HD Video",
                    "Multi-user AuthContext + PostgreSQL/TofuDB deployment",
                    "Priority onboarding & academic invoice support"
                ]
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "entitlements" => {
            let tier_str = flag_value(rest, "--tier").unwrap_or_else(|| "community".to_string());
            let tier = CommercialTier::from_str(&tier_str).map_err(|e| e.to_string())?;
            let out = json!({
                "schema": ENTITLEMENTS_SCHEMA,
                "tier": tier,
                "default_max_devices": tier.default_max_devices(),
                "features": evaluate_features(tier, &[], &[]),
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        other => {
            usage();
            Err(format!("unknown command: {other}"))
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}
