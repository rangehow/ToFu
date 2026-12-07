# ═══════════════════════════════════════════════════════════════
#  Tofu (豆腐) — Rust-only development Makefile
# ═══════════════════════════════════════════════════════════════
#
#  The Python tree and its test/build tooling are retired. Every
#  target below drives the Cargo workspace or the Node frontend build.
#
#  Usage:
#    make test          — root Cargo workspace
#    make test-full     — root workspace and standalone runtime owners
#    make lint          — cargo fmt --check (clippy is opt-in below)
#    make clippy        — cargo clippy --workspace --all-targets
#    make healthcheck   — Rust `tofu healthcheck`
#    make stop          — Rust `tofu ctl stop`
#    make ci            — fmt check and full runtime tests
# ═══════════════════════════════════════════════════════════════

CARGO ?= cargo
TOFU ?= $(CARGO) run --quiet --locked -p tofu-cli --bin tofu --

RUST_TEST = $(CARGO) test --locked --offline --no-fail-fast
ENGINE_MANIFEST = packages/tofu-core-rs/Cargo.toml
NATIVE_STORAGE_MANIFEST = packages/tofu-db/Cargo.toml

.PHONY: help build-native desktop-bundle check-rust-locks test test-full test-native test-unit test-api test-api-core test-server test-execution-host test-engine test-storage test-tofudb test-sql-authority test-project test-contracts test-channel-stdio test-mcp test-ops-tools test-runtime-ops test-harness-index test-chaos test-engine-recovery test-storage-recovery test-slow test-visual test-e2e build-frontend-tools test-frontend test-sdk test-all test-coverage lint clippy fmt healthcheck stop ci smoke contracts contracts-check package-map package-map-check package-map-baseline docs-paths docs-paths-baseline docs-paths-check ci-matrix clean-caches retired-tests-check

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | \
		awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2}'

build-native: ## Build the native application, storage, execution and frontend build tools
	$(CARGO) build --locked --release --target-dir target -p tofu-cli -p tofu-manager
	$(CARGO) build --locked --release --target-dir packages/tofu-db/target --manifest-path $(NATIVE_STORAGE_MANIFEST) --features embedded-mimalloc
	$(CARGO) build --locked --release --target-dir packages/tofu-sql-authority/target --manifest-path packages/tofu-sql-authority/Cargo.toml
	$(CARGO) build --locked --release --target-dir packages/tofu-core-rs/target --manifest-path $(ENGINE_MANIFEST) --bin tofu-engine
	$(CARGO) build --locked --release --target-dir packages/tofu-server/target --manifest-path packages/tofu-server/Cargo.toml --bin tofu-server
	$(CARGO) build --locked --release --target-dir packages/tofu-mcp/target --manifest-path packages/tofu-mcp/Cargo.toml --bin tofu-mcp-host
	$(CARGO) build --locked --release --target-dir packages/tofu-project/target --manifest-path packages/tofu-project/Cargo.toml --bin tofu-project-cli
	$(CARGO) build --locked --release --target-dir packages/tofu-tasks-runtime/target --manifest-path packages/tofu-tasks-runtime/Cargo.toml --bin tofu-tasks-runtime-cli
	$(CARGO) build --locked --release --target-dir target --manifest-path packages/tofu-overleaf-mcp-rs/Cargo.toml
	$(CARGO) build --locked --release --manifest-path packages/tofu-node/Cargo.toml

desktop-bundle: ## Build the native desktop archive (and .deb on Debian/Ubuntu)
	bash scripts/build_desktop_bundle.sh

test: ## Run the root Cargo workspace tests
	$(RUST_TEST) --workspace

check-rust-locks: ## Verify every tracked Rust lockfile for the local host without building
	@set -eu; \
	host=$$("$${RUSTC:-rustc}" --version --verbose | sed -n 's/^host: //p'); \
	test -n "$$host"; \
	locks=$$(git ls-files -- 'Cargo.lock' 'packages/**/Cargo.lock'); \
	printf '%s\n' "$$locks" | (checked=0; failed=0; \
		while IFS= read -r lock; do \
			manifest="$${lock%Cargo.lock}Cargo.toml"; \
			if [ ! -f "$$manifest" ]; then continue; fi; \
			checked=$$((checked + 1)); \
			if ! $(CARGO) metadata --locked --offline --filter-platform "$$host" --format-version 1 --manifest-path "$$manifest" > /dev/null; then \
				printf 'Dependency resolution failed for %s\n' "$$manifest" >&2; \
				failed=$$((failed + 1)); \
			fi; \
		done; \
		printf 'Checked %s Rust lockfiles (%s failed)\n' "$$checked" "$$failed"; \
		test "$$failed" -eq 0)

