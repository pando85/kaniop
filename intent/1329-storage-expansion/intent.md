# Intent: Allow PVC storage size increases via CR spec

- Owner: kaniop maintainers
- Status: implemented
- Work item: https://github.com/pando85/kaniop/issues/1329

## Problem

When a user increases the `storage` request in a Kanidm CR's `volumeClaimTemplates`,
the operator's StatefulSet apply fails because StatefulSet volumeClaimTemplates are
immutable. The CR spec and the live PVCs diverge (GitOps drift) with no automated
recovery. Users must manually delete and recreate PVCs or patch the StatefulSet,
which is error-prone and risks data loss.

## Proposed outcome

The operator detects storage-only increases in the CR, expands the existing PVCs
in-place, and recreates the StatefulSet via orphan deletion so pods adopt the
expanded PVCs without restarting. Storage decreases are rejected with a clear
error. When the storage class does not support volume expansion, a
`StorageExpansion=False` condition is recorded and the reconcile succeeds without
retrying until the spec generation changes.

## Affected users and systems

- Kanidm CR users who need to grow persistent volumes.
- GitOps pipelines (Argo CD, Flux) that detect drift between desired and live state.
- Storage classes that support `allowVolumeExpansion: true`.

## Constraints and non-goals

- Storage decreases are not supported (PVCs cannot shrink).
- The operator does not change the storage class of existing PVCs.
- E2E coverage of the success path is limited because kind local-path cannot expand
  volumes; unit tests pin routing and classification.

## Success measures

- `make lint` passes with zero warnings.
- 346+ unit tests pass.
- E2e tests verify the orphan-recreate recovery path and pod preservation.

## Open questions

None.
