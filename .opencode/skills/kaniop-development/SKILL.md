---
name: kaniop-development
description: Kaniop architecture, Rust controller conventions, commands, testing, and repository workflows. Use when changing Kaniop source code, tests, CRDs, configuration, or documentation.
---

# Kaniop development

Detailed project guidance for agents working with code in this repository.

## Project Overview

Kaniop is a Kubernetes operator for managing Kanidm identity services. It provides declarative management of Kanidm clusters and identity resources (persons, groups, OAuth2 clients, service accounts) through Kubernetes Custom Resources.

**Tech Stack**: Rust (edition 2024), Cargo workspace, Kubernetes controller-runtime (kube-rs), Kanidm client SDK, Helm charts, Kind for e2e testing.

## Essential Commands

### Development Workflow
```bash
# Lint and format check (must pass with zero warnings)
make lint

# Run unit tests (includes lint)
make test

# Build debug binaries (kaniop and kaniop-webhook)
make build

# Build optimized release binaries
make release

# Regenerate CRDs after any CRD spec changes (REQUIRED)
make crdgen

# Regenerate example YAML files (do not hand-edit examples/)
make examples

# Update version across workspace and Helm chart
make update-version
```

### Testing

```bash
# Integration tests (requires Tempo tracing container)
make integration-test

# Create Kind cluster, build images, install operator
make e2e

# Run e2e tests (requires Kind cluster from `make e2e`)
make e2e-test

# Rapid iteration: rebuild operator and reload into Kind cluster
make update-e2e-kaniop

# Clean e2e resources but keep cluster
make clean-e2e

# Delete Kind cluster completely
make delete-kind
```

### Test a Single e2e Test
```bash
# After `make e2e` has created the cluster:
RUST_TEST_THREADS=16 cargo test -p kaniop-e2e-tests --features e2e-test <test_name>
```

### Run One e2e Shard Locally
```bash
# After `make e2e` has created the cluster:
make e2e-test-shard SHARD=kanidm-core

# Verify shard filters still cover every test (run after adding/removing tests):
make check-e2e-shards
```

Valid shards: `kanidm-core`, `kanidm-ha`, `kanidm-backup`, `kanidm-restore`, `kanidm-restore-hardening`, `oauth2`, `radius`, `resources`, `misc`. Shard filters are defined in the Makefile (`E2E_SHARD_FILTER_*` / `E2E_SHARD_SKIP_*`) and consumed by the CI `e2e` job matrix in `.github/workflows/rust.yml`.

### Build and Push Images
```bash
# Build single-arch local images
make images

# Build and push multi-arch images (amd64, arm64)
make push-images
```

## Architecture

### Workspace Structure

**Binaries** (`cmd/`):
- `cmd/operator`: Main operator binary with multiple controllers
- `cmd/webhook`: Validating admission webhook
- `cmd/crdgen`: CRD generator (outputs to `charts/kaniop/crds/crds.yaml`)
- `cmd/examples`: Example YAML generator (outputs to `examples/`)

**Libraries** (`libs/`):
- `libs/operator`: Core operator framework (controller runner, metrics, telemetry, Kanidm cluster CRD)
- `libs/person`: KanidmPersonAccount controller and reconciler
- `libs/group`: KanidmGroup controller and reconciler
- `libs/oauth2`: KanidmOAuth2 controller and reconciler
- `libs/service-account`: KanidmServiceAccount controller and reconciler
- `libs/radius`: KanidmRadiusServer controller (`kaniop-radius`); provisions a Kanidm service account and read-only API token, an immutable config Secret, a Deployment and a UDP Service. It is not a plain identity controller: logic lives in `reconcile/` (pure planners such as `token.rs`, plus `workload.rs`, `config.rs`) and is covered by e2e shard `radius`
- `libs/k8s-util`: Kubernetes client utilities, error types, patch helpers

**Tests** (`tests/`):
- `tests/e2e/`: End-to-end tests with feature flag `e2e-test`
- `tests/integration/`: Integration tests with feature flag `integration-test`

**Important**: Never use both feature flags together.

### Controller Pattern

Each identity resource follows the same pattern:
1. **CRD** (`crd.rs`): Defines the Kubernetes Custom Resource
2. **Controller** (`controller.rs`): Sets up the kube-rs controller with watchers and reconciler
3. **Reconciler** (`reconcile.rs`): Implements the reconciliation logic using Kanidm client SDK

