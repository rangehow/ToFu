//! Storage observation used when removing an invalid paper library row.

use serde::{Deserialize, Serialize};

/// A cleanup command may delete only the row that was observed alongside the PDF.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PaperReference {
    pub pdf_filename: String,
    pub paper_hash: String,
    pub updated_at: u64,
}
