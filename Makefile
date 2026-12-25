# ═══════════════════════════════════════════════════════════════
#  Tofu (豆腐) — Unified Rust Workspace Makefile
# ═══════════════════════════════════════════════════════════════
#
#  Every first-party Rust crate lives in the single root Cargo
#  workspace (`Cargo.toml` + single `Cargo.lock`).
#
#  Usage:
#    make status        — check running vs disk drift (server, manager, frontend)
#    make verify-live   — isolated ephemeral live server + restart + smoke + probes (safe in worktrees)
#    make ship          — smart Cargo-graph minimal build, publish, reload & post-restart live probes
#    make ship-plan     — dry-run: show exact minimal build vs reuse plan against the live server
#    make deploy        — one-command incremental build, publish, reload & verify
#    make deploy-frontend — fast frontend-only rebuild + live attestation (no Rust compile, no downtime)
#    make build-native       — build all production binaries into target/release/
#    make build-portable-cli — build & statically verify portable x86_64-unknown-linux-musl `tofu` binary
#    make test          — run fast core workspace suites
#    make test-full     — run ALL crates in the unified Cargo workspace
#    make lint          — cargo fmt --all -- --check (covers 100% of crates)
#    make clippy        — cargo clippy --workspace --all-targets
#    make healthcheck   — Rust `tofu healthcheck`
#    make stop          — Rust `tofu ctl stop`
#    make ci            — fmt, maps/docs/contracts/guardrails, full Rust + frontend tests
# ═══════════════════════════════════════════════════════════════

CARGO ?= cargo
TOFU ?= $(CARGO) run --quiet --locked -p tofu-cli --bin tofu --
RUST_TEST = $(CARGO) test --locked --offline --no-fail-fast
# Run `target/debug/tofu-xtask` directly when executable and newer than its
# exact transitive workspace dependency closure (`Cargo.toml`, `Cargo.lock`,
# `packages/tofu-xtask`, `packages/tofu-api-contracts`, `packages/tofu-bytes-util`),
# falling back to `cargo run` whenever missing or stale (fail-closed).
XTASK_RUN = sh -eu -c 'bin="$${CARGO_TARGET_DIR:-target}/debug/tofu-xtask"; if [ -x "$$bin" ] && out="$$(find Cargo.toml Cargo.lock packages/tofu-xtask packages/tofu-api-contracts packages/tofu-bytes-util -newer "$$bin" -print -quit)" && [ -z "$$out" ]; then exec "$$bin" "$$@"; else exec $(CARGO) run --quiet --locked --offline -p tofu-xtask -- "$$@"; fi' _

.PHONY: help status verify-live ship ship-plan deploy deploy-frontend build-native build-dist build-portable-cli build-portable-dist verify-portable-cli desktop-bundle check-rust-locks test test-behavior test-full test-native test-unit test-api test-api-core test-server test-execution-host test-engine test-storage test-tofudb test-sql-authority test-project test-contracts test-contract-wiring test-tool-presentation-contract test-mcp test-trading test-trading-e2e test-runtime-ops test-harness-index test-chaos test-engine-recovery test-storage-recovery test-slow test-visual test-e2e test-skill-runtime test-source-bound build-frontend-tools test-frontend test-sdk test-all test-coverage lint clippy fmt healthcheck stop ci smoke contracts contracts-check package-map package-map-check package-map-baseline docs-paths docs-paths-baseline docs-paths-check architecture-check guardrails-check guardrails-baseline retired-tests-check

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | \
		awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2}'

status: ## Check running server/manager/frontend vs current Git checkout
	@bash scripts/deploy_local.sh --status

verify-live: ## Boot isolated ephemeral live server, run smoke + restart continuity + probes (safe in worktrees)
	@$(XTASK_RUN) verify-live $(VERIFY_ARGS)

ship: ## Smart minimal Cargo-graph build, publish, restart, post-restart smoke & live probes (auto-rollback)
	@$(XTASK_RUN) ship $(SHIP_ARGS)

ship-plan: ## Dry-run: print exact minimal build vs reuse plan against the live server
	@$(XTASK_RUN) ship --plan $(SHIP_ARGS)

