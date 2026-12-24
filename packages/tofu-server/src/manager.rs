//! Manager lifecycle port.
//!
//! `tofu-manager` remains the external supervisor for the application: it owns
//! the restart commit point, storage-lease deferral, known-good
//! retention/rollback, `tofu ctl prepare-frontend` preparation children and
//! the resident execution host. A single-process Rust-only server must not pretend
//! to own those duties, and it must not spawn a supervisor child to acquire
//! them implicitly.
//!
//! This module makes the boundary explicit: the composition reports that
//! restart is supervised externally and refuses a restart request with a typed
//! [`ManagerError`]. When the composition actually owns manager duties, a new
//! implementation of [`ManagerPort`] replaces the default without changing the
//! HTTP surface.

/// Who currently owns restart/rollback supervision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagerKind {
    /// A separate `tofu-manager` process supervises this server.
    ExternalSupervisor,
    /// The server process owns its own restart/rollback lifecycle.
    InProcess,
}

impl ManagerKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExternalSupervisor => "external-supervisor",
            Self::InProcess => "in-process",
        }
    }
}

/// Truthful manager status surfaced in the boot report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagerStatus {
    pub kind: ManagerKind,
    pub restart_supported: bool,
    pub reason: &'static str,
}

/// A manager request this composition cannot honor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ManagerError {
    /// No in-process manager duties are composed.
    SupervisorNotComposed { requested: &'static str },
}

impl ManagerError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::SupervisorNotComposed { .. } => "manager_supervisor_not_composed",
        }
    }
}

impl std::fmt::Display for ManagerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SupervisorNotComposed { requested } => write!(
                formatter,
                "{requested} is not composed in-process; the external tofu-manager \
                 supervisor remains its owner"
            ),
        }
    }
}

impl std::error::Error for ManagerError {}

/// Lifecycle/restart boundary used by the composition.
pub trait ManagerPort: Send + Sync {
    fn status(&self) -> ManagerStatus;

    fn request_restart(&self, reason: &str) -> Result<(), ManagerError>;

    fn request_stop(&self) -> Result<(), ManagerError>;
}

/// The honest default: a separate supervisor owns restart/rollback.
#[derive(Clone, Debug, Default)]
pub struct ExternalSupervisor {
    supervisor_port: Option<u16>,
}

impl ExternalSupervisor {
    pub fn new(supervisor_port: Option<u16>) -> Self {
        Self {
            supervisor_port: supervisor_port.filter(|port| *port > 0),
        }
    }

    pub fn supervisor_port(&self) -> Option<u16> {
        self.supervisor_port
    }
}

impl ManagerPort for ExternalSupervisor {
    fn status(&self) -> ManagerStatus {
        let restart_supported = self.supervisor_port.is_some();
        ManagerStatus {
            kind: ManagerKind::ExternalSupervisor,
            restart_supported,
            reason: if restart_supported {
                "restart is delegated to the external tofu-manager supervisor over loopback"
            } else {
                "restart, rollback and resident-process replacement remain owned by the \
                 external tofu-manager supervisor"
            },
        }
    }

    fn request_restart(&self, _reason: &str) -> Result<(), ManagerError> {
        Err(ManagerError::SupervisorNotComposed {
            requested: "restart",
        })
    }

    fn request_stop(&self) -> Result<(), ManagerError> {
        Err(ManagerError::SupervisorNotComposed { requested: "stop" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_supervisor_fails_closed() {
        let manager = ExternalSupervisor::default();
        let status = manager.status();
        assert_eq!(status.kind, ManagerKind::ExternalSupervisor);
        assert!(!status.restart_supported);
        assert!(matches!(
            manager.request_restart("test"),
            Err(ManagerError::SupervisorNotComposed {
                requested: "restart"
            })
        ));
        assert_eq!(
            manager.request_stop().unwrap_err().code(),
            "manager_supervisor_not_composed"
        );
    }

    #[test]
    fn external_supervisor_reports_restart_supported_when_port_configured() {
        let supervised = ExternalSupervisor::new(Some(18420));
        let status = supervised.status();
        assert_eq!(status.kind, ManagerKind::ExternalSupervisor);
        assert!(status.restart_supported);
        assert_eq!(supervised.supervisor_port(), Some(18420));

        let zero_port = ExternalSupervisor::new(Some(0));
        assert!(!zero_port.status().restart_supported);
        assert_eq!(zero_port.supervisor_port(), None);
    }
}
