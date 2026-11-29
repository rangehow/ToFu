//! Wire-level credential grant semantics, ported from
//! `lib/model_routing/wire_grants.py`.
//!
//! A credential grant is one `{creator_id, model_id}` ModelRef per official
//! model. `excluded_wire_model_ids` withholds individual request names of that
//! model's offerings inside the credential's own ProviderAccess.

use std::collections::BTreeSet;

/// `grant_allows_wire` over an already-extracted exclusion set.
pub fn allows_wire(excluded: &BTreeSet<String>, wire_model_id: &str) -> bool {
    !excluded.contains(wire_model_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_excluded_wire_is_not_granted() {
        let excluded = BTreeSet::from(["alpha".to_owned(), "beta".to_owned()]);
        assert!(allows_wire(&excluded, "gamma"));
        assert!(!allows_wire(&excluded, "alpha"));
        assert!(allows_wire(&BTreeSet::new(), "alpha"));
    }
}
