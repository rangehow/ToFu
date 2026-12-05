# Tofu Search

Tofu Search provides a standalone Rust command and a stdio MCP server. The
native crate owns web search, bounded HTTP fetching and HTML extraction,
structured lookups, citation verification and ranking.

## Install script

Run from the package checkout. Cargo installs both binaries using the
committed lockfile.

```sh
./install.sh
./install.sh --offline --root /path/to/install
tofu-search-cli --version
tofu-search-cli --help
```

Use `--offline` when the locked dependencies are already cached. Add the
selected installation root's `bin` directory to `PATH` to run its binaries by
name. The package's Python facade and its Playwright and PDF installation flags
were retired with the Python backend.

## Run as an MCP server

Configure the MCP client to start `tofu-search-mcp` over stdio. The
`tofu-search-cli mcp` subcommand starts the same protocol server. The
`tools/list` response describes the available operations and argument schemas.

```json
{
  "mcpServers": {
    "tofu-search": {
      "command": "tofu-search-mcp"
    }
  }
}
```

The CLI accepts one operation and JSON payload per invocation. Its `jsonl`
subcommand processes a stream of requests with `op` and `payload` fields.

## Observation quality

Search distinguishes engine failures and unavailable providers from valid
empty responses. The fetcher checks URL policy on each hop before reading the
bounded response. Extracted content retains source passages for downstream
citation. The [Rust package](rust/src/lib.rs) owns these behaviors.

### Host network policy

The Tofu application connects this library through its host network authority.
The standalone binaries use their request and provider configuration.
See [the network contract](../../docs/NETWORK.md).

## Verification

```sh
cargo test --locked --offline --manifest-path rust/Cargo.toml
```

## License

MIT