All controllers:
- Use exponential backoff on errors via `backoff_reconciler!` macro
- Share a common `Context` trait pattern with `IdmClientContext` and `BackoffContext`
- Access Kanidm via `KanidmClient` cached per-cluster
- Report metrics via Prometheus client

### Key Components

**libs/operator/src/controller.rs**: Core controller infrastructure
- `State`: Shared state across all controllers (metrics registry, Kanidm client cache)
- `Context` trait: Provides access to k8s client, metrics, Kanidm client
- `create_subscriber()`: Sets up controller with retry backoff

**libs/operator/src/kanidm/**: Kanidm cluster management
- `controller.rs`: Reconciles Kanidm StatefulSet, Services, PVCs
- `crd.rs`: Kanidm cluster CRD definition
- `reconcile/`: Stateful set, service, secret management logic

**libs/k8s-util/src/error.rs**: Centralized error handling
- `Error` enum for all controller errors
- `Result<T>` type alias used throughout

### Reconciliation Flow

1. Kubernetes watch event triggers reconciler
2. Reconciler retrieves Kanidm client from shared cache (via `Context::get_idm_client()`)
3. Reconciler performs idempotent operations against Kanidm API
4. Controller tracks backoff state on errors, retries with exponential backoff
5. Status updates written back to CR

### e2e Testing

- **Cluster**: Kind cluster named `chart-testing` (context: `kind-chart-testing`)
- **Namespace**: `kaniop`
- **Test execution**: Runs in serial per-resource (`RUST_TEST_THREADS=16` for parallel tests, override via `E2E_TEST_THREADS`)
- **Diagnostics**: On failure, operator logs dumped automatically
- **Image tagging**: Uses git SHA as version tag

#### e2e Iteration Workflow

When iterating on code changes with e2e tests:

1. **Initial setup** (once per session):
   ```bash
   make e2e  # Creates Kind cluster, builds images, installs operator
   ```

2. **Rapid iteration cycle**:
   ```bash
   # After code changes, rebuild and reload operator into cluster
   make update-e2e-kaniop

   # Run a specific test
   RUST_TEST_THREADS=16 cargo test -p kaniop-e2e-tests --features e2e-test <test_name>

   # Or run all e2e tests
   make e2e-test
   ```

3. **Cleanup between test runs** (if tests fail with "already exists" errors):
   ```bash
   # Clean up leftover test resources but keep cluster running
   make clean-e2e

   # Then re-run tests
   make e2e-test
   ```

4. **Delete specific leftover resources** (for targeted cleanup):
   ```bash
   kubectl delete kanidmgroup <name> -n default --ignore-not-found=true
   kubectl delete kanidmpersonaccount <name> -n default --ignore-not-found=true
   kubectl delete kanidmoauth2client <name> -n default --ignore-not-found=true
   kubectl delete kanidmserviceaccount <name> -n default --ignore-not-found=true
   kubectl delete kanidm <name> -n default --ignore-not-found=true
   ```

5. **Full reset** (when cluster is in bad state):
   ```bash
   make delete-kind && make e2e
   ```

**Common e2e test failure patterns**:
- `"already exists"` errors → Run `make clean-e2e` to remove leftover resources
- `"admission webhook denied"` with duplicate message → Previous test didn't clean up; delete the specific resource
- Tests pass individually but fail in batch → Resource name collision; ensure test names are unique
- `kind create cluster` → `failed to bind host port for 0.0.0.0:443/...: address already in use` →
  the runner still holds the ingress host ports (teardown race of a previous run, or a leaked
  `docker-proxy`). `make e2e` runs `tests/e2e/scripts/wait-host-ports-free.sh` before each attempt
  to reclaim orphaned listeners and wait for the ports; the script names the holder if it stays busy.

## Development Practices

### Code Style
- **Imports**: Always at top-level, grouped: std → external crates → internal crates → crate-local
- **Never inline imports** within functions or impl blocks
- **Async**: Never block Tokio runtime; use retry/backoff for transient failures
- **Performance**: Avoid unnecessary `clone`, prefer references and iterators
- **Error handling**: Use `anyhow::Context` for error wrapping, domain-specific error enums

### Helm Chart Changes Workflow
1. Modify `charts/kaniop/values.yaml` — add value with YAML doc comments
2. Update `charts/kaniop/values.schema.json` — add matching JSON schema entry
3. Update relevant template(s) in `charts/kaniop/templates/`
4. Add unit tests in `charts/kaniop/tests/` — test both default and custom values
5. Run `helm unittest charts/kaniop` to verify

### Operator Configuration Pattern
When adding a new operator config via env var:
1. Add clap arg with `#[arg(long, default_value = "...", env)]` in `cmd/operator/src/main.rs`
2. Add global `OnceLock` getter/setter in `libs/operator/src/controller/mod.rs`
3. Call setter in `main()` after args parsing
4. Import and use in reconcilers via `crate::controller::function_name`

### CRD Changes Workflow
1. Modify CRD in `libs/*/src/crd.rs`
2. Run `make crdgen` to regenerate `charts/kaniop/crds/crds.yaml`
3. If version bump needed, run `make update-version`
4. Never hand-edit generated CRD files
5. Verify map-typed fields against *Empty Map Fields and Server-Side Apply* below
6. Verify new enum values, defaults and descriptions against *YAML 1.1 Scalar Ambiguity in Generated CRDs* below

### Empty Map Fields and Server-Side Apply

Kubernetes server-side apply **drops an empty granular map**: applying `field: {}` over a live `field: {a: b}` removes the field (it is stored as `null`), because structured-merge-diff only keeps a map that still has owned entries. The controller cannot tell `Some({})` from `None`.

Any CRD map field where an empty map must mean something different from the field being absent (e.g. `sshPublicKeys: {}` = revoke all managed keys, absent = don't manage) **must** be annotated as an atomic map via schemars `extend`:

```rust
#[cfg_attr(feature = "schemars", schemars(extend("x-kubernetes-map-type" = "atomic")))]
#[serde(skip_serializing_if = "Option::is_none")]
pub ssh_public_keys: Option<BTreeMap<String, String>>,
```

With `x-kubernetes-map-type: atomic` the map is a single SSA ownership unit: `{}` survives apply and an omitted field still deserializes to `None`. No operator logic change is needed.

Client-side apply (`kubectl apply -f`, JSON merge patch) is **not** affected — it preserves `{}` — so unit tests and CSA-based flows will not catch this bug; only SSA/e2e will. Assert the annotation in a `cmd/crdgen` schema test. Reference implementation: `ssh_public_keys` in `libs/person/src/crd.rs` with `person_ssh_public_keys_has_atomic_map_type` in `cmd/crdgen/src/main.rs`.

Symptoms look like a reconciler race where an empty map never revokes anything. Inspect the stored object (`kubectl get <cr> -o jsonpath='{.spec.<field>}'`) before chasing operator logic — if it reads `null`, the field is missing the atomic annotation.

### YAML 1.1 Scalar Ambiguity in Generated CRDs

`cmd/crdgen` writes the CRDs with `serde_yaml`, which quotes scalars according to the YAML 1.2 core schema. The Kubernetes toolchain (`kubectl`, Helm, Argo CD) reads manifests with a YAML 1.1 parser, which resolves more plain scalars to non-strings: `off`, `on`, `yes`, `no`, `y` and `n` become booleans, `null` and `~` become null, and `1_000`, `12:34` or `2001-12-14` become numbers, sexagesimal values or timestamps. An enum value such as `off` therefore reaches a YAML 1.1 reader as `false`, and the generated CRD no longer describes the same schema.

This is invisible to unit tests that compare two YAML documents, because both are parsed by the same version, and it only bites when the generated file and a value parsed from it (or built in Rust, as `cmd/crd-migrator` does) are compared. `cmd/crdgen/src/yaml.rs` is the serializer that avoids it: keep using `serialize_crd` for CRD output, and when adding a serializer or a generated manifest, quote every scalar whose plain form does not resolve back to the same string. Assert it by round-tripping the generated document and checking that no ambiguous value is written plain — see `generated_crds_round_trip_without_changing_scalar_types` in `cmd/crdgen/src/main.rs`.

Do not emit `!str off` (a tagged `serde_yaml::Value`) to force the string type: `sigs.k8s.io/yaml` accepts it, but PyYAML and js-yaml reject the unknown tag.

### Examples
- `cmd/examples` should always include values for the CRD fields they demonstrate.
- Prefer using real, representative values or explicit defaults (when known) instead of leaving fields empty, `null`, or omitted.
- When introducing new optional fields, update the example generator so users can see the default/expected shape immediately.
- **Never add explanatory comments in example code** (`cmd/examples/src/*.rs`). Comments in Rust code are NOT rendered in the generated YAML output.
- **All field documentation must be in CRD definitions** (`libs/*/src/crd.rs`). CRD doc comments (`///`) are extracted by the schema generator and rendered in YAML.
- Set new fields to `Some(...)` with concrete values, not `None`, so they appear in generated YAML documentation.
- Run `make examples` after modifying example code or CRD definitions.

