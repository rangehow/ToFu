# Process identity

This crate owns local kernel proof that a captured process has quiesced.
`src/checkpoint_writer.rs` handles Linux boot, PID namespace, start tick and
thread-group evidence. Its public APIs never confer workspace or task
authority. The caller must enforce the corresponding durable ownership and
settlement transaction. Run `cargo test --offline --locked -p tofu-process-identity`
from the root workspace.
