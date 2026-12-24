# Knowledge studio

## Scope

`packages/tofu-knowledge-studio/` owns skills, knowledge, and daily report
studio domains (document translation lives in `packages/tofu-front-rs/host/src/routes/translate.rs`).

Entry points: `src/lib.rs`, `src/knowledge/`, `src/skills/`, `src/daily_report/`,
`src/error.rs`, `src/util.rs`, and `src/zip_util.rs`. Durable knowledge state
stays with the storage authority.

## Boundaries

- Domain logic only: no HTTP route, model loop or second knowledge store.
- Translation preserves source structure and protected terms; a failed segment
  is reported, not silently replaced.
- Knowledge documents keep their source identity and owner scope.
- Daily report output is derived from durable evidence; it does not become a
  new authority.

## Verification

```sh
cargo test --locked --offline -p tofu-knowledge-studio
make test-contracts
make test-frontend
```
