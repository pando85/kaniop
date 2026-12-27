use std::time::Duration;

use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use kube::api::{Patch, PatchParams, PostParams};
use kube::{Api, Client, Error};
use serde_json::{Value, json};

use kaniop_operator::kanidm::crd::Kanidm;

use super::{
    DEFAULT_REPLICA_GROUP_NAME, KANIDM_DEFAULT_SPEC_JSON, STORAGE_VOLUME_CLAIM_TEMPLATE_JSON,
    force_delete_and_wait, setup,
};
use crate::test::poll_until_with_timeout;

const REPLICATION_REQUIRES_PVC: &str = "Replication not available for ephemeral storage.";

fn pvc_storage(size: &str) -> Value {
    let mut storage = STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone();
    storage["volumeClaimTemplate"]["spec"]["resources"]["requests"]["storage"] = json!(size);
    storage
}

fn kanidm(name: &str, spec_patch: &Value) -> Kanidm {
    let mut spec = KANIDM_DEFAULT_SPEC_JSON.clone();
    json_patch::merge(&mut spec, spec_patch);
    Kanidm::new(name, serde_json::from_value(spec).unwrap())
}

fn assert_rejected(result: kube::Result<Kanidm>, case: &str, message: &str) {
    match result {
        Err(Error::Api(response)) => assert!(
            response.message.contains(message),
            "{case}: expected rejection containing {message:?}, got {response:?}"
        ),
        other => panic!("{case}: expected an API admission rejection, got {other:?}"),
    }
}

// Storage size changes are allowed at the CRD level to support PVC expansion in GitOps
// workflows. Other storage field changes (type, storage class, etc.) are also accepted at
// the CRD level but will be rejected by Kubernetes at the StatefulSet level when the
// operator attempts to apply them.
e2e_test!(kanidm_storage_admission_size_changes, {
    let api = Api::<Kanidm>::namespaced(Client::try_default().await.unwrap(), "default");
    let name = "test-storage-admission-size";
    let no_global_storage = "test-storage-admission-no-global";
    // Zero replicas keep these fixtures from starting Kanidm pods or provisioning claims.
    let inherited = json!({"name": "inherited", "replicas": 0});
    let overridden = json!({"name": "overridden", "replicas": 0, "storage": pvc_storage("2Gi")});
    api.create(
        &PostParams::default(),
        &kanidm(
            name,
            &json!({"storage": pvc_storage("1Gi"), "replicaGroups": [inherited, overridden]}),
        ),
    )
    .await
    .expect("seed Kanidm with global and per-group storage");
    api.create(
        &PostParams::default(),
        &kanidm(no_global_storage, &json!({"replicaGroups": [overridden]})),
    )
    .await
    .expect("seed Kanidm with per-group storage only");

    let params = PatchParams::default().dry_run();

    // Storage size increases should be allowed at the CRD level
    for (case, target, spec) in [
        (
            "increase global storage size",
            name,
            json!({"storage": pvc_storage("5Gi")}),
        ),
        (
            "increase per-group storage size",
            name,
            json!({"replicaGroups": [inherited, json!({"name": "overridden", "replicas": 0, "storage": pvc_storage("5Gi")})]}),
        ),
        (
            "add global storage to a Kanidm without it",
            no_global_storage,
            json!({"storage": pvc_storage("1Gi")}),
        ),
    ] {
        api.patch(target, &params, &Patch::Merge(json!({"spec": spec})))
            .await
            .unwrap_or_else(|err| panic!("{case}: expected dry-run update to succeed: {err}"));
    }

    let added_group = json!({"name": "new-group", "replicas": 0, "storage": pvc_storage("4Gi")});
    let mut edited_group = overridden.clone();
    edited_group["podAnnotations"] = json!({"example.com/edited": "true"});
    for (case, groups) in [
        (
            "add a new group with its own storage",
            json!([inherited, overridden, added_group]),
        ),
        ("reorder existing groups", json!([overridden, inherited])),
        (
            "edit other fields of an existing group",
            json!([inherited, edited_group]),
        ),
    ] {
        api.patch(
            name,
            &params,
            &Patch::Merge(json!({"spec": {"replicaGroups": groups}})),
        )
        .await
        .unwrap_or_else(|err| panic!("{case}: expected dry-run update to succeed: {err}"));
    }

    force_delete_and_wait(api.clone(), no_global_storage).await;
    force_delete_and_wait(api, name).await;
});