deploy: ## Build frontend + incremental Rust binaries, publish, reload & smoke-test
	@bash scripts/deploy_local.sh

deploy-frontend: ## Rebuild & attest only the frontend bundle (no Rust compile, no downtime)
	@bash scripts/deploy_local.sh --frontend-only

build-native: ## Build production Rust binaries into target/release/ with multicall hardlinks
	$(CARGO) build --locked --release \
		-p tofu-cli --bin tofu \
		-p tofu-db --bin tofu-db \
		-p tofu-sql-authority --bin tofu-sql-authority \
		-p tofu-server --bin tofu-server \
		-p tofu-overleaf-mcp --bin tofu-overleaf-mcp \
		-p tofu-node --bin tofu-node \
		-p tofu-resource-fabric --bin tofu-fabric
	@set -eu; \
	dir="$${CARGO_TARGET_DIR:-target}/release"; \
	suffix=""; \
	if [ -f "$$dir/tofu-server.exe" ]; then suffix=".exe"; fi; \
	for alias in tofu-engine tofu-mcp-host tofu-project-cli tofu-manager; do \
		case "$$alias" in tofu-manager) target=tofu ;; *) target=tofu-server ;; esac; \
		src="$$dir/$$target$$suffix"; dst="$$dir/$$alias$$suffix"; \
		if [ ! "$$src" -ef "$$dst" ]; then \
			ln -f "$$src" "$$dst.tmp.$$$$"; \
			mv -f "$$dst.tmp.$$$$" "$$dst"; \
		fi; \
	done

build-dist: ## Build LTO-optimized multicall distribution binaries into target/dist/
	$(CARGO) build --locked --profile dist \
		-p tofu-cli --bin tofu \
		-p tofu-db --bin tofu-db \
		-p tofu-sql-authority --bin tofu-sql-authority \
		-p tofu-server --bin tofu-server \
		-p tofu-overleaf-mcp --bin tofu-overleaf-mcp \
		-p tofu-node --bin tofu-node \
		-p tofu-resource-fabric --bin tofu-fabric

build-portable-cli: ## Build & verify 100% static x86_64-unknown-linux-musl `tofu` binary (zero GLIBC)
	@$(XTASK_RUN) build-musl --bin tofu $(MUSL_ARGS)

build-portable-dist: ## Build & verify LTO-optimized static x86_64-unknown-linux-musl `tofu` binary
	@$(XTASK_RUN) build-musl --dist --bin tofu $(MUSL_ARGS)

verify-portable-cli: ## Verify static ELF + real multi-distro Docker execution (alpine, ubuntu:20.04, ubuntu:22.04)
	@$(XTASK_RUN) build-musl --verify-only --docker-verify --bin tofu $(MUSL_ARGS)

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

# Parallel test-binary runner: streams test binaries from `cargo test --no-run`
# concurrently onto ephemeral RAM tmpfs (keeping `tofu-db::lib` `fastpath::` on
# real disk) and pipelines feature-isolated `--then` groups without Cargo's
# serial one-binary-at-a-time loop or hardcoded thread caps.
RUST_TEST_PARALLEL = $(XTASK_RUN) test-parallel

test: ## Run the fast core workspace tests (CLI, manager, runtime, contracts, fabric)
	$(RUST_TEST_PARALLEL) -p tofu-cli -p tofu-manager -p tofu-runtime -p tofu-agent-runtime -p tofu-resource-fabric -p tofu-process-identity -p tofu-contracts

test-behavior: ## Run behavior-based tests strictly covering changed files and their impact graph
	$(XTASK_RUN) test-behavior $(BEHAVIOR_ARGS)

test-full: check-rust-locks ## Run ALL crates in the unified Cargo workspace
	$(RUST_TEST_PARALLEL) --with-server-test-authority -p tofu-db --then --workspace --exclude tofu-db

test-native: ## Run the composed native runtime suites
	$(RUST_TEST_PARALLEL) --with-server-test-authority -p tofu-db --then -p tofu-front-host -p tofu-server -p tofu-core-rs -p tofu-engine-e2e -p tofu-sql-authority -p tofu-project -p tofu-contracts -p tofu-mcp -p tofu-trading -p tofu-runtime-ops -p tofu-harness-index

