.PHONY: build-podman test-unit test-contracts test-integration test-system test-property \
	test-security test-load test-load-smoke test-duration test-baseline \
	test-live test-all test-coverage-gap check-no-memory-public check-no-ignored-tests \
	repo-guards-absent check-backup-manifest

PYTHON ?= python3
PIP ?= $(PYTHON) -m pip
PYTEST ?= $(PYTHON) -m pytest
PODMAN ?= podman
PODMAN_BUILD_IMAGE ?= docker.io/library/rust:1

build-podman:
	command -v $(PODMAN) >/dev/null
	mkdir -p "$(HOME)/.cargo/registry"
	$(PODMAN) run --rm \
		-v "$(CURDIR)":/work \
		-v "$(HOME)/.cargo/registry":/usr/local/cargo/registry \
		-w /work \
		-e CARGO_TARGET_DIR=/work/target-podman-linux \
		$(PODMAN_BUILD_IMAGE) \
		bash -lc '. /usr/local/cargo/env && export DEBIAN_FRONTEND=noninteractive && apt-get update -qq && apt-get install -y --no-install-recommends cmake >/dev/null && cargo build --release -p ferrosa-memory-mcp'

# Two guards hold this checkout to rules about its own CI and remotes, and
# their scripts are not in every checkout of this Makefile. Where the scripts
# are missing test-unit says so on every run instead of failing on a file it
# was never given. Calling either target directly still fails loudly there.
ifneq ($(wildcard scripts/guard-no-memory-public.sh),)
REPO_GUARDS := check-no-memory-public check-no-ignored-tests
else
REPO_GUARDS := repo-guards-absent
endif

# Tests run through cargo-nextest: its default profile (.config/nextest.toml)
# leaves out the tests in needs_<requirement> and slow modules. Plain `cargo
# test` would run those too, and they fail loudly without their requirement.
test-unit: check-viz-theme check-backup-manifest $(REPO_GUARDS)
	cargo nextest run --workspace --all-features --lib

repo-guards-absent:
	@echo "make: scripts/guard-no-memory-public.sh is not in this checkout; skipping check-no-memory-public and check-no-ignored-tests"

# No #[ignore] anywhere, and every needs_* / slow module has a profile and a CI
# step. The second line is the guard's own contract test.
check-no-ignored-tests:
	bash .github/scripts/check-no-ignored-tests.sh
	bash .github/scripts/test-check-no-ignored-tests.sh

# Every clone, pin and download in this checkout names its own repository; see
# scripts/guard-no-memory-public.sh.
check-no-memory-public:
	bash scripts/guard-no-memory-public.sh
	bash tests/test_guard_no_memory_public.sh

# backup-memory.sh's retention classifier.
check-backup-manifest:
	bash tests/test_backup_manifest_status.sh

# The two light-theme token blocks in the web assets are duplicated because CSS
# cannot alias one from the other, and duplicated blocks drift. They already did
# once, silently — a token added to the explicit block never reached the
# prefers-color-scheme copy, which only shows up on a light-preference host with
# no saved choice.
check-viz-theme:
	python3 scripts/check-viz-theme.py

test-contracts:
	cargo nextest run --workspace --all-features --test shared_http_deployment_spec --test expert_system_rules_spec --test expert_system_governance_spec --test tool_catalog_contract --test telemetry_files --test migration_drift
	cargo nextest run -p ferrosa-memory-mcp --test config_startup -E 'test(readiness_names_pending_contract_even_with_a_listening_database_socket)'

# The cluster tests, against the isolated test cluster (never the live one).
# The other requirement profiles (needs_auth_node, needs_tmux, ...) are listed
# in .config/nextest.toml; run each with `cargo nextest run --profile <name>`.
test-live:
	./scripts/start-test-cluster.sh
	export $$(./scripts/start-test-cluster.sh --env) && \
		cargo nextest run --workspace --all-features --profile needs_cluster

# tests/unit existed and NOTHING ran it: test-all listed test-unit (cargo),
# contracts (cargo), integration, system, property and security, and none of
# them is this directory. Tests that never execute are worse than absent — they
# read as coverage.
#
# NOT in test-all yet, and that is deliberate rather than an oversight. Running
# it for the first time on 2026-09-01 found THREE failures in tests that had
# never once executed, none of them related to the change that added this
# target. Wiring it in before they are dealt with would hand everyone a red
# build for pre-existing rot. Fix them, then add this to test-all.
test-unit-python:
	$(PYTEST) tests/unit -v

test-integration:
	$(PYTEST) tests/integration -v

test-system:
	$(PYTEST) tests/system -v

test-property:
	$(PYTEST) tests/property -v

test-security:
	$(PYTEST) tests/system/test_shared_http_workbench.py -v -k "t_s_007 or t_s_008"

test-load-smoke:
	locust -f tests/load/locustfile.py --headless --config tests/load/profiles/smoke.json

test-load:
	locust -f tests/load/locustfile.py --headless --config tests/load/profiles/load.json

test-duration:
	cd tests/duration && $(PYTHON) run_duration_test.py --config config.yaml

test-baseline:
	cd tests/duration && $(PYTHON) run_duration_test.py --baseline --config config.yaml

test-all: test-unit test-contracts test-integration test-system test-property test-security

test-coverage-gap:
	$(PYTHON) scripts/coverage_gap.py specs/test-specification.md crates/ferrosa-memory-core/tests tests

# The open-source stack in a Lima VM, built from source (vm/oss/README.md).
# FERROSA_SRC is the Ferrosa checkout to build; default ../ferrosa.
.PHONY: vm-oss-up vm-oss-smoke vm-oss-evals
FERROSA_SRC ?= ../ferrosa
vm-oss-up:
	vm/oss/up.sh --ferrosa-src "$(FERROSA_SRC)"
vm-oss-smoke:
	vm/oss/smoke.sh
vm-oss-evals:
	vm/oss/run-evals.sh
