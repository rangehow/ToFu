// Binary-packed BPE token rank table (`[u16 le len][token bytes]`, ranks 0..TOKEN_COUNT).
// Source: tiktoken-rs 0.11.0 assets/cl100k_base.tiktoken.
// MIT notices: licenses/tiktoken-rs-0.11.0/{LICENSE,LICENSE-openai-tiktoken}.
pub const SHA256: &str = "223921b76ee99bde995b7ff738513eef100fb51d18c93597a113bcffe865b2a7";
pub const TOKEN_COUNT: usize = 100256;
pub const MAX_TOKEN_BYTES: usize = 128;
pub const PACKED_SHA256: &str = "1c80c976e236b154a056b8ab5e396cafb57f4b2e91669b33bb5eae6de229f6d5";
pub static PACKED: &[u8] = include_bytes!("cl100k_base.bin");