### Dependencies
- Add shared dependencies to `[workspace.dependencies]` in root `Cargo.toml`
- Minimize new dependencies; only add if no internal equivalent exists
- Use specific versions for reproducibility

### Testing Strategy
- **Unit tests**: Test individual functions and modules
- **Integration tests**: Test with external services (e.g., Tempo tracing)
- **e2e tests**: Primary testing method; full operator behavior in Kind cluster

### Feature Requirements
- All new features **must** include e2e tests in `tests/e2e/`
- All new features **must** be documented with examples in `cmd/examples/`
- Run `make examples` to regenerate example YAML files after adding/modifying examples

### Robustness Requirements
Handle these scenarios gracefully:
- Empty CR lists
- Deletion during reconciliation
- Transient 5xx errors and timeouts from Kanidm/K8s APIs
- Context cancellation
- Idempotent operations (repeated reconcile should be safe)
- Upgrade version skew

## Common Pitfalls

- **Forgetting `make crdgen`** after CRD changes → version mismatch errors
- **Hand-editing generated files** in `examples/` or `charts/kaniop/crds/`
- **CRD map field without `x-kubernetes-map-type: atomic`** → server-side apply drops an empty map (`{}` becomes `null`), the controller reads `None` instead of "empty"; only e2e/SSA exposes this, see *Empty Map Fields and Server-Side Apply*
- **Plain `off`/`on`/`y`/`1_000` in a generated CRD** → a YAML 1.1 reader (`kubectl`, Helm, Argo CD) resolves it to a boolean or a number and the schema changes meaning; use `serialize_crd`, see *YAML 1.1 Scalar Ambiguity in Generated CRDs*
- **Running e2e tests without Kind context** → wrong cluster targeted
- **Mixing test feature flags** (`integration-test` + `e2e-test` → compilation error)
- **Blocking calls in async code** → runtime stalls
- **Not checking `make lint`** before committing → CI failure

