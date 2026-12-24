//! Owner-scoped commercial workstation seat registry (`max_devices` enforcement).
//!
//! Persists per-owner device seats atomically under
//! `<data_dir>/licensing/devices/<owner_id>.json` (personal scope) or
//! `<data_dir>/licensing/tenants/<sha256(tenant_id)>/devices/<owner_id>.json`
//! (tenant scope, `0o600` on Unix) and enforces
//! the active commercial tier's `max_devices` ceiling:
//! - Community: 1 device
//! - Pro Studio: 5 devices
//! - Research Lab / Enterprise: unlimited (`None`)
//!
//! Re-registering an already-enrolled `device_id` performs an idempotent
//! heartbeat (updating `label`, `platform`, and `last_seen_at`) without
//! consuming an additional seat.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::licensing::model::CommercialTier;
use crate::licensing::store::{
    map_bounded_read_error, validate_owner_id, write_json_atomic, LicenseStore, StoreError,
};
use crate::routes::database_panel::{read_regular_nofollow_to_string_bounded, BoundedReadError};

const DEVICE_REGISTRY_SCHEMA: &str = "tofu.license-devices/v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSeat {
    pub device_id: String,
    pub label: String,
    pub platform: String,
    pub first_seen_at: u64,
    pub last_seen_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredDeviceRegistry {
    schema: String,
    owner_user_id: String,
    devices: Vec<DeviceSeat>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSeatSummary {
    pub owner_user_id: String,
    pub tier: CommercialTier,
    pub max_devices: Option<u32>,
    pub used_devices: usize,
    pub remaining_devices: Option<usize>,
    pub devices: Vec<DeviceSeat>,
}

#[derive(Debug, Error)]
pub enum DeviceError {
    #[error("invalid device_id (expected 1..=128 ascii alphanumeric/._- characters)")]
    InvalidDeviceId,
    #[error("device seat limit reached ({used}/{max}); revoke an inactive device or upgrade")]
    SeatLimitReached { used: usize, max: u32 },
    #[error(transparent)]
    Store(#[from] StoreError),
}

fn sanitize_device_id(raw: &str) -> Result<String, DeviceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
    {
        return Err(DeviceError::InvalidDeviceId);
    }
    Ok(trimmed.to_owned())
}

fn sanitize_text(raw: &str, fallback: &str, max_len: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return fallback.to_owned();
    }
    trimmed.chars().take(max_len).collect()
}

impl LicenseStore {
    fn devices_file(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
    ) -> Result<PathBuf, StoreError> {
        self.scoped_owner_file("devices", owner_user_id, tenant_id, "json")
    }

