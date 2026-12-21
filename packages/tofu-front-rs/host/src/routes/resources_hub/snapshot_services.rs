use crate::routes::{colab, gdrive, remote_access, RouteStorageError};
use serde_json::json;
use tofu_resource_fabric::hub::{
    HubAccessMode, HubActionHint, HubCategory, HubHealthStatus, HubMetric, HubResourceItem,
    HubSourceKind,
};

use super::snapshot::SnapshotAccumulator;
use super::{format_gib, GIB};

pub(super) fn collect_cloud_services(
    colab_res: Result<colab::ColabHubSummary, RouteStorageError>,
    gdrive_res: Result<gdrive::GdriveHubSummary, RouteStorageError>,
    remote_res: Result<remote_access::RemoteAccessHubSummary, RouteStorageError>,
    acc: &mut SnapshotAccumulator,
) {
    let sources = &mut acc.sources;
    let items = &mut acc.items;
    let _supply_units = &mut acc.supply_units;
    let highlights = &mut acc.highlights;
    // 3. Google Colab / Gemini Managed Compute
    match colab_res {
        Ok(colab_state) => {
            sources.insert("colab".into(), "ok".into());
            highlights.colab_configured = colab_state.configured;
            highlights.colab_connected = colab_state.connected;
            let status = if colab_state.connected {
                HubHealthStatus::Online
            } else if colab_state.pending {
                HubHealthStatus::Attention
            } else if colab_state.configured {
                HubHealthStatus::Ready
            } else {
                HubHealthStatus::Unconfigured
            };
            let summary = if colab_state.connected && colab_state.ready_allocations > 0 {
                if colab_state.waiting_allocations > 0 {
                    format!(
                        "Connected · {} ready runtime(s) · {} waiting in background for capacity",
                        colab_state.ready_allocations, colab_state.waiting_allocations
                    )
                } else {
                    format!(
                        "Connected · {} ready runtime(s) · Agent can run GPU/Python directly",
                        colab_state.ready_allocations
                    )
                }
            } else if colab_state.connected && colab_state.waiting_allocations > 0 {
                format!(
                    "Connected · {} request(s) waiting in background for a free slot",
                    colab_state.waiting_allocations
                )
            } else if colab_state.connected {
                "Connected · Ready for 1-click GPU/TPU launch & direct Agent execution".into()
            } else if colab_state.pending {
                "Google OAuth authorization pending completion".into()
            } else if colab_state.configured {
                "OAuth client configured · Click to sign in with Google / Gemini".into()
            } else {
                "1-step UI setup for Google OAuth to unlock Gemini Colab GPU compute".into()
            };
            let mut metrics = Vec::new();
            metrics.push(HubMetric::text(
                "OAuth",
                if colab_state.connected {
                    "Connected"
                } else if colab_state.configured {
                    "Ready to Sign In"
                } else {
                    "Setup in UI"
                },
            ));
            metrics.push(HubMetric::text(
                "Runtime",
                if colab_state.ready_allocations > 0 {
                    format!("{} ready", colab_state.ready_allocations)
                } else if colab_state.waiting_allocations > 0 {
                    format!("{} waiting", colab_state.waiting_allocations)
                } else {
                    "GPU / TPU".into()
                },
            ));
            items.push(HubResourceItem {
                id: "colab:managed".into(),
                category: HubCategory::Compute,
                subtype: "google_colab".into(),
                name: "Google Colab".into(),
                provider: Some("Google / Gemini".into()),
                status,
                summary,
                location: Some("Google Cloud".into()),
                endpoint: Some("https://colaboratory.googleapis.com".into()),
                mount_path: None,
                access_mode: None,
                linked_subscription: Some("Gemini / Colab".into()),
                metrics,
                tags: vec![
                    "colab".into(),
                    "gemini".into(),
                    "gpu".into(),
                    "cloud".into(),
                ],
                notes: None,
                source: HubSourceKind::Colab,
                managed: false,
                enabled: true,
                has_secret: colab_state.connected,
                credential_id: colab_state.configured.then(|| "google:oauth".into()),
                credential_name: colab_state
                    .configured
                    .then(|| "Google OAuth (Colab & Drive)".into()),
                version: None,
                last_probe: None,
                action: Some(HubActionHint {
                    kind: "open_colab".into(),
                    target: None,
                }),
                supply_tier: None,
                free_quota: Some(true),
                meta: Some(json!({
                    "configured": colab_state.configured,
                    "connected": colab_state.connected,
                    "pending": colab_state.pending,
                    "transport_available": colab_state.transport_available,
                    "ready_allocations": colab_state.ready_allocations,
                    "waiting_allocations": colab_state.waiting_allocations,
                })),
            });
        }
        Err(_) => {
            sources.insert("colab".into(), "degraded".into());
        }
    }

    // 3b. Native Google Drive (OAuth2 + Drive API v3)
    match gdrive_res {
        Ok(gd) => {
            sources.insert("gdrive".into(), "ok".into());
            highlights.gdrive_configured = gd.configured;
            highlights.gdrive_connected = gd.connected;
            let status = if gd.connected {
                HubHealthStatus::Online
            } else if gd.pending {
                HubHealthStatus::Attention
            } else if gd.configured {
                HubHealthStatus::Ready
            } else {
                HubHealthStatus::Unconfigured
            };
            let summary = if gd.connected {
                match gd.account_email.as_deref() {
                    Some(email) => format!(
                        "Connected ({email}) · Direct Drive API v3 · Agent can browse, read & write files"
                    ),
                    None => {
                        "Connected · Direct Drive API v3 · Agent can browse, read & write files"
                            .into()
                    }
                }
            } else if gd.pending {
                "Google Drive OAuth authorization pending completion".into()
            } else if gd.configured {
                "OAuth client configured · Click to sign in with Google Drive".into()
            } else {
                "Native Google Drive OAuth (no rclone/FUSE required) · Reuse Colab OAuth or paste JSON".into()
            };
            let mut metrics = vec![
                HubMetric::text(
                    "OAuth",
                    if gd.connected {
                        "Connected"
                    } else if gd.configured {
                        "Ready to Sign In"
                    } else {
                        "Setup in UI"
                    },
                ),
                HubMetric::text("Access", gd.access_scope.as_str()),
            ];
            if let (Some(used), Some(limit)) = (gd.storage_usage_bytes, gd.storage_limit_bytes) {
                if limit > 0 {
                    let used_gib = (used as f64) / GIB;
                    let limit_gib = (limit as f64) / GIB;
                    let ratio = (used as f64 / limit as f64).clamp(0.0, 1.0);
                    metrics.push(
                        HubMetric::text(
                            "Storage",
                            format!("{} / {}", format_gib(used_gib), format_gib(limit_gib)),
                        )
                        .with_ratio(ratio),
                    );
                }
            }
            items.push(HubResourceItem {
                id: "gdrive:managed".into(),
                category: HubCategory::Storage,
                subtype: "google_drive".into(),
                name: "Google Drive".into(),
                provider: Some(
                    gd.account_email
                        .clone()
                        .unwrap_or_else(|| "Google One / Drive API".into()),
                ),
                status,
                summary,
                location: Some("Google Cloud".into()),
                endpoint: Some("https://www.googleapis.com/drive/v3".into()),
                mount_path: None,
                access_mode: Some(match gd.access_scope {
                    tofu_resource_fabric::gdrive::DriveAccessScope::ReadOnly => {
                        HubAccessMode::ReadOnly
                    }
                    tofu_resource_fabric::gdrive::DriveAccessScope::ReadWrite => {
                        HubAccessMode::ReadWrite
                    }
                }),
                linked_subscription: Some("Google One / Gemini".into()),
                metrics,
                tags: vec![
                    "gdrive".into(),
                    "google".into(),
                    "drive".into(),
                    "cloud".into(),
                ],
                notes: None,
                source: HubSourceKind::GoogleDrive,
                managed: false,
                enabled: true,
                has_secret: gd.connected,
                credential_id: gd.configured.then(|| "google:oauth".into()),
                credential_name: gd.configured.then(|| "Google OAuth (Colab & Drive)".into()),
                version: None,
                last_probe: None,
                action: Some(HubActionHint {
                    kind: "open_gdrive".into(),
                    target: None,
                }),
                supply_tier: None,
                free_quota: Some(true),
                meta: Some(json!({
                    "configured": gd.configured,
                    "connected": gd.connected,
                    "account_email": gd.account_email,
                    "access_scope": gd.access_scope.as_str(),
                })),
            });
        }
        Err(_) => {
            sources.insert("gdrive".into(), "degraded".into());
        }
    }

    // 3c. Public Remote Access & Mobile QR Connect (Cloudflare Tunnel / Tailscale / FRP)
    match remote_res {
        Ok(ra) => {
            sources.insert("remote_access".into(), "ok".into());
            highlights.remote_access_active = ra.active;
            highlights.remote_access_url = ra.public_url.clone();
            let status = match ra.state {
                tofu_resource_fabric::remote_access::TunnelState::Running
                    if ra.public_url.is_some() =>
                {
                    HubHealthStatus::Online
                }
                tofu_resource_fabric::remote_access::TunnelState::Starting => {
                    HubHealthStatus::Attention
                }
                tofu_resource_fabric::remote_access::TunnelState::Error => {
                    HubHealthStatus::Degraded
                }
                _ => HubHealthStatus::Ready,
            };
            let summary = if ra.active {
                "Public HTTPS tunnel active · Auth enforced · Scan QR on phone or laptop to connect"
                    .into()
            } else if ra.state == tofu_resource_fabric::remote_access::TunnelState::Starting {
                "Starting outbound tunnel and negotiating public HTTPS URL…".into()
            } else if ra.cloudflared_installed {
                "1-click Cloudflare Tunnel / Tailscale / FRP for phone & external laptop access"
                    .into()
            } else {
                "Auto-install cloudflared or connect Tailscale/FRP for instant phone QR login"
                    .into()
            };
            let metrics = vec![
                HubMetric::text("Provider", ra.provider.as_str()),
                HubMetric::text("Security", "Token Enforced").with_tone("success"),
            ];
            items.push(HubResourceItem {
                id: "network:remote-access".into(),
                category: HubCategory::Network,
                subtype: "remote_access".into(),
                name: "Public Link & Mobile Connect".into(),
                provider: Some("Cloudflare Tunnel / Tailscale / FRP".into()),
                status,
                summary,
                location: Some("Outbound Tunnel".into()),
                endpoint: ra.public_url.clone(),
                mount_path: None,
                access_mode: None,
                linked_subscription: None,
                metrics,
                tags: vec![
                    "mobile".into(),
                    "phone".into(),
                    "tunnel".into(),
                    "public".into(),
                    "qr".into(),
                ],
                notes: None,
                source: HubSourceKind::RemoteAccess,
                managed: false,
                enabled: true,
                has_secret: false,
                credential_id: None,
                credential_name: None,
                version: None,
                last_probe: None,
                action: Some(HubActionHint {
                    kind: "open_remote_access".into(),
                    target: None,
                }),
                supply_tier: None,
                free_quota: Some(true),
                meta: Some(json!({
                    "active": ra.active,
                    "provider": ra.provider.as_str(),
                    "cloudflared_installed": ra.cloudflared_installed,
                    "tailscale_running": ra.tailscale_running,
                })),
            });
        }
        Err(_) => {
            sources.insert("remote_access".into(), "degraded".into());
        }
    }
}