test-trading: ## Verify native historical replay, fees, fills and equity calculations
	$(RUST_TEST_PARALLEL) -p tofu-trading

test-trading-e2e: ## Run the real HTTP trading replay on SQLite and TofuDB
	$(CARGO) build --locked --offline -p tofu-trading --bin tofu-trading
	@set -eu; \
		TOFU_TRADING_CERTIFICATION_BIN=$$(realpath "$${CARGO_TARGET_DIR:-target}/debug/tofu-trading"); \
		test -x "$$TOFU_TRADING_CERTIFICATION_BIN"; \
		export TOFU_TRADING_CERTIFICATION_BIN; \
		$(RUST_TEST_PARALLEL) --with-server-test-authority -p tofu-server --test storage_backed_route -- trading_replay_job:: --include-ignored

test-unit: test ## Alias for fast core workspace tests

test-api: ## Test native HTTP, SSE, WebSockets and production composition
	$(RUST_TEST_PARALLEL) --with-server-test-authority -p tofu-front-host -p tofu-server

test-api-core: ## Run the front-host HTTP/SSE/push/desktop/licensing suite
	$(RUST_TEST_PARALLEL) -p tofu-front-host

test-server: ## Run the composed server suite
	$(RUST_TEST_PARALLEL) --with-server-test-authority -p tofu-server

test-execution-host: ## Run the native task owner suite (hosted in tofu-server)
	$(RUST_TEST_PARALLEL) -p tofu-server --lib -- execution_host
	$(RUST_TEST_PARALLEL) -p tofu-server --test native_host --test storage_backed

test-engine: ## Run the resident Rust engine suite
	$(RUST_TEST_PARALLEL) -p tofu-core-rs -p tofu-engine-e2e

test-storage: ## Run both storage authority suites
	$(RUST_TEST_PARALLEL) -p tofu-db --then -p tofu-sql-authority

test-tofudb: ## Run the native TofuDB suite
	$(RUST_TEST_PARALLEL) -p tofu-db

test-sql-authority: ## Run the SQL authority suite
	$(RUST_TEST_PARALLEL) -p tofu-sql-authority

test-project: ## Run native Git workspace and publication tests
	$(RUST_TEST_PARALLEL) -p tofu-project

test-contracts: ## Verify generated HTTP and event wire contracts
	$(RUST_TEST_PARALLEL) -p tofu-contracts

test-contract-wiring: ## Verify indexed routes resolve through authz, strict storage ops and real storage
	$(RUST_TEST_PARALLEL) -p tofu-front-host --test contract_registration --test authz_census --test streaming_census
	$(RUST_TEST_PARALLEL) -p tofu-front-host --test native_routes_wave7 -- audit_endpoint_coverage_inventory
	$(RUST_TEST_PARALLEL) -p tofu-front-host --test native_routes_wave8 -- audit_wave8_100pct_endpoint_coverage_v4_and_total
	$(RUST_TEST_PARALLEL) --with-server-test-authority -p tofu-server --test storage_backed_route -- core_read_routes_are_storage_wired_on_a_fresh_authority every_v4_get_is_storage_wired_on_a_fresh_authority every_v4_mutation_is_storage_wired_on_a_fresh_authority paper_layout_rejects_malformed_document_id_as_bad_request write_path_roundtrips_are_consistent_on_a_fresh_authority

test-tool-presentation-contract: ## Verify real Rust engine events through LiveProjection into frontend tool-round presentation
	$(RUST_TEST_PARALLEL) -p tofu-core-rs --test engine_loop -- execute_batch_children_reach_the_live_projection_as_real_rounds
	$(RUST_TEST_PARALLEL) -p tofu-core-rs --lib -- execute_batch_publishes_child_live_events execute_program_publishes_synthetic_parent_and_children live_projection_folds_readonly_tool_lifecycle_into_one_rich_row live_projection_folds_mutating_effect_and_guidance_gates_without_duplication live_projection_preserves_narration_on_non_discard_reset_and_folds_programs
	npx vitest run frontend/src/conversation/presentation/view-model/rust-projection.fixture.test.ts frontend/src/conversation/presentation/view-model/program-blocks.test.ts frontend/src/conversation/presentation/execution-gateway.test.ts

