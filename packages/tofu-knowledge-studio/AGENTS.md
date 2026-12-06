# Knowledge studio

## Scope

`packages/tofu-knowledge-studio/` owns translation, skills, knowledge, daily
report and optimizer studio domains.

Entry points: the modules in `src/lib.rs`; the CLI/JSON-lines surface is
`src/rpc.rs`. The document/translation pipeline is `src/translate/`; durable
knowledge state stays with the storage authority.

## Boundaries

- Domain logic only: no HTTP route, model loop or second knowledge store.
- Translation preserves source structure and protected terms; a failed segment
  is reported, not silently replaced.
- Knowledge documents keep their source identity and owner scope.
- Daily report/optimizer output is derived from durable evidence; it does not
  become a new authority.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-knowledge-studio/Cargo.toml
make test-contracts
make test-frontend
```