test-full: check-rust-locks test test-native ## Run the root workspace and standalone runtime suites

test-native: test-api test-execution-host test-engine test-storage test-project test-contracts test-channel-stdio test-mcp test-environment-runner test-trading test-ops-tools test-runtime-ops test-harness-index ## Run the standalone native suites

.PHONY: test-environment-runner test-trading

test-environment-runner: ## Verify the native environment SDK, storage checkpoints and batch runner
	$(RUST_TEST) --manifest-path packages/tofu-environments/Cargo.toml

test-trading: ## Verify native historical replay, fees, fills and equity calculations
	$(RUST_TEST) --manifest-path plugins/tofu-trading/Cargo.toml

test-unit: test ## Run the root workspace tests

test-api: test-api-core test-server ## Test native HTTP, SSE, WebSockets and production composition

test-api-core: ## Run the standalone front-host suite
	$(RUST_TEST) --manifest-path packages/tofu-front-rs/host/Cargo.toml

test-server: ## Run the composed server suite
	@set -eu; \
	fixture="$${TOFUDB_CERTIFICATION_BIN:-}"; \
	if [ -z "$$fixture" ]; then \
		fixture=$$($(CARGO) run --quiet --locked --offline --manifest-path packages/tofu-xtask/Cargo.toml -- server-test-authority); \
	fi; \
	TOFUDB_CERTIFICATION_BIN="$$fixture" RUST_TEST_THREADS=8 $(RUST_TEST) --manifest-path packages/tofu-server/Cargo.toml

test-execution-host: ## Run the native task owner suite
	$(RUST_TEST) --manifest-path packages/tofu-execution-host/Cargo.toml

test-engine: ## Run the resident Rust engine suite
	RUST_TEST_THREADS=8 $(RUST_TEST) --manifest-path $(ENGINE_MANIFEST)

test-storage: test-tofudb test-sql-authority ## Run both storage authority suites

test-tofudb: ## Run the native TofuDB suite
	$(RUST_TEST) --manifest-path $(NATIVE_STORAGE_MANIFEST)

test-sql-authority: ## Run the SQL authority suite
	$(RUST_TEST) --manifest-path packages/tofu-sql-authority/Cargo.toml

test-project: ## Run native Git workspace and publication tests
	$(RUST_TEST) --manifest-path packages/tofu-project/Cargo.toml

test-contracts: ## Verify generated HTTP and event wire contracts
	$(RUST_TEST) --manifest-path packages/tofu-contracts/Cargo.toml

test-channel-stdio: ## Exercise native stdio peer, link and adapter behavior
	$(RUST_TEST) --manifest-path packages/tofu-channel-stdio/Cargo.toml

test-mcp: ## Verify the native MCP client and recorded stdio sessions
	$(RUST_TEST) --manifest-path packages/tofu-mcp/Cargo.toml

test-ops-tools: ## Verify native packaging and operational tools
	$(RUST_TEST) --manifest-path packages/tofu-ops-tools/Cargo.toml
test-runtime-ops: ## Verify native process, desktop and rootless runtime tools
	$(RUST_TEST) --manifest-path packages/tofu-runtime-ops/Cargo.toml
test-harness-index: ## Verify hybrid search recall, cache parity and latency
	$(RUST_TEST) --manifest-path packages/tofu-harness-index/Cargo.toml

test-chaos: test-engine-recovery test-storage-recovery ## Exercise real engine and storage process recovery

# Each resident test owns a server, an engine, a storage authority and often a
# worker or MCP host. Unbounded libtest parallelism on a many-core host turns
# the suite into fixture contention and its fixed deadlines expire, so bound
# concurrent fixtures; this is a test-harness bound, never a product limit.
test-engine-recovery: ## Exercise the resident engine and its recovery contracts
	RUST_TEST_THREADS=8 $(RUST_TEST) --manifest-path $(ENGINE_MANIFEST) --test engine_resident_serve --test engine_restart_projection --test engine_storage_v2

test-storage-recovery: ## Verify that an acknowledged write survives abrupt storage exit
	$(RUST_TEST) --manifest-path $(NATIVE_STORAGE_MANIFEST) --test online_backup_process restarted_daemon_recovers_an_acknowledged_write_and_can_back_it_up

test-slow: test-native ## Run the standalone runtime suites, including process tests
test-visual: build-frontend-tools ## Verify production bundle startup in Chromium
	npm run build:frontend

test-e2e: test-api test-chaos ## Run HTTP and process-recovery integration suites
.PHONY: test-skill-runtime

