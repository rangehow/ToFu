//! Native document (paper) pipeline job identity. Stage artifacts live in
//! the owner-scoped `research.documents.v1` record namespace; the resident
//! executor owns stage transitions under numeric record CAS.

pub const JOB_KIND: &str = "research-document";
pub const NAMESPACE: &str = "research.documents.v1";

pub fn job_id(owner: u64, task: &str) -> String {
    format!("research-document:{owner}:{task}")
}
