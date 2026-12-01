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
        "Usage:\n  tofu-license keygen\n  tofu-license mint --private-key <b64> --tier <pro|lab|enterprise> --owner <id> [--tenant <id>] [--email <email>] [--name <name>] [--seats <n>] [--max-devices <n>] [--days <n>] [--grace-days <n>] [--order-ref <ref>] [--license-id <id>]\n  tofu-license verify --public-key <b64> --token <token> [--now <unix>] [--revoked <id1,id2>]\n  tofu-license entitlements --tier <community|pro|lab|enterprise>"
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
