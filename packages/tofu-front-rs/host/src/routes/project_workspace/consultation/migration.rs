//! Resume legacy dispatch cutover without carrying stored evidence in a write.

use super::{admission::CAS_ATTEMPTS, history::integrity, *};
use crate::routes::random_hex;
use tofu_contracts::project_dispatch::LEGACY_NAMESPACE;
use tofu_contracts::project_dispatch_cutover::CAPABILITY;

impl Dispatch<'_> {
    pub(super) async fn ensure_legacy_cutover(&self) -> Result<(), Error> {
        let head = match self.document("head", "root").await {
            Ok(head) => head,
            Err(Error::Missing) => Value::Null,
            Err(error) => return Err(error),
        };
        if segmented_ready(&head["value"])
            || (head["value"]["state"].get("format").is_none()
                && self
                    .record(LEGACY_NAMESPACE, &self.project)
                    .await?
                    .is_null())
        {
            return Ok(());
        }
        let capability = self
            .routes
            .query("system.schema_version", Map::new())
            .await?;
        if capability[CAPABILITY] != 1
            || (capability["projectConsultationOwnerOnly"] == true
                && self.principal.tenant.is_some())
        {
            return Err(Error::Unsupported);
        }
        loop {
            let nonce =
                random_hex(16).map_err(|_| integrity("Cannot identify project cutover command"))?;
            let command = format!("project-dispatch-cutover:{nonce}");
            let payload = object(json!({
                "user_id": self.principal.owner,
                "project_path": self.project,
                "legacy_cutover": true,
            }));
            for attempt in 1..=CAS_ATTEMPTS {
                match self
                    .routes
                    .command(
                        "project.dispatch.commit",
                        payload.clone(),
                        Some(command.clone()),
                    )
                    .await
                {
                    Ok(receipt) if receipt["ready"] == true => return Ok(()),
                    Ok(receipt) if receipt["ready"] == false => break,
                    Ok(_) => return Err(integrity("Invalid project dispatch cutover receipt")),
                    Err(error)
                        if attempt < CAS_ATTEMPTS
                            && (error.code == "database_conflict" || error.retryable) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
}
