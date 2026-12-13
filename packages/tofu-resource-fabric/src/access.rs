//! Access paths, health and the per-adapter capability matrix.
//!
//! Access is how the Home reaches a resource, not who owns it. One node can
//! expose several access paths (a machine may run a native node and accept
//! SSH); the matrix below lets the resolver refuse an advanced capability on a
//! path that cannot provide it instead of silently degrading behaviour.

use crate::capability::*;
use crate::error::{codes, FabricError, Result};
use serde::{Deserialize, Serialize};

/// The four ways a resource can be reached (design section 4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessKind {
    /// A resource on the Home's own host.
    Local,
    /// `tofu node` speaking the desktop bridge contracts.
    Native,
    /// An explicitly registered SSH/SFTP host with no Tofu client.
    Ssh,
    /// A registered service endpoint (LLM API, database, MCP, HTTP API).
    Service,
}

impl AccessKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Native => "native",
            Self::Ssh => "ssh",
            Self::Service => "service",
        }
    }

    /// Preference order inside one node: structured native protocol first,
    /// then the owner-registered SSH path, then a service endpoint. Local is
    /// used only by the Home's own node.
    pub fn preference(self) -> u8 {
        match self {
            Self::Native => 0,
            Self::Local => 1,
            Self::Ssh => 2,
            Self::Service => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Healthy,
    Degraded,
    Offline,
    Unknown,
}

impl Health {
    pub fn is_usable(self) -> bool {
        matches!(self, Self::Healthy | Self::Degraded)
    }

    pub fn weight(self) -> f64 {
        match self {
            Self::Healthy => 1.0,
            Self::Degraded => 0.5,
            Self::Offline => 0.0,
            Self::Unknown => 0.0,
        }
    }
}

/// How fully one access path can provide a capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    Supported,
    /// Available, with a named behavioural limitation the caller must carry
    /// into its result (for example SSH write has no native atomic receipt).
    Conditional(&'static str),
    Unsupported,
}

impl Support {
    pub fn is_possible(self) -> bool {
        !matches!(self, Self::Unsupported)
    }

    pub fn caveat(self) -> Option<&'static str> {
        match self {
            Self::Conditional(reason) => Some(reason),
            _ => None,
        }
    }
}

pub const SSH_WRITE_CAVEAT: &str =
    "SSH write is version-checked and rename-atomic on the remote filesystem, \
     but transport failure after the request is sent is an unknown outcome";
pub const SSH_TRACE_CAVEAT: &str =
    "SSH execution has no durable node journal; a lost reply requires reconciliation";
pub const SSH_STREAM_CAVEAT: &str = "SSH streaming depends on live output from the remote command";
pub const SERVICE_ONLY_CAVEAT: &str =
    "service endpoints expose declared operations, never a host filesystem";

