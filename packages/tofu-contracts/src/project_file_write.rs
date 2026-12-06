//! Tools that can publish a managed full-file replacement with durable evidence.

pub fn supports_managed_replacement(tool: &str) -> bool {
    matches!(tool, "write_file" | "edit_file")
}
