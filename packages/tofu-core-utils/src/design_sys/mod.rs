//! Pure-Rust `design_sys` domain module.

pub mod fonts;
pub mod store;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fonts_and_store_catalog_available() {
        assert!(fonts::op_catalog().is_ok());
        assert!(store::op_constants().is_ok());
    }
}