    fn read_devices_raw(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
    ) -> Result<Vec<DeviceSeat>, StoreError> {
        let path = self.devices_file(owner_user_id, tenant_id)?;
        let raw =
            match read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES)
            {
                Ok(raw) => raw,
                Err(BoundedReadError::NotFound) => return Ok(Vec::new()),
                Err(err) => return Err(map_bounded_read_error(err, "device seat registry")),
            };
        let parsed: StoredDeviceRegistry = serde_json::from_str(&raw)?;
        if parsed.schema != DEVICE_REGISTRY_SCHEMA || parsed.owner_user_id != owner_user_id {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "corrupt device seat registry schema or owner",
            )
            .into());
        }
        Ok(parsed.devices)
    }

    /// List all registered workstation seats for `owner_user_id` alongside the
    /// active commercial tier's `max_devices` allowance.
    pub fn list_devices(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
        now_unix: u64,
    ) -> Result<DeviceSeatSummary, StoreError> {
        let owner = validate_owner_id(owner_user_id)?;
        let snap = self.status(owner, tenant_id, now_unix)?;
        let mut devices = self.read_devices_raw(owner, tenant_id)?;
        devices.sort_by(|a, b| {
            b.last_seen_at
                .cmp(&a.last_seen_at)
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        let used = devices.len();
        let max_devices = snap.report.max_devices;
        let remaining_devices = max_devices.map(|cap| (cap as usize).saturating_sub(used));
        Ok(DeviceSeatSummary {
            owner_user_id: owner.to_owned(),
            tier: snap.report.tier,
            max_devices,
            used_devices: used,
            remaining_devices,
            devices,
        })
    }

    /// Register or heartbeat a workstation seat for `owner_user_id`.
    ///
    /// Fails closed with [`DeviceError::SeatLimitReached`] when enrolling a new
    /// device would exceed the owner's active `max_devices` allowance.
    pub fn register_device(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
        device_id: &str,
        label: &str,
        platform: &str,
        now_unix: u64,
    ) -> Result<DeviceSeatSummary, DeviceError> {
        let owner = validate_owner_id(owner_user_id)?;
        let clean_id = sanitize_device_id(device_id)?;
        let clean_label = sanitize_text(label, "ToFu Workstation", 120);
        let clean_platform = sanitize_text(platform, "desktop", 64);

        let snap = self.status(owner, tenant_id, now_unix)?;
        let max_devices = snap.report.max_devices;

        let _lock = self.device_mutation_lock();
        let mut devices = self.read_devices_raw(owner, tenant_id)?;
        if let Some(existing) = devices.iter_mut().find(|d| d.device_id == clean_id) {
            existing.label = clean_label;
            existing.platform = clean_platform;
            existing.last_seen_at = now_unix;
        } else {
            if let Some(cap) = max_devices {
                if devices.len() >= cap as usize {
                    return Err(DeviceError::SeatLimitReached {
                        used: devices.len(),
                        max: cap,
                    });
                }
            }
            devices.push(DeviceSeat {
                device_id: clean_id,
                label: clean_label,
                platform: clean_platform,
                first_seen_at: now_unix,
                last_seen_at: now_unix,
            });
        }

        let record = StoredDeviceRegistry {
            schema: DEVICE_REGISTRY_SCHEMA.to_owned(),
            owner_user_id: owner.to_owned(),
            devices: devices.clone(),
        };
        let path = self.devices_file(owner, tenant_id)?;
        write_json_atomic(&path, &record)?;

        devices.sort_by(|a, b| {
            b.last_seen_at
                .cmp(&a.last_seen_at)
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        let used = devices.len();
        Ok(DeviceSeatSummary {
            owner_user_id: owner.to_owned(),
            tier: snap.report.tier,
            max_devices,
            used_devices: used,
            remaining_devices: max_devices.map(|cap| (cap as usize).saturating_sub(used)),
            devices,
        })
    }

    /// Revoke a previously registered workstation seat immediately.
    pub fn revoke_device(
        &self,
        owner_user_id: &str,
        tenant_id: Option<&str>,
        device_id: &str,
        now_unix: u64,
    ) -> Result<DeviceSeatSummary, DeviceError> {
        let owner = validate_owner_id(owner_user_id)?;
        let clean_id = sanitize_device_id(device_id)?;
        let snap = self.status(owner, tenant_id, now_unix)?;

        let _lock = self.device_mutation_lock();
        let mut devices = self.read_devices_raw(owner, tenant_id)?;
        let before = devices.len();
        devices.retain(|d| d.device_id != clean_id);
        if devices.len() != before {
            let record = StoredDeviceRegistry {
                schema: DEVICE_REGISTRY_SCHEMA.to_owned(),
                owner_user_id: owner.to_owned(),
                devices: devices.clone(),
            };
            let path = self.devices_file(owner, tenant_id)?;
            write_json_atomic(&path, &record)?;
        }

        devices.sort_by(|a, b| {
            b.last_seen_at
                .cmp(&a.last_seen_at)
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        let used = devices.len();
        let max_devices = snap.report.max_devices;
        Ok(DeviceSeatSummary {
            owner_user_id: owner.to_owned(),
            tier: snap.report.tier,
            max_devices,
            used_devices: used,
            remaining_devices: max_devices.map(|cap| (cap as usize).saturating_sub(used)),
            devices,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::licensing::crypto::SigningKeypair;
    use crate::licensing::model::{LicensePayload, LicenseSubject, LICENSE_PAYLOAD_SCHEMA};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-licensing-devices-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn community_enforces_single_seat_pro_allows_five_and_revoke_frees_seat() {
        let dir = temp_dir("seats");
        let kp = SigningKeypair::generate().expect("keygen");
        let store = LicenseStore::new(&dir, vec![kp.public_key_b64()]);

        // Community: 1st device succeeds, heartbeat is idempotent, 2nd fails closed
        let first = store
            .register_device(
                "1",
                None,
                "mac-studio-01",
                "Mac Studio",
                "macOS",
                1_700_000_000,
            )
            .expect("first device");
        assert_eq!(first.used_devices, 1);
        assert_eq!(first.max_devices, Some(1));
        assert_eq!(first.remaining_devices, Some(0));

        let hb = store
            .register_device(
                "1",
                None,
                "mac-studio-01",
                "Mac Studio M4",
                "macOS",
                1_700_000_050,
            )
            .expect("heartbeat");
        assert_eq!(hb.used_devices, 1);
        assert_eq!(hb.devices[0].label, "Mac Studio M4");

        let denied = store
            .register_device(
                "1",
                None,
                "linux-gpu-02",
                "A100 Server",
                "Linux",
                1_700_000_060,
            )
            .expect_err("2nd community device must fail closed");
        assert!(matches!(
            denied,
            DeviceError::SeatLimitReached { used: 1, max: 1 }
        ));

        // Activate Pro (5 seats) -> 2nd device now succeeds
        let pro_tok = kp
            .sign_license(&LicensePayload {
                schema: LICENSE_PAYLOAD_SCHEMA.to_owned(),
                license_id: "lic_pro_seats".to_owned(),
                issuer: "tofu.studio".to_owned(),
                subject: LicenseSubject::personal("1"),
                tier: CommercialTier::Pro,
                seats: 1,
                max_devices: Some(5),
                issued_at: 1_700_000_000,
                expires_at: None,
                grace_until: None,
                extra_features: vec![],
                denied_features: vec![],
                order_ref: None,
            })
            .expect("sign");
        store
            .activate("1", None, &pro_tok, 1_700_000_070)
            .expect("activate");

        let second = store
            .register_device(
                "1",
                None,
                "linux-gpu-02",
                "A100 Server",
                "Linux",
                1_700_000_080,
            )
            .expect("pro 2nd device");
        assert_eq!(second.used_devices, 2);
        assert_eq!(second.max_devices, Some(5));
        assert_eq!(second.remaining_devices, Some(3));

        // Revoke 1st device
        let after_revoke = store
            .revoke_device("1", None, "mac-studio-01", 1_700_000_090)
            .expect("revoke");
        assert_eq!(after_revoke.used_devices, 1);
        assert_eq!(after_revoke.devices[0].device_id, "linux-gpu-02");

        // Owner 2 stays isolated
        let owner2 = store
            .list_devices("2", None, 1_700_000_090)
            .expect("owner2");
        assert_eq!(owner2.used_devices, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn devices_are_isolated_across_tenants_and_personal_scope() {
        let dir = tempfile::tempdir().expect("tempdir");
        let kp = SigningKeypair::generate().expect("keygen");
        let store = LicenseStore::new(dir.path(), vec![kp.public_key_b64()]);
        let now = 1_710_000_000;

        let personal = store
            .register_device("1", None, "dev-personal", "Personal", "macOS", now)
            .expect("personal device");
        assert_eq!(personal.used_devices, 1);

        let tenant_a = store
            .register_device("1", Some("tenant-a"), "dev-a", "Lab A", "Linux", now + 1)
            .expect("tenant-a device");
        assert_eq!(tenant_a.used_devices, 1);
        assert_eq!(tenant_a.devices.len(), 1);
        assert_eq!(tenant_a.devices[0].device_id, "dev-a");

        let tenant_b = store
            .register_device("1", Some("tenant-b"), "dev-b", "Lab B", "Linux", now + 2)
            .expect("tenant-b device");
        assert_eq!(tenant_b.used_devices, 1);
        assert_eq!(tenant_b.devices[0].device_id, "dev-b");

        assert!(dir
            .path()
            .join("licensing")
            .join("devices")
            .join("1.json")
            .exists());
        assert!(dir
            .path()
            .join("licensing")
            .join("tenants")
            .join(tofu_bytes_util::sha256_hex_str("tenant-a"))
            .join("devices")
            .join("1.json")
            .exists());
        assert!(dir
            .path()
            .join("licensing")
            .join("tenants")
            .join(tofu_bytes_util::sha256_hex_str("tenant-b"))
            .join("devices")
            .join("1.json")
            .exists());

        // Seat limit is enforced per tenant, not shared across tenants.
        let denied = store
            .register_device("1", Some("tenant-a"), "dev-a-2", "Lab A2", "Linux", now + 3)
            .expect_err("second seat in tenant-a must fail closed");
        assert!(matches!(
            denied,
            DeviceError::SeatLimitReached { used: 1, max: 1 }
        ));

        // Listing is isolated and normalizes whitespace/blank tenants.
        let list_a = store
            .list_devices("1", Some(" tenant-a "), now + 4)
            .expect("list tenant-a");
        assert_eq!(list_a.used_devices, 1);
        assert_eq!(list_a.devices[0].device_id, "dev-a");

        let list_b = store
            .list_devices("1", Some("tenant-b"), now + 4)
            .expect("list tenant-b");
        assert_eq!(list_b.used_devices, 1);
        assert_eq!(list_b.devices[0].device_id, "dev-b");

        let list_p = store
            .list_devices("1", Some("   "), now + 4)
            .expect("list personal");
        assert_eq!(list_p.used_devices, 1);
        assert_eq!(list_p.devices[0].device_id, "dev-personal");

        // Cross-tenant and personal/tenant revokes cannot touch another scope's seat.
        store
            .revoke_device("1", Some("tenant-b"), "dev-a", now + 5)
            .expect("cross-tenant revoke is a no-op");
        store
            .revoke_device("1", None, "dev-a", now + 6)
            .expect("personal revoke cannot touch tenant-a");
        store
            .revoke_device("1", Some("tenant-a"), "dev-personal", now + 7)
            .expect("tenant-a revoke cannot touch personal");

        assert_eq!(
            store
                .list_devices("1", Some("tenant-a"), now + 8)
                .expect("still in tenant-a")
                .used_devices,
            1
        );
        assert_eq!(
            store
                .list_devices("1", Some("tenant-b"), now + 8)
                .expect("still in tenant-b")
                .used_devices,
            1
        );
        assert_eq!(
            store
                .list_devices("1", None, now + 8)
                .expect("still in personal")
                .used_devices,
            1
        );

        // Revoking inside the owning tenant clears only that tenant's seat.
        let cleared = store
            .revoke_device("1", Some("tenant-a"), "dev-a", now + 9)
            .expect("revoke own device");
        assert_eq!(cleared.used_devices, 0);
        assert_eq!(
            store
                .list_devices("1", Some("tenant-b"), now + 10)
                .expect("tenant-b unaffected")
                .used_devices,
            1
        );
        assert_eq!(
            store
                .list_devices("1", None, now + 10)
                .expect("personal unaffected")
                .used_devices,
            1
        );

        // Traversal-like tenant identifiers remain confined inside hashed tenant buckets.
        let raw_tenant = "../../escape/tenant";
        store
            .register_device("1", Some(raw_tenant), "dev-esc", "Esc", "Linux", now + 11)
            .expect("register traversal-like tenant");
        assert!(dir
            .path()
            .join("licensing")
            .join("tenants")
            .join(tofu_bytes_util::sha256_hex_str(raw_tenant))
            .join("devices")
            .join("1.json")
            .exists());
    }

    #[cfg(unix)]
    #[test]
    fn devices_read_rejects_live_and_dangling_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let outside = dir.path().join("outside-devices.json");
        fs::write(
            &outside,
            serde_json::to_vec(&StoredDeviceRegistry {
                schema: DEVICE_REGISTRY_SCHEMA.to_owned(),
                owner_user_id: "1".to_owned(),
                devices: vec![DeviceSeat {
                    device_id: "ext-1".to_owned(),
                    label: "Ext".to_owned(),
                    platform: "Linux".to_owned(),
                    first_seen_at: 1,
                    last_seen_at: 1,
                }],
            })
            .expect("json"),
        )
        .expect("write outside");

        let store = LicenseStore::new(dir.path(), vec![]);
        let devices_path = store.devices_file("1", None).expect("devices path");
        fs::create_dir_all(devices_path.parent().expect("parent")).expect("mkdir");
        symlink(&outside, &devices_path).expect("symlink devices");

        let err = store
            .list_devices("1", None, 100)
            .expect_err("symlinked devices file must be rejected");
        assert!(
            matches!(
                err,
                StoreError::Io(ref io) if io.to_string().contains("symlink")
            ),
            "expected symlink error, got {err:?}"
        );
        assert!(matches!(
            store.register_device("1", None, "dev-2", "New", "Linux", 101),
            Err(DeviceError::Store(StoreError::Io(_)))
        ));

        fs::remove_file(&devices_path).expect("rm");
        symlink(dir.path().join("missing.json"), &devices_path).expect("dangling symlink");
        let err = store
            .list_devices("1", None, 102)
            .expect_err("dangling symlinked devices file must not be treated as empty");
        assert!(
            matches!(
                err,
                StoreError::Io(ref io) if io.to_string().contains("symlink")
            ),
            "expected symlink error for dangling link, got {err:?}"
        );
    }

    #[test]
    fn devices_read_rejects_oversized_sparse_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = LicenseStore::new(dir.path(), vec![]);
        let devices_path = store.devices_file("1", None).expect("devices path");
        fs::create_dir_all(devices_path.parent().expect("parent")).expect("mkdir");
        let f = fs::File::create(&devices_path).expect("create");
        f.set_len((crate::MAX_NATIVE_JSON_BODY_BYTES + 1) as u64)
            .expect("set_len");

        let err = store
            .list_devices("1", None, 100)
            .expect_err("oversized devices file must be rejected");
        assert!(
            matches!(
                err,
                StoreError::Io(ref io) if io.to_string().contains("exceeds maximum size")
            ),
            "expected TooLarge error, got {err:?}"
        );
    }

    #[test]
    fn devices_read_and_write_fail_closed_on_corrupt_json_without_overwriting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = LicenseStore::new(dir.path(), vec![]);
        let devices_path = store.devices_file("1", None).expect("devices path");
        fs::create_dir_all(devices_path.parent().expect("parent")).expect("mkdir");
        fs::write(&devices_path, b"{not valid json").expect("write corrupt");

        assert!(matches!(
            store.list_devices("1", None, 100),
            Err(StoreError::Serde(_))
        ));
        assert!(matches!(
            store.register_device("1", None, "dev-1", "Desk", "Linux", 101),
            Err(DeviceError::Store(StoreError::Serde(_)))
        ));
        assert!(matches!(
            store.revoke_device("1", None, "dev-1", 102),
            Err(DeviceError::Store(StoreError::Serde(_)))
        ));
        assert_eq!(fs::read(&devices_path).expect("read"), b"{not valid json");
    }
}