test-skill-runtime: ## Verify the resident skill provider with local Node fixtures
	$(RUST_TEST) --manifest-path $(ENGINE_MANIFEST) --lib engine::serve::automation::skill_source -- --include-ignored
	$(RUST_TEST) --manifest-path $(ENGINE_MANIFEST) --test engine_resident_serve automation_skills:: -- --include-ignored

test-all: test-full contracts-check package-map-check docs-paths-check test-frontend test-sdk test-skill-runtime ## Run Rust, browser, SDK and contract verification
test-coverage: test-full ## Run the Rust suites (coverage is external)

.PHONY: test-source-bound

test-source-bound: ## Build and verify the native engine and SQL binaries from a clean Git snapshot
	@$(CARGO) run --quiet --locked --offline --manifest-path packages/tofu-xtask/Cargo.toml -- native-proof engine-wire
	@$(CARGO) run --quiet --locked --offline --manifest-path packages/tofu-xtask/Cargo.toml -- native-proof sql-wire

build-frontend-tools:
	$(CARGO) build --locked --offline --manifest-path packages/tofu-tasks-runtime/Cargo.toml --bin tofu-tasks-runtime-cli

test-frontend: build-frontend-tools ## Build and test the browser against the Rust contracts
	npm run check:frontend
	npm run test:unit

test-sdk: ## Build and test the public TypeScript SDK
	npm --prefix clients/typescript run build
	npm --prefix clients/typescript test

contracts: ## Generate Rust HTTP types and the endpoint index
	$(CARGO) run --locked --offline --manifest-path packages/tofu-xtask/Cargo.toml -- contracts

contracts-check: ## Check generated HTTP contract artifacts
	$(CARGO) run --locked --offline --manifest-path packages/tofu-xtask/Cargo.toml -- contracts --check

package-map: ## Generate docs/PACKAGE_MAP.md from first-party Cargo manifests
	$(CARGO) run --locked --offline --manifest-path packages/tofu-xtask/Cargo.toml -- package-map

package-map-check: ## Check docs/PACKAGE_MAP.md freshness and crate owner guides
	$(CARGO) run --locked --offline --manifest-path packages/tofu-xtask/Cargo.toml -- package-map --check

package-map-baseline: ## Accept the current crates without an owner guide
	$(CARGO) run --locked --offline --manifest-path packages/tofu-xtask/Cargo.toml -- package-map --write-guides-baseline

docs-paths: ## Report stale repository paths in tracked Markdown
	$(CARGO) run --locked --offline --manifest-path packages/tofu-xtask/Cargo.toml -- docs-paths

docs-paths-baseline: ## Tighten docs/stale_paths_baseline.json to the current stale counts
	$(CARGO) run --locked --offline --manifest-path packages/tofu-xtask/Cargo.toml -- docs-paths --write-baseline

docs-paths-check: ## Check the docs path baseline and catalog references
	$(CARGO) run --locked --offline --manifest-path packages/tofu-xtask/Cargo.toml -- docs-paths --check

ci-matrix: ## Print the generated standalone-crate CI matrix
	$(CARGO) run --locked --offline --manifest-path packages/tofu-xtask/Cargo.toml -- ci-matrix

clean-caches: ## Remove regenerable Python-era caches (never durable stores)
	@git ls-files --others --ignored --exclude-standard -- 'lib/**/*.pyc' 'routes/**/*.pyc' 'serverctl_pkg/**/*.pyc' 'tofu_agent/**/*.pyc' 'tofu_db/**/*.pyc' 'tofu_workers/**/*.pyc' 'bootstrap_pkg/**/*.pyc' 'scripts/**/*.pyc' 'tests/**/*.pyc' | xargs -r rm -f
	@rm -rf .pytest_cache .ruff_cache .hypothesis __pycache__ scripts/__pycache__ tests/__pycache__ tofu_agent.egg-info
	@printf 'removed Python-era caches; lib/.project_sessions, data/, logs/, uploads/, output/ and Rust targets were not touched\n'

retired-tests-check: ## Verify the deleted-Python-test coverage ledger against Git history
	$(CARGO) run --locked --offline --manifest-path packages/tofu-xtask/Cargo.toml -- retired-tests --git

lint: fmt ## Formatting gate

fmt: ## Check Rust formatting
	$(CARGO) fmt --all -- --check

clippy: ## Run clippy over the workspace
	$(CARGO) clippy --workspace --all-targets --locked --offline

healthcheck: ## Run the Rust healthcheck
	$(TOFU) healthcheck

stop: ## Stop the running Tofu server through the Rust manager
	$(TOFU) ctl stop

ci: fmt package-map-check docs-paths-check test-full ## Run formatting, generated navigation and the Rust verification suites

smoke: ## Rust smoke tests
	$(CARGO) test --workspace --locked --offline -- smoke
