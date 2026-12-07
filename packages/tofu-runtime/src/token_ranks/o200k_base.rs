// Binary-packed BPE token rank table (`[u16 le len][token bytes]`, ranks 0..TOKEN_COUNT).
// Source: tiktoken-rs 0.11.0 assets/o200k_base.tiktoken.
// MIT notices: licenses/tiktoken-rs-0.11.0/{LICENSE,LICENSE-openai-tiktoken}.
pub const SHA256: &str = "446a9538cb6c348e3516120d7c08b09f57c36495e2acfffe59a5bf8b0cfb1a2d";
pub const TOKEN_COUNT: usize = 199998;
pub const MAX_TOKEN_BYTES: usize = 128;
pub const PACKED_SHA256: &str = "772e1df3a8bf3acb06074c918de473e87257a672a5eab1084e699ccfc1e8b87f";
pub static PACKED: &[u8] = include_bytes!("o200k_base.bin");