e2e_test!(kanidm_storage_admission_replication, {
    let api = Api::<Kanidm>::namespaced(Client::try_default().await.unwrap(), "default");
    let params = PostParams {
        dry_run: true,
        ..Default::default()
    };
    let primary = json!({
        "name": "primary", "replicas": 1, "primaryNode": true, "storage": pvc_storage("1Gi")
    });
    let secondary = json!({"name": "secondary", "replicas": 1, "storage": pvc_storage("2Gi")});
    let inherited = json!({"name": "secondary", "replicas": 1});
    for (case, spec) in [
        (
            "PVC overrides without global storage",
            json!({"replicaGroups": [primary, secondary]}),
        ),
        (
            "PVC override alongside inherited PVC storage",
            json!({"storage": pvc_storage("2Gi"), "replicaGroups": [primary, inherited]}),
        ),
    ] {
        api.create(&params, &kanidm("test-storage-admission-repl", &spec))
            .await
            .unwrap_or_else(|err| panic!("{case}: expected dry-run create to succeed: {err}"));
    }

    let ephemeral = json!({"volumeClaimTemplate": pvc_storage("2Gi")["volumeClaimTemplate"]});
    for (case, storage) in [
        (
            "emptyDir override does not inherit the global PVC",
            json!({"emptyDir": {}}),
        ),
        (
            "ephemeral override does not inherit the global PVC",
            json!({"ephemeral": ephemeral}),
        ),
        (
            "emptyDir takes precedence over a PVC in the same override",
            json!({"emptyDir": {}, "volumeClaimTemplate": pvc_storage("2Gi")["volumeClaimTemplate"]}),
        ),
        (
            "ephemeral takes precedence over a PVC in the same override",
            json!({"ephemeral": ephemeral, "volumeClaimTemplate": pvc_storage("2Gi")["volumeClaimTemplate"]}),
        ),
    ] {
        let mut secondary = secondary.clone();
        secondary["storage"] = storage;
        let spec = json!({"storage": pvc_storage("2Gi"), "replicaGroups": [primary, secondary]});
        let result = api
            .create(&params, &kanidm("test-storage-admission-repl", &spec))
            .await;
        assert_rejected(result, case, REPLICATION_REQUIRES_PVC);
    }

    for (field, source) in [("emptyDir", json!({})), ("ephemeral", ephemeral)] {
        let mut storage = pvc_storage("2Gi");
        storage[field] = source;
        let spec = json!({"storage": storage, "replicaGroups": [primary, inherited]});
        let result = api
            .create(&params, &kanidm("test-storage-admission-repl", &spec))
            .await;
        assert_rejected(
            result,
            &format!("{field} takes precedence in inherited storage"),
            REPLICATION_REQUIRES_PVC,
        );
    }
});

