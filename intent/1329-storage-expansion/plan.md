# Implementation plan: PVC storage expansion via orphan-recreate recovery

Derived from: `spec.md` at b1c99eb

## Repository findings

- StatefulSet volumeClaimTemplates are immutable in Kubernetes; the API server
  rejects updates with 422.
- PVCs can be expanded in-place if the storage class supports `allowVolumeExpansion`.
- StatefulSets can be deleted with `PropagationPolicy: Orphan` to preserve pods and PVCs.
- The operator's status conditions use `update_conditions` to upsert conditions into
  the full array, preserving siblings and transition times.

## Files and components

- `libs/operator/src/kanidm/reconcile/statefulset.rs`: volume claim classification
  (`classify_volume_claim_change`, `VolumeClaimChange`, `StorageSizeChange`).
- `libs/operator/src/kanidm/reconcile/mod.rs`: orphan-recreate recovery path,
  `expand_pvcs`, `is_volume_expansion_unsupported`.
- `libs/operator/src/kanidm/reconcile/status.rs`: `StorageExpansion` condition,
  `patch_storage_expansion_not_supported`, `has_storage_expansion_not_supported`.
- `libs/operator/src/kanidm/crd.rs`: CRD definition (CEL rules removed for storage).
- `tests/e2e/`: e2e tests for orphan-recreate recovery.
- `Documentation/`: user-facing documentation.

## Ordered implementation steps

1. **b1c99eb**: Implement PVC expansion for storage size increases.
   - Remove CEL immutability rules for storage in the CRD.
   - Add `classify_volume_claim_change` to detect storage-only changes.
   - Implement `expand_pvcs` to patch PVCs in-place.

2. **438b6d0**: Stabilize PVC expansion tests with standard setup pattern.

3. **1b8969f**: Implement orphan-recreate recovery for PVC expansion.
   - Detect 422 from StatefulSet apply.
   - Patch PVCs, validate replacement, re-classify, orphan-delete STS, recreate.

4. **dd1a636**: Add e2e tests for orphan-recreate recovery and pod preservation.

5. **f0d33e7**: Document PVC expansion behavior and StatefulSet recreation.

6. **56f1fdf**: Normalize API-defaulted fields in volume claim classification.

7. **5eebe3c**: Regenerate example YAML with updated storage docs.

8. **34d77e0**: Route cache-hit storage expansion to live recovery path.

9. **c02aacf**: Box statefulset reconcile future to avoid test stack overflow.

10. **8497cc0**: Detect unsupported PVC expansion and record `StorageExpansion` condition.
    - Add `is_volume_expansion_unsupported` to detect 403 "must support resize".
    - Add `patch_storage_expansion_not_supported` to record the condition.
    - Add `has_storage_expansion_not_supported` to skip retry for same generation.

11. **49ded1b**: Update storage expansion documentation.

12. **c67470a**: Fix defects in unsupported-expansion handling.
    - Defect 1: `patch_storage_expansion_not_supported` used `Patch::Merge` with
      only the `StorageExpansion` condition, wiping sibling conditions. Fixed by
      reading the live Kanidm's conditions, upserting `StorageExpansion` into the
      full array, and patching the complete array.
    - Defect 2: Condition message listed all PVC names instead of the failing PVC.
      Fixed by using the error's context string.
    - Added unit tests for sibling preservation and transition time retention.

## Dependencies and coordination

None.

## Risks and blast radius

- Orphan deletion of the StatefulSet is a destructive operation; if the recreation
  fails, pods may be left without a managing StatefulSet. Mitigated by validating
  the replacement via dry-run before deletion.
- PVC expansion is irreversible; if the expansion fails, the PVC remains at the
  original size. Mitigated by checking the storage class's `allowVolumeExpansion`
  before attempting expansion.

## Alternatives rejected

- **Manual PVC deletion and recreation**: Error-prone, risks data loss.
- **StatefulSet rolling update**: Not supported for volumeClaimTemplate changes.
- **Operator-managed storage class migration**: Out of scope; users must choose a
  storage class that supports expansion.

## Verification

- `make lint`: zero warnings.
- `KANIDM_DEV_YOLO=1 cargo test -p kaniop-operator --lib`: 346 tests pass.
- `cargo check -p kaniop-e2e-tests --features e2e-test`: compiles.
- CI e2e shards: `kanidm-core`, `kanidm-ha`, etc.

## Rollback

Revert the CR spec to the previous storage size. The operator does not shrink PVCs,
so manual intervention is required to remove the `StorageExpansion=False` condition.

## Deviations

None.
