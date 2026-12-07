//! Pure-Rust `pricing` domain module.

mod tables;

// Read-boundary consumers (the Rust front host) resolve a document model id
// through the same canonical/dated-pin keys the pricing engine uses.
pub use tables::{canonical_model_id, fold_dated_model_id, model_lookup_keys};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn static_tables_and_lookup_keys() {
        let tables = tables::static_tables_json(None).expect("tables");
        assert_eq!(tables["default_usd_cny_rate"], json!(7.24));

        let keys = model_lookup_keys("deepseek-v4-pro-0813");
        assert_eq!(keys, vec!["deepseek-v4-pro-0813", "deepseek-v4-pro"]);
    }
}