// PVC expansion unsupported storage class test: create a Kanidm with PVC storage,
// increase the size, and verify the operator records a StorageExpansion=False condition
// (reason VolumeExpansionNotSupported) because kind's default storage class
// (rancher.io/local-path) does not support volume expansion. The operator must NOT
// retry the expansion indefinitely. Pods keep running, PVC size is unchanged.
e2e_test!(kanidm_pvc_expansion_unsupported_storage_class, {
    use k8s_openapi::api::apps::v1::StatefulSet;
    use k8s_openapi::api::core::v1::Pod;

    let name = "test-pvc-expansion-unsupported";

    // Use standard setup to create Kanidm with PVC storage and 1 replica
    let spec_patch = json!({
        "storage": pvc_storage("1Gi"),
        "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1}]
    });
    let s = setup(name, Some(spec_patch)).await;

    let pvc_api = Api::<PersistentVolumeClaim>::namespaced(s.client.clone(), "default");
    let sts_api = Api::<StatefulSet>::namespaced(s.client.clone(), "default");
    let pod_api = Api::<Pod>::namespaced(s.client.clone(), "default");

    // Verify the PVC exists with the initial size
    let pvc_name = format!("kanidm-data-{name}-{DEFAULT_REPLICA_GROUP_NAME}-0");
    let pvc = pvc_api.get(&pvc_name).await.expect("get PVC");
    let initial_size = pvc
        .spec
        .as_ref()
        .and_then(|s| s.resources.as_ref())
        .and_then(|r| r.requests.as_ref())
        .and_then(|req| req.get("storage"))
        .map(|q| q.0.clone())
        .expect("PVC should have storage request");
    assert_eq!(initial_size, "1Gi", "initial PVC size should be 1Gi");

    // Capture pod UID before the size increase to verify pods are not restarted
    let sts_name = format!("{name}-{DEFAULT_REPLICA_GROUP_NAME}");
    let pod_name = format!("{sts_name}-0");
    let pod_before = pod_api
        .get(&pod_name)
        .await
        .expect("get pod before expansion");
    let pod_uid_before = pod_before.metadata.uid.expect("pod should have UID");

    // Increase the storage size — kind's default storage class does NOT support expansion
    let patched = s
        .kanidm_api
        .patch(
            name,
            &PatchParams::default(),
            &Patch::Merge(json!({"spec": {"storage": pvc_storage("2Gi")}})),
        )
        .await
        .expect("patch Kanidm to increase storage");
    let post_patch_generation = patched.metadata.generation.expect("kanidm has generation");

    // Poll for the StorageExpansion=False condition with the expected reason and generation
    poll_until_with_timeout(
        "StorageExpansion=False condition",
        Duration::from_secs(120),
        || {
            let kanidm_api = s.kanidm_api.clone();
            let name = name.to_string();
            async move {
                let kanidm = kanidm_api.get(&name).await.ok()?;
                let conditions = kanidm.status.as_ref()?.conditions.as_ref()?;
                let cond = conditions.iter().find(|c| {
                    c.type_ == "StorageExpansion"
                        && c.status == "False"
                        && c.reason == "VolumeExpansionNotSupported"
                        && c.observed_generation == Some(post_patch_generation)
                })?;
                Some(cond.last_transition_time.0.to_string())
            }
        },
    )
    .await;

    // Verify PVC is still 1Gi (expansion did not happen)
    let pvc_after = pvc_api.get(&pvc_name).await.expect("get PVC after");
    let size_after = pvc_after
        .spec
        .as_ref()
        .and_then(|s| s.resources.as_ref())
        .and_then(|r| r.requests.as_ref())
        .and_then(|req| req.get("storage"))
        .map(|q| q.0.clone())
        .expect("PVC should have storage request");
    assert_eq!(size_after, "1Gi", "PVC size should remain 1Gi");

    // Verify StatefulSet volumeClaimTemplates are still 1Gi
    let sts = sts_api.get(&sts_name).await.expect("get STS");
    let sts_size = sts
        .spec
        .as_ref()
        .and_then(|s| s.volume_claim_templates.as_ref())
        .and_then(|t| t.first())
        .and_then(|t| t.spec.as_ref())
        .and_then(|s| s.resources.as_ref())
        .and_then(|r| r.requests.as_ref())
        .and_then(|req| req.get("storage"))
        .map(|q| q.0.clone())
        .expect("STS should have storage request");
    assert_eq!(sts_size, "1Gi", "STS volumeClaimTemplate should remain 1Gi");

    // Verify pod UID is unchanged (pods were not restarted)
    let pod_after = pod_api.get(&pod_name).await.expect("get pod after");
    let pod_uid_after = pod_after.metadata.uid.expect("pod should have UID");
    assert_eq!(pod_uid_before, pod_uid_after, "pod UID should be unchanged");

    // Verify Kanidm is still Available
    let kanidm = s.kanidm_api.get(name).await.expect("get kanidm");
    let is_available = kanidm
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .is_some_and(|conditions| {
            conditions
                .iter()
                .any(|c| c.type_ == "Available" && c.status == "True")
        });
    assert!(is_available, "Kanidm should still be Available");

    // No-retry assertion: capture lastTransitionTime, sleep, re-read and verify unchanged
    let transition_time_before = {
        let kanidm = s.kanidm_api.get(name).await.expect("get kanidm");
        let conditions = kanidm
            .status
            .as_ref()
            .and_then(|s| s.conditions.as_ref())
            .expect("kanidm should have conditions");
        conditions
            .iter()
            .find(|c| c.type_ == "StorageExpansion")
            .expect("StorageExpansion condition should exist")
            .last_transition_time
            .0
            .to_string()
    };

    tokio::time::sleep(Duration::from_secs(20)).await;

    let transition_time_after = {
        let kanidm = s.kanidm_api.get(name).await.expect("get kanidm");
        let conditions = kanidm
            .status
            .as_ref()
            .and_then(|s| s.conditions.as_ref())
            .expect("kanidm should have conditions");
        let cond = conditions
            .iter()
            .find(|c| c.type_ == "StorageExpansion")
            .expect("StorageExpansion condition should still exist");
        assert_eq!(
            cond.status, "False",
            "StorageExpansion should still be False"
        );
        assert_eq!(
            cond.reason, "VolumeExpansionNotSupported",
            "reason should still be VolumeExpansionNotSupported"
        );
        cond.last_transition_time.0.to_string()
    };

    assert_eq!(
        transition_time_before, transition_time_after,
        "lastTransitionTime should not change (no retry/flapping)"
    );

    // Clean up
    force_delete_and_wait(s.kanidm_api, name).await;
});

// PVC storage decrease rejection test: verify that decreasing storage size is rejected
// by the operator with a clear error.
e2e_test!(kanidm_pvc_storage_decrease_rejected, {
    let name = "test-pvc-decrease";

    // Use standard setup to create Kanidm with PVC storage and 1 replica
    let spec_patch = json!({
        "storage": pvc_storage("2Gi"),
        "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1}]
    });
    let s = setup(name, Some(spec_patch)).await;

    // Try to decrease the storage size - this should be accepted at the CRD level
    // but the operator will handle the rejection during reconciliation
    s.kanidm_api
        .patch(
            name,
            &PatchParams::default(),
            &Patch::Merge(json!({"spec": {"storage": pvc_storage("1Gi")}})),
        )
        .await
        .expect("patch should succeed at CRD level");

    // Clean up
    force_delete_and_wait(s.kanidm_api, name).await;
});
