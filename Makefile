# ═══════════════════════════════════════════════════════════════
#  Tofu (豆腐) — Unified Rust Workspace Makefile
# ═══════════════════════════════════════════════════════════════
#
#  Every first-party Rust crate lives in the single root Cargo
#  workspace (`Cargo.toml` + single `Cargo.lock`).
#
#  Usage:
#    make build-native  — build all production binaries into target/release/
#    make test          — run fast core workspace suites
#    make test-full     — run ALL crates in the unified Cargo workspace
#    make lint          — cargo fmt --all -- --check (covers 100% of crates)
#    make clippy        — cargo clippy --workspace --all-targets
#    make healthcheck   — Rust `tofu healthcheck`
#    make stop          — Rust `tofu ctl stop`
#    make ci            — fmt, maps/docs/contracts, and full workspace tests
# ═══════════════════════════════════════════════════════════════

CARGO ?= cargo
TOFU ?= $(CARGO) run --quiet --locked -p tofu-cli --bin tofu --
RUST_TEST = $(CARGO) test --locked --offline --no-fail-fast

.PHONY: help build-native desktop-bundle check-rust-locks test test-full test-native test-unit test-api test-api-core test-server test-execution-host test-engine test-storage test-tofudb test-sql-authority test-project test-contracts test-channel-stdio test-mcp test-environment-runner test-trading test-ops-tools test-runtime-ops test-harness-index test-chaos test-engine-recovery test-storage-recovery test-slow test-visual test-e2e test-skill-runtime test-source-bound build-frontend-tools test-frontend test-sdk test-all test-coverage lint clippy fmt healthcheck stop ci smoke contracts contracts-check package-map package-map-check package-map-baseline docs-paths docs-paths-baseline docs-paths-check ci-matrix clean-caches retired-tests-check

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | \
		awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2}'

build-native: ## Build all production Rust binaries into unified target/release/
	$(CARGO) build --locked --release \
		-p tofu-cli --bin tofu \
		-p tofu-manager --bin tofu-manager \
		-p tofu-sql-authority --bin tofu-sql-authority \
		-p tofu-core-rs --bin tofu-engine \
		-p tofu-server --bin tofu-server \
		-p tofu-mcp --bin tofu-mcp-host \
		-p tofu-project --bin tofu-project-cli \
		-p tofu-overleaf-mcp --bin tofu-overleaf-mcp \
		-p tofu-node --bin tofu-node
	$(CARGO) build --locked --release -p tofu-db --features embedded-mimalloc

desktop-bundle: ## Build the native desktop archive (and .deb on Debian/Ubuntu)
	bash scripts/build_desktop_bundle.sh

check-rust-locks: ## Verify the unified root Cargo.lock offline for the local host
	@set -eu; \
	host=$$("$${RUSTC:-rustc}" --version --verbose | sed -n 's/^host: //p'); \
	test -n "$$host"; \
	extra_locks=$$(git ls-files -- 'packages/**/Cargo.lock' 'plugins/**/Cargo.lock'); \
	if [ -n "$$extra_locks" ]; then \
		printf 'Unexpected per-crate Cargo.lock files found:\n%s\n' "$$extra_locks" >&2; \
		exit 1; \
	fi; \
	$(CARGO) metadata --locked --offline --filter-platform "$$host" --format-version 1 > /dev/null; \
	printf 'Verified unified root Cargo.lock for %s\n' "$$host"

test: ## Run the fast core workspace tests (CLI, manager, runtime, contracts, licensing, fabric)
	$(RUST_TEST) -p tofu-cli -p tofu-manager -p tofu-runtime -p tofu-agent-runtime -p tofu-resource-fabric -p tofu-licensing -p tofu-process-identity -p tofu-contracts

test-full: check-rust-locks ## Run ALL crates in the unified Cargo workspace
	RUST_TEST_THREADS=8 $(RUST_TEST) --workspace

test-native: test-api test-execution-host test-engine test-storage test-project test-contracts test-channel-stdio test-mcp test-environment-runner test-trading test-ops-tools test-runtime-ops test-harness-index ## Run the composed native runtime suites

test-environment-runner: ## Verify the native environment SDK, storage checkpoints and batch runner
	$(RUST_TEST) -p tofu-environments

test-trading: ## Verify native historical replay, fees, fills and equity calculations
	$(RUST_TEST) -p tofu-trading

test-unit: test ## Alias for fast core workspace tests

test-api: test-api-core test-server ## Test native HTTP, SSE, WebSockets and production composition

test-api-core: ## Run the front-host HTTP/SSE suite
	$(RUST_TEST) -p tofu-front-host -p tofu-front-push

test-server: ## Run the composed server suite
	@set -eu; \
	fixture="$${TOFUDB_CERTIFICATION_BIN:-}"; \
	if [ -z "$$fixture" ]; then \
		fixture=$$($(CARGO) run --quiet --locked --offline -p tofu-xtask -- server-test-authority); \
	fi; \
	TOFUDB_CERTIFICATION_BIN="$$fixture" RUST_TEST_THREADS=8 $(RUST_TEST) -p tofu-server

test-execution-host: ## Run the native task owner suite
	$(RUST_TEST) -p tofu-execution-host

test-engine: ## Run the resident Rust engine suite
	RUST_TEST_THREADS=8 $(RUST_TEST) -p tofu-core-rs

test-storage: test-tofudb test-sql-authority ## Run both storage authority suites

test-tofudb: ## Run the native TofuDB suite
	$(RUST_TEST) -p tofu-db

test-sql-authority: ## Run the SQL authority suite
	$(RUST_TEST) -p tofu-sql-authority

