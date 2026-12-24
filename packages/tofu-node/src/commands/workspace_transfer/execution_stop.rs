//! Pairing-scoped stop signals for workspace supervisors. The provider
//! checkpoint fences a cancelled command that has not registered locally.
use crate::util::{sha256_hex, Stop};
use std::{
    collections::{hash_map::Entry, HashMap},
    path::Path,
    sync::{LazyLock, Mutex},
};
use tofu_resource_fabric::workspace_mutation::{
    seal_remote_mutation, MutationReceipt, MutationTicket,
};

struct Running {
    attachment: String,
    stop: Stop,
}

static RUNNING: LazyLock<Mutex<HashMap<MutationTicket, Running>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) struct Active {
    ticket: MutationTicket,
    stop: Stop,
}

impl Active {
    pub(super) fn register(credential: &str, ticket: &MutationTicket) -> Result<Self, String> {
        let mut running = RUNNING.lock().unwrap_or_else(|err| err.into_inner());
        let Entry::Vacant(entry) = running.entry(ticket.clone()) else {
            return Err("This workspace command is already owned by a supervisor.".into());
        };
        let stop = Stop::new();
        entry.insert(Running {
            attachment: sha256_hex(credential.as_bytes()),
            stop: stop.clone(),
        });
        Ok(Self {
            ticket: ticket.clone(),
            stop,
        })
    }

    pub(super) fn stop(&self) -> Stop {
        self.stop.clone()
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        RUNNING
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&self.ticket);
    }
}

pub(super) fn request(
    directory: &Path,
    credential: &str,
    ticket: &MutationTicket,
) -> Result<MutationReceipt, String> {
    ticket.validate().map_err(|error| error.to_string())?;
    let running = RUNNING.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(command) = running.get(ticket) {
        if command.attachment != sha256_hex(credential.as_bytes()) {
            return Err("This pairing does not own the workspace command.".into());
        }
        command.stop.set();
        return Ok(MutationReceipt::Busy);
    }
    // Keep registration and the fence ordered. The checkpoint does not wait
    // behind a running operation, and the stop dispatcher runs off the poll.
    seal_remote_mutation(directory, ticket).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tofu_resource_fabric::workspace_mutation::execute_remote_command;

    #[test]
    fn a_stop_before_delivery_fences_the_delayed_command() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path().join("receipts");
        let ticket = MutationTicket {
            stream: "a".repeat(32),
            sequence: 1,
        };
        assert_eq!(
            request(&directory, "issuer", &ticket).unwrap(),
            MutationReceipt::NotStarted
        );
        let _active = Active::register("issuer", &ticket).unwrap();
        let receipt = execute_remote_command(&directory, &ticket, true, || unreachable!()).unwrap();
        assert_eq!(receipt.receipt, MutationReceipt::NotStarted);
    }

    #[test]
    fn stop_signals_belong_to_the_exact_attachment_and_ticket() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path().join("receipts");
        let ticket = MutationTicket {
            stream: "b".repeat(32),
            sequence: 2,
        };
        let active = Active::register("issuer", &ticket).unwrap();
        assert!(Active::register("issuer", &ticket).is_err());
        assert!(request(&directory, "other attachment", &ticket).is_err());
        let old = MutationTicket {
            sequence: 1,
            ..ticket.clone()
        };
        assert_eq!(
            request(&directory, "issuer", &old).unwrap(),
            MutationReceipt::NotStarted
        );
        assert!(!active.stop().is_set());
        assert_eq!(
            request(&directory, "issuer", &ticket).unwrap(),
            MutationReceipt::Busy
        );
        assert!(active.stop().is_set());
    }
}