/// The capability matrix of design section 6.2.
pub fn support(kind: AccessKind, capability: &Capability) -> Support {
    match (kind, capability.as_str()) {
        (
            AccessKind::Local,
            WORKSPACE_READ | WORKSPACE_SEARCH | WORKSPACE_WRITE | WORKSPACE_EXEC | WORKSPACE_TEST
            | WORKSPACE_STREAM | WORKSPACE_TRACE | WORKSPACE_GUI | WORKSPACE_ADVERTISE
            | MODEL_SERVE | MODEL_INVOKE | COMPUTE_GPU | SERVICE_INVOKE,
        ) => Support::Supported,
        (AccessKind::Local, BROWSER_CONTROL) => Support::Unsupported,

        (
            AccessKind::Native,
            WORKSPACE_READ | WORKSPACE_SEARCH | WORKSPACE_WRITE | WORKSPACE_EXEC | WORKSPACE_TEST
            | WORKSPACE_STREAM | WORKSPACE_TRACE | WORKSPACE_GUI | WORKSPACE_ADVERTISE
            | MODEL_SERVE | MODEL_INVOKE | COMPUTE_GPU | SERVICE_INVOKE,
        ) => Support::Supported,
        // The browser bridge is its own owner; a native desktop node is not it.
        (AccessKind::Native, BROWSER_CONTROL) => Support::Unsupported,

        (AccessKind::Ssh, WORKSPACE_READ | WORKSPACE_SEARCH | WORKSPACE_EXEC) => Support::Supported,
        (AccessKind::Ssh, WORKSPACE_WRITE) => Support::Conditional(SSH_WRITE_CAVEAT),
        (AccessKind::Ssh, WORKSPACE_TEST) => Support::Conditional(
            "tests run only when the registered host has the project's toolchain",
        ),
        (AccessKind::Ssh, WORKSPACE_STREAM) => Support::Conditional(SSH_STREAM_CAVEAT),
        (AccessKind::Ssh, WORKSPACE_TRACE) => Support::Conditional(SSH_TRACE_CAVEAT),
        (AccessKind::Ssh, WORKSPACE_ADVERTISE) => Support::Conditional(
            "facts come from the owner's host registration, not a running node",
        ),
        (AccessKind::Ssh, WORKSPACE_GUI | MODEL_SERVE | BROWSER_CONTROL | COMPUTE_GPU) => {
            Support::Unsupported
        }
        (AccessKind::Ssh, MODEL_INVOKE | SERVICE_INVOKE) => Support::Unsupported,

        (AccessKind::Service, MODEL_SERVE | MODEL_INVOKE | SERVICE_INVOKE | COMPUTE_GPU) => {
            Support::Supported
        }
        (AccessKind::Service, _) => Support::Unsupported,

        // An extension capability is possible only where the adapter declares
        // it; the built-in matrix cannot vouch for it.
        (_, _) => Support::Unsupported,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshAccess {
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    pub user: String,
    /// Absolute path to the known-hosts file the Home trusts for this host.
    pub known_hosts: String,
    /// Optional private key. `None` uses the agent/default identities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// Pinned host-key digest (`SHA256:...`). Required: a reachable address is
    /// never treated as a trusted host.
    pub host_key_sha256: String,
    #[serde(default = "default_connect_timeout_s")]
    pub connect_timeout_s: u32,
    /// Optional OpenSSH `ProxyJump` bastion chain (`[user@]host[:port][,...]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_jump: Option<String>,
    /// Optional `ControlPersist` idle lifetime in seconds (`0` disables
    /// ControlMaster multiplexing; `None` defaults to 120 s on Unix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_persist_s: Option<u32>,
}

fn default_ssh_port() -> u16 {
    22
}

pub(crate) fn default_connect_timeout_s() -> u32 {
    15
}

impl SshAccess {
    pub fn validate(&self) -> Result<()> {
        validate_host(&self.host)?;
        validate_user(&self.user)?;
        validate_absolute_setting(&self.known_hosts, "known_hosts")?;
        if let Some(identity) = &self.identity {
            validate_absolute_setting(identity, "identity")?;
        }
        if !self.host_key_sha256.starts_with("SHA256:") || self.host_key_sha256.len() < 12 {
            return Err(FabricError::new(
                codes::INVALID,
                "host_key_sha256 must be a pinned SHA256:... fingerprint",
            ));
        }
        if self.port == 0 {
            return Err(FabricError::new(
                codes::INVALID,
                "ssh port must be 1..=65535",
            ));
        }
        if self.connect_timeout_s == 0 {
            return Err(FabricError::new(
                codes::INVALID,
                "ssh connect_timeout_s must be positive",
            ));
        }
        if let Some(jump) = &self.proxy_jump {
            validate_proxy_jump(jump)?;
        }
        Ok(())
    }
}

fn validate_proxy_jump(jump: &str) -> Result<()> {
    let trimmed = jump.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return Err(FabricError::new(
            codes::INVALID,
            "ssh proxy_jump must be 1..=512 bytes",
        ));
    }
    if trimmed.starts_with('-') {
        return Err(FabricError::new(
            codes::INVALID,
            "ssh proxy_jump must not start with '-'",
        ));
    }
    for hop in trimmed.split(',') {
        if hop.is_empty() || hop.starts_with('-') {
            return Err(FabricError::new(
                codes::INVALID,
                "ssh proxy_jump contains an invalid jump hop",
            ));
        }
        for &byte in hop.as_bytes() {
            let ok = byte.is_ascii_alphanumeric()
                || matches!(byte, b'.' | b'-' | b'_' | b'@' | b':' | b'[' | b']');
            if !ok {
                return Err(FabricError::new(
                    codes::INVALID,
                    "ssh proxy_jump contains forbidden characters",
                ));
            }
        }
    }
    Ok(())
}

fn validate_host(host: &str) -> Result<()> {
    if host.is_empty() || host.len() > 255 {
        return Err(FabricError::new(
            codes::INVALID,
            "ssh host must be 1..=255 bytes",
        ));
    }
    if host.starts_with('-') {
        return Err(FabricError::new(
            codes::INVALID,
            "ssh host must not start with '-'",
        ));
    }
    for &byte in host.as_bytes() {
        let ok = byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':' | b'[' | b']');
        if !ok {
            return Err(FabricError::new(
                codes::INVALID,
                "ssh host must be a hostname or bracketed IPv6 literal",
            ));
        }
    }
    Ok(())
}

