# Specification: PVC storage expansion via orphan-recreate recovery

Derived from: `intent.md` at b1c99eb

## Required behavior

1. **CEL immutability rules removed for storage**: The validating webhook and CRD
   CEL rules no longer reject changes to `volumeClaimTemplates[].spec.resources.requests.storage`.
   Only non-storage fields remain immutable.

2. **Size-only increases trigger native StatefulSet apply attempt**: When the
   StatefulSet's volumeClaimTemplates change only in storage size (increase), the
   operator first attempts a native StatefulSet apply. If the API server rejects
   it (422 immutable), the orphan-recreate recovery path activates.

3. **Orphan-recreate recovery**:
   - Patch each PVC's `spec.resources.requests.storage` to the desired size.
   - If the patch fails with 403 "must support resize", record a
     `StorageExpansion=False` condition with reason `VolumeExpansionNotSupported`
     and `observedGeneration`, then return Ok (no retry until spec generation changes).
   - Validate the replacement StatefulSet via dry-run CREATE.
   - Re-read and re-classify the StatefulSet; if no longer a storage expansion, apply normally.
   - Delete the StatefulSet with `PropagationPolicy: Orphan` (pods and PVCs survive).
   - Apply the desired StatefulSet; pods adopt the expanded PVCs without restarting.

4. **Decreases rejected**: Storage size decreases are classified as
   `StorageSizeChange::Shrink` and return an error with a clear message.

5. **Unsupported storage class condition**:
   - `StorageExpansion=False` with reason `VolumeExpansionNotSupported`.
   - `observedGeneration` set to the Kanidm's current generation.
   - Reconcile succeeds; no retry until spec generation changes.
   - The condition is preserved by `generate_status_conditions` while the generation
     matches; dropped when the generation changes (user edits the spec).
   - The condition is upserted into the full conditions array (read-modify-write),
     preserving sibling conditions (Available, Progressing, Initialized, ReplicaFailure)
     and their `lastTransitionTime` when unchanged.

## Acceptance criteria

- `make lint` passes with zero warnings.
- 346+ unit tests pass, including:
  - Volume claim classification (expansion, shrink, no-change, mixed).
  - Orphan-recreate recovery routing.
  - Unsupported expansion detection (403 with "must support resize").
  - Sibling conditions preserved by the upsert helper.
  - Transition time preserved when condition is unchanged.
- E2e tests verify the orphan-recreate path and pod preservation.

## Design

The operator classifies StatefulSet volumeClaimTemplate changes into:
- `NoChange`: no action.
- `StorageSizeOnly(Expansion)`: attempt native apply, then orphan-recreate recovery.
- `StorageSizeOnly(Shrink)`: error.
- `Mixed`: error (non-storage fields changed).

The orphan-recreate recovery patches PVCs, validates the replacement, re-classifies,
deletes the StatefulSet with orphan propagation, and applies the desired StatefulSet.

## Interfaces and data

- CRD: `Kanidm.spec.volumeClaimTemplates[].spec.resources.requests.storage` is now mutable.
- Status condition: `StorageExpansion` with status `False`, reason `VolumeExpansionNotSupported`.
- Error messages: clear indication of which PVC failed and why.

## Security and privacy

No security or privacy implications. The operator patches PVCs and StatefulSets
using existing RBAC permissions.

## Kubernetes, upgrade, and compatibility considerations

- The operator requires Kubernetes 1.27+ for StatefulSet orphan deletion.
- Storage classes must have `allowVolumeExpansion: true` for expansion to succeed.
- The orphan-recreate path is idempotent and safe to retry.

## Operational behavior and rollback

- If expansion fails, the `StorageExpansion=False` condition is recorded and the
  reconcile succeeds. The operator does not retry until the spec generation changes.
- To rollback, revert the CR spec to the previous storage size; the operator does
  not shrink PVCs, so manual intervention is required.

## Concerns and unresolved questions

- Out-of-band convergence at the same generation leaves the `StorageExpansion=False`
  condition until the next spec change. This is acceptable because the condition
  accurately reflects the operator's inability to expand at that generation.
- The success path is not e2e-covered because kind local-path cannot expand volumes;
  unit tests pin routing and classification.
