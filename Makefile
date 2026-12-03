# ═══════════════════════════════════════════════════════════════
#  Tofu (豆腐) — Rust-only development Makefile
# ═══════════════════════════════════════════════════════════════
#
#  The Python tree and its test/build tooling are retired. Every
#  target below drives the Cargo workspace or the Rust xtask.
#
#  Usage:
#    make test          — cargo test --workspace
#    make lint          — cargo fmt --check (clippy is opt-in below)
#    make clippy        — cargo clippy --workspace --all-targets
#    make contracts     — regenerate contract artifacts via tofu-xtask
#    make contracts-check — verify generated artifacts
#    make healthcheck   — Rust `tofu healthcheck`
#    make stop          — Rust `tofu ctl stop`
#    make ci            — fmt check + test
# ═══════════════════════════════════════════════════════════════

CARGO ?= cargo
XTASK = $(CARGO) run --quiet --release --locked --manifest-path packages/tofu-xtask/Cargo.toml --
TOFU ?= $(CARGO) run --quiet --locked -p tofu-cli --bin tofu --

.PHONY: help test test-full test-unit test-api test-api-core test-chaos test-slow test-visual test-e2e test-frontend test-all test-coverage lint clippy fmt contracts contracts-check healthcheck stop ci smoke

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | \
		awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2}'

test: ## Run the Rust workspace tests
	$(CARGO) test --workspace --locked --offline

test-full: test ## Retained alias: full Rust workspace tests

test-unit: test ## Retained alias: Rust unit tests
test-api: test ## Retained alias: Rust integration tests
test-api-core: test ## Retained alias: Rust API tests
test-chaos: test ## Retained alias: Rust fault tests
test-slow: test ## Retained alias: Rust slow tests
test-visual: ## Browser/visual tests are not part of the Rust workspace
	@echo "test-visual retired with the Python tooling"
test-e2e: test ## Rust end-to-end entry is the workspace tests
test-all: test ## Retained alias: all Rust tests
test-coverage: test ## Retained alias: Rust tests (coverage is external)

test-frontend: ## Build and validate the Vite frontend
	node scripts/build_frontend.mjs

lint: fmt ## Formatting gate

fmt: ## Check Rust formatting
	$(CARGO) fmt --all -- --check

clippy: ## Run clippy over the workspace
	$(CARGO) clippy --workspace --all-targets --locked --offline

contracts: ## Regenerate contract artifacts from the Rust xtask
	$(XTASK) contracts

contracts-check: ## Reject generated contract drift
	$(XTASK) contracts --check

healthcheck: ## Run the Rust healthcheck
	$(TOFU) healthcheck

stop: ## Stop the running Tofu server through the Rust manager
	$(TOFU) ctl stop

ci: fmt test ## Full Rust-only CI pipeline

smoke: ## Rust smoke tests
	$(CARGO) test --workspace --locked --offline -- smoke