fn validate_user(user: &str) -> Result<()> {
    if user.is_empty() || user.len() > 128 {
        return Err(FabricError::new(
            codes::INVALID,
            "ssh user must be 1..=128 bytes",
        ));
    }
    if user.starts_with('-') {
        return Err(FabricError::new(
            codes::INVALID,
            "ssh user must not start with '-'",
        ));
    }
    for &byte in user.as_bytes() {
        let ok = byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-');
        if !ok {
            return Err(FabricError::new(
                codes::INVALID,
                "ssh user contains an unsupported character",
            ));
        }
    }
    Ok(())
}

fn validate_absolute_setting(path: &str, label: &str) -> Result<()> {
    if !path.starts_with('/') || path.contains('\n') || path.contains('\0') {
        return Err(FabricError::new(
            codes::INVALID,
            format!("{label} must be an absolute path without control bytes"),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceAccess {
    /// A registered endpoint or a reference resolved by the model-routing /
    /// service registry. Never a credential.
    pub endpoint_ref: String,
    pub protocol: String,
}

impl ServiceAccess {
    pub fn validate(&self) -> Result<()> {
        if self.endpoint_ref.is_empty() || self.endpoint_ref.len() > 2048 {
            return Err(FabricError::new(
                codes::INVALID,
                "service endpoint_ref must be 1..=2048 bytes",
            ));
        }
        if self.protocol.is_empty() || self.protocol.len() > 64 {
            return Err(FabricError::new(
                codes::INVALID,
                "service protocol must be 1..=64 bytes",
            ));
        }
        Ok(())
    }
}

/// One registered route to a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessPath {
    pub id: crate::ids::AccessId,
    pub kind: AccessKind,
    /// The owner enabled this path. Disabling is not revocation; it makes the
    /// path unusable while the resource grant may remain.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// The owner authorized this path for this node.
    #[serde(default = "default_true")]
    pub authorized: bool,
    pub health: Health,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshAccess>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<ServiceAccess>,
}

fn default_true() -> bool {
    true
}

impl AccessPath {
    pub fn validate(&self) -> Result<()> {
        match self.kind {
            AccessKind::Ssh => {
                let ssh = self.ssh.as_ref().ok_or_else(|| {
                    FabricError::new(
                        codes::INVALID,
                        format!("access path {} is ssh but has no ssh block", self.id),
                    )
                })?;
                if self.service.is_some() {
                    return Err(FabricError::new(
                        codes::INVALID,
                        format!("access path {} mixes ssh and service blocks", self.id),
                    ));
                }
                ssh.validate()
            }
            AccessKind::Service => {
                let service = self.service.as_ref().ok_or_else(|| {
                    FabricError::new(
                        codes::INVALID,
                        format!(
                            "access path {} is service but has no service block",
                            self.id
                        ),
                    )
                })?;
                if self.ssh.is_some() {
                    return Err(FabricError::new(
                        codes::INVALID,
                        format!("access path {} mixes ssh and service blocks", self.id),
                    ));
                }
                service.validate()
            }
            AccessKind::Local | AccessKind::Native => {
                if self.ssh.is_some() || self.service.is_some() {
                    return Err(FabricError::new(
                        codes::INVALID,
                        format!(
                            "access path {} is {} but carries a transport block",
                            self.id,
                            self.kind.as_str()
                        ),
                    ));
                }
                Ok(())
            }
        }
    }

    pub fn is_usable(&self) -> bool {
        self.enabled && self.authorized && self.health.is_usable()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_beats_ssh_and_local_is_not_a_remote_shortcut() {
        assert!(AccessKind::Native.preference() < AccessKind::Ssh.preference());
        assert_ne!(AccessKind::Local.preference(), AccessKind::Ssh.preference());
    }

    #[test]
    fn ssh_has_no_gui_or_model_service() {
        assert!(!support(AccessKind::Ssh, &capability(WORKSPACE_GUI)).is_possible());
        assert!(!support(AccessKind::Ssh, &capability(MODEL_SERVE)).is_possible());
        assert_eq!(
            support(AccessKind::Ssh, &capability(WORKSPACE_WRITE)).caveat(),
            Some(SSH_WRITE_CAVEAT)
        );
    }

    #[test]
    fn service_never_offers_a_filesystem() {
        for cap in [
            WORKSPACE_READ,
            WORKSPACE_WRITE,
            WORKSPACE_EXEC,
            WORKSPACE_GUI,
        ] {
            assert!(!support(AccessKind::Service, &capability(cap)).is_possible());
        }
        assert!(support(AccessKind::Service, &capability(MODEL_INVOKE)).is_possible());
    }

    #[test]
    fn ssh_host_registration_requires_pinned_identity() {
        let bad = SshAccess {
            host: "gpu.example.com".into(),
            port: 22,
            user: "dev".into(),
            known_hosts: "/home/dev/.ssh/known_hosts".into(),
            identity: None,
            host_key_sha256: "not-pinned".into(),
            connect_timeout_s: 15,
            proxy_jump: None,
            control_persist_s: None,
        };
        let err = bad.validate().unwrap_err();
        assert_eq!(err.code, codes::INVALID);
        assert!(err.message.contains("host_key_sha256"));
        let good = SshAccess {
            host_key_sha256: "SHA256:abcdefghijklmnop".into(),
            ..bad
        };
        assert_eq!(good.validate(), Ok(()));
    }

    #[test]
    fn ssh_host_rejects_shell_metacharacters() {
        let mut host = SshAccess {
            host: "gpu;rm -rf /".into(),
            port: 22,
            user: "dev".into(),
            known_hosts: "/home/dev/.ssh/known_hosts".into(),
            identity: None,
            host_key_sha256: "SHA256:abcdefghijklmnop".into(),
            connect_timeout_s: 15,
            proxy_jump: None,
            control_persist_s: None,
        };
        let meta_err = host.validate().unwrap_err();
        assert_eq!(meta_err.code, codes::INVALID);
        assert!(meta_err.message.contains("hostname or bracketed IPv6"));
        host.host = "-oProxyCommand=evil".into();
        let dash_err = host.validate().unwrap_err();
        assert_eq!(dash_err.code, codes::INVALID);
        assert!(dash_err.message.contains("must not start with '-'"));
    }
}