test-mcp: ## Verify the native MCP client and recorded stdio sessions
	$(RUST_TEST_PARALLEL) -p tofu-mcp

test-runtime-ops: ## Verify native process, desktop and rootless runtime tools
	$(RUST_TEST_PARALLEL) -p tofu-runtime-ops

test-harness-index: ## Verify hybrid search recall, cache parity and latency
	$(RUST_TEST_PARALLEL) -p tofu-harness-index

test-chaos: test-engine-recovery test-storage-recovery ## Exercise real engine and storage process recovery

test-engine-recovery: ## Exercise the resident engine and its recovery contracts
	$(RUST_TEST_PARALLEL) -p tofu-engine-e2e --test engine_resident_serve --then -p tofu-core-rs --test engine_restart_projection --test engine_storage_v2

test-storage-recovery: ## Verify that an acknowledged write survives abrupt storage exit
	$(RUST_TEST) -p tofu-db --test online_backup_process restarted_daemon_recovers_an_acknowledged_write_and_can_back_it_up

robustness-check: ## Run the deterministic hardening suites: catalog paging, refusal diagnostics, atomic JSON persistence, coordination chaos, mailbox replay
	$(RUST_TEST_PARALLEL) -p tofu-db --lib -- catalog_page recency turn_create_pair_refusals_name_the_fence
	$(RUST_TEST_PARALLEL) -p tofu-storage-client --lib --then -p tofu-project --test coordination_chaos --then -p tofu-turn-lifecycle --test mailbox_chaos
	$(RUST_TEST_PARALLEL) -p tofu-sql-authority --lib -- catalog_page
	$(RUST_TEST_PARALLEL) -p tofu-core-rs --lib -- list_conversations_tests
	$(RUST_TEST_PARALLEL) -p tofu-core-utils --lib -- json_store

test-slow: test-native ## Run composed runtime suites, including process tests

test-visual: build-frontend-tools ## Verify production bundle startup in Chromium
	npm run build:frontend

test-e2e: test-api test-chaos test-trading-e2e ## Run HTTP and process-recovery integration suites

test-skill-runtime: ## Verify the resident skill provider with local Node fixtures
	$(RUST_TEST) -p tofu-core-rs --lib engine::serve::automation::skill_source -- --include-ignored
	$(RUST_TEST) -p tofu-engine-e2e --test engine_resident_serve automation_skills:: -- --include-ignored

test-all: test-full contracts-check package-map-check docs-paths-check test-frontend test-sdk test-skill-runtime ## Run Rust, browser, SDK and contract verification

test-coverage: ## Run the recorded line/function coverage floors for contract and execution owners
	@command -v cargo-llvm-cov >/dev/null 2>&1 || { \
		echo "cargo-llvm-cov is required: cargo install cargo-llvm-cov --locked" >&2; \
		exit 1; \
	}
	$(CARGO) llvm-cov --locked --offline -p tofu-front-host --tests --summary-only \
		--fail-under-lines 58 --fail-under-functions 57
	$(CARGO) llvm-cov --locked --offline -p tofu-contracts --tests --summary-only \
		--fail-under-lines 79 --fail-under-functions 72
	$(CARGO) llvm-cov --locked --offline -p tofu-compaction --tests --summary-only \
		--fail-under-lines 84 --fail-under-functions 81
	$(CARGO) llvm-cov --locked --offline -p tofu-business-domains --tests --summary-only \
		--fail-under-lines 79 --fail-under-functions 75
	$(CARGO) llvm-cov --locked --offline -p tofu-turn-lifecycle --tests --summary-only \
		--fail-under-lines 87 --fail-under-functions 84
	$(CARGO) llvm-cov --locked --offline -p tofu-channels-router --tests --summary-only \
		--fail-under-lines 78 --fail-under-functions 68
	$(CARGO) llvm-cov --locked --offline -p tofu-runtime-ops --tests --summary-only \
		--fail-under-lines 86 --fail-under-functions 74
	$(CARGO) llvm-cov --locked --offline -p tofu-core-utils --tests --summary-only \
		--fail-under-lines 78 --fail-under-functions 71
	$(CARGO) llvm-cov --locked --offline -p tofu-orchestration --tests --summary-only \
		--fail-under-lines 76 --fail-under-functions 76
	$(CARGO) llvm-cov --locked --offline -p tofu-xtask --tests --summary-only \
		--fail-under-lines 80 --fail-under-functions 67
	$(CARGO) llvm-cov --locked --offline -p tofu-runtime --tests --summary-only \
		--fail-under-lines 86 --fail-under-functions 78
	$(CARGO) llvm-cov --locked --offline -p tofu-core-rs --lib --summary-only \
		--fail-under-lines 49 --fail-under-functions 43
	$(CARGO) llvm-cov --locked --offline -p tofu-server --lib --summary-only \
		--fail-under-lines 60 --fail-under-functions 48