## CI/CD

- **Linting**: `make lint` must pass with zero clippy warnings
- **Testing**: All tests run via `make test`
- **Commit format**: Conventional Commits (feat, fix, docs, chore, etc.) with a scope from `.commitlintrc.json`
- **Commit scopes**: the Pre-commit job runs commitlint on every PR commit, so unknown scopes fail CI
- **Pre-commit hooks**: Configured via `.pre-commit-config.yaml`
- **Auto-updates**: Renovate handles dependency updates

### PR Workflow

1. Run `make lint` and `make test` locally before pushing.
2. Do **not** run e2e locally; push the PR and let CI run e2e.
3. Wait for CI: `gh pr checks <pr> --watch`.
4. If an e2e CI job fails, reproduce it locally (`make e2e && make e2e-test-shard SHARD=<failing-shard>`), fix, push, and repeat until CI is green.

## Profiles

- **release**: Full optimization (LTO fat, opt-level 3, stripped symbols)
- **release-e2e**: Fast release for e2e (LTO thin, 32 codegen units)
- **e2e**: Debug with thin LTO for faster e2e builds

## Environment Variables

- `VERSION`: Image tag version (default: git SHA)
- `CARGO_TARGET`: Cross-compilation target (default: `x86_64-unknown-linux-gnu`)
- `CARGO_RELEASE_PROFILE`: Cargo profile for release builds (default: `release`)
- `E2E_LOGGING_LEVEL`: Log filter for e2e tests (default: `info,kaniop=debug,kaniop_webhook=debug`)
- `E2E_TEST_THREADS`: Parallel e2e test threads for `make e2e-test` (default: `16`)
- `E2E_WAIT_TIMEOUT_SECONDS`: Timeout for e2e wait conditions (default: `180`)
- `E2E_EVENT_TIMEOUT_SECONDS`: Timeout for waiting on Kubernetes events (default: `10`)
- `E2E_EVENT_POLL_INTERVAL_MILLISECONDS`: Poll interval for event checks (default: `1000`)
- `E2E_HOST_PORTS`: Host ports the kind ingress is published on, reclaimed before `kind create cluster` (default: `80 443`)
- `E2E_PORT_WAIT_TIMEOUT_SECONDS`: How long `tests/e2e/scripts/wait-host-ports-free.sh` waits for those ports (default: `60`)
- `KANIDM_DEV_YOLO=1`: Required for unit, integration, and e2e tests to prevent Kanidm client silent exit with dev profiles