test-project: ## Run native Git workspace and publication tests
	$(RUST_TEST) -p tofu-project -p tofu-workspace

test-contracts: ## Verify generated HTTP and event wire contracts
	$(RUST_TEST) -p tofu-contracts

test-channel-stdio: ## Exercise native stdio peer, link and adapter behavior
	$(RUST_TEST) -p tofu-channel-stdio

test-mcp: ## Verify the native MCP client and recorded stdio sessions
	$(RUST_TEST) -p tofu-mcp

test-ops-tools: ## Verify native packaging and operational tools
	$(RUST_TEST) -p tofu-ops-tools

test-runtime-ops: ## Verify native process, desktop and rootless runtime tools
	$(RUST_TEST) -p tofu-runtime-ops

test-harness-index: ## Verify hybrid search recall, cache parity and latency
	$(RUST_TEST) -p tofu-harness-index

test-chaos: test-engine-recovery test-storage-recovery ## Exercise real engine and storage process recovery

# Bound concurrent resident-process fixtures so host load does not trip test deadlines.
test-engine-recovery: ## Exercise the resident engine and its recovery contracts
	RUST_TEST_THREADS=8 $(RUST_TEST) -p tofu-core-rs --test engine_resident_serve --test engine_restart_projection --test engine_storage_v2

test-storage-recovery: ## Verify that an acknowledged write survives abrupt storage exit
	$(RUST_TEST) -p tofu-db --test online_backup_process restarted_daemon_recovers_an_acknowledged_write_and_can_back_it_up

test-slow: test-native ## Run composed runtime suites, including process tests

test-visual: build-frontend-tools ## Verify production bundle startup in Chromium
	npm run build:frontend

test-e2e: test-api test-chaos ## Run HTTP and process-recovery integration suites

test-skill-runtime: ## Verify the resident skill provider with local Node fixtures
	$(RUST_TEST) -p tofu-core-rs --lib engine::serve::automation::skill_source -- --include-ignored
	$(RUST_TEST) -p tofu-core-rs --test engine_resident_serve automation_skills:: -- --include-ignored

test-all: test-full contracts-check package-map-check docs-paths-check test-frontend test-sdk test-skill-runtime ## Run Rust, browser, SDK and contract verification

test-coverage: test-full ## Run the Rust suites (coverage is external)

test-source-bound: ## Build and verify the native engine and SQL binaries from a clean Git snapshot
	@$(CARGO) run --quiet --locked --offline -p tofu-xtask -- native-proof engine-wire
	@$(CARGO) run --quiet --locked --offline -p tofu-xtask -- native-proof sql-wire

build-frontend-tools:
	@true

test-frontend: build-frontend-tools ## Build and test the browser against the Rust contracts
	npm run check:frontend
	npm run test:unit

test-sdk: ## Build and test the public TypeScript SDK
	npm --prefix clients/typescript run build
	npm --prefix clients/typescript test

contracts: ## Generate all Rust/TS/Kotlin/Swift/C/JSON contract artifacts and golden fixtures
	$(CARGO) run --locked --offline -p tofu-xtask -- contracts

contracts-check: ## Check all generated contract artifacts and golden fixtures
	$(CARGO) run --locked --offline -p tofu-xtask -- contracts --check

package-map: ## Generate docs/PACKAGE_MAP.md from first-party Cargo manifests
	$(CARGO) run --locked --offline -p tofu-xtask -- package-map

package-map-check: ## Check docs/PACKAGE_MAP.md freshness and crate owner guides
	$(CARGO) run --locked --offline -p tofu-xtask -- package-map --check

package-map-baseline: ## Accept the current crates without an owner guide
	$(CARGO) run --locked --offline -p tofu-xtask -- package-map --write-guides-baseline

docs-paths: ## Report stale repository paths in tracked Markdown
	$(CARGO) run --locked --offline -p tofu-xtask -- docs-paths

docs-paths-baseline: ## Tighten docs/stale_paths_baseline.json to the current stale counts
	$(CARGO) run --locked --offline -p tofu-xtask -- docs-paths --write-baseline

docs-paths-check: ## Check the docs path baseline and catalog references
	$(CARGO) run --locked --offline -p tofu-xtask -- docs-paths --check

ci-matrix: ## Print the generated standalone-crate CI matrix
	$(CARGO) run --locked --offline -p tofu-xtask -- ci-matrix

clean-caches: ## Remove stray Python-era cache directories (never touches durable stores)
	@find tests -type d -name '__pycache__' -prune -exec rm -rf {} + 2>/dev/null || true
	@rm -rf .pytest_cache .ruff_cache .hypothesis __pycache__ scripts/__pycache__ tests/__pycache__ tofu_agent.egg-info
	@printf 'removed stray Python caches; data/, logs/, uploads/, output/ and target/ were not touched\n'

retired-tests-check: ## Verify the deleted-Python-test coverage ledger against Git history
	$(CARGO) run --locked --offline -p tofu-xtask -- retired-tests --git

lint: fmt ## Formatting gate across the entire workspace

fmt: ## Check Rust formatting across all workspace crates
	$(CARGO) fmt --all -- --check

clippy: ## Run clippy across the entire unified workspace
	$(CARGO) clippy --workspace --all-targets --locked --offline

healthcheck: ## Run the Rust healthcheck
	$(TOFU) healthcheck

stop: ## Stop the running Tofu server through the Rust manager
	$(TOFU) ctl stop

ci: fmt check-rust-locks package-map-check docs-paths-check contracts-check test-full ## Run formatting, lock/map/doc/contract gates and full workspace tests

smoke: ## Rust smoke tests
	$(CARGO) test --workspace --locked --offline -- smoke