test-source-bound: ## Build and verify the native engine and SQL binaries from a clean Git snapshot
	@$(XTASK_RUN) native-proof engine-wire
	@$(XTASK_RUN) native-proof sql-wire

build-frontend-tools:
	@true

test-frontend: build-frontend-tools ## Build and test the browser against the Rust contracts
	npm run check:frontend:all

test-sdk: ## Build and test the public TypeScript SDK
	npm --prefix clients/typescript run build
	npm --prefix clients/typescript test

contracts: ## Generate all Rust/TS/Kotlin/Swift/C/JSON contract artifacts and golden fixtures
	$(XTASK_RUN) contracts

contracts-check: ## Check all generated contract artifacts and golden fixtures
	$(XTASK_RUN) contracts --check

package-map: ## Generate docs/PACKAGE_MAP.md from first-party Cargo manifests
	$(XTASK_RUN) package-map

package-map-check: ## Check docs/PACKAGE_MAP.md freshness and crate owner guides
	$(XTASK_RUN) package-map --check

package-map-baseline: ## Accept the current crates without an owner guide
	$(XTASK_RUN) package-map --write-guides-baseline

docs-paths: ## Report stale repository paths in tracked Markdown
	$(XTASK_RUN) docs-paths

docs-paths-baseline: ## Tighten docs/stale_paths_baseline.json to the current stale counts
	$(XTASK_RUN) docs-paths --write-baseline

docs-paths-check: ## Check the docs path baseline and catalog references
	$(XTASK_RUN) docs-paths --check

architecture-check: ## Verify the normal dependency graph and storage-engine boundary
	$(XTASK_RUN) architecture

guardrails-check: ## Enforce production lock-poison/unwrap ratchets, resource policy coverage, and zero-Python gate
	node scripts/check_chassis_guardrails.mjs
	node --test scripts/check_chassis_guardrails.test.mjs

guardrails-baseline: ## Tighten docs/chassis_guardrails_baseline.json to current production panic counts
	node scripts/check_chassis_guardrails.mjs --write-baseline

bench: ## Run the pure-Rust reproducible benchmark suite (release profile)
	$(XTASK_RUN) bench --release

retired-tests-check: ## Verify the deleted-Python-test coverage ledger against Git history
	$(XTASK_RUN) retired-tests --git

lint: fmt ## Formatting gate across the entire workspace

fmt: ## Check Rust formatting across all workspace crates
	$(CARGO) fmt --all -- --check

clippy: ## Run clippy across the entire unified workspace
	$(CARGO) clippy --workspace --all-targets --locked --offline

healthcheck: ## Run the Rust healthcheck
	$(TOFU) healthcheck

stop: ## Stop the running Tofu server through the Rust manager
	$(TOFU) ctl stop

ci: fmt check-rust-locks package-map-check docs-paths-check architecture-check guardrails-check contracts-check test-full test-frontend ## Run formatting, lock/map/doc/contract/guardrail gates, full workspace tests, and frontend verification

smoke: ## Rust smoke tests
	$(CARGO) test --workspace --locked --offline -- smoke
