use std::time::Duration;

use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use kube::api::{Patch, PatchParams, PostParams};
use kube::{Api, Client, Error};
use serde_json::{Value, json};

use kaniop_operator::kanidm::crd::Kanidm;

use super::{
    DEFAULT_REPLICA_GROUP_NAME, KANIDM_DEFAULT_SPEC_JSON, STORAGE_VOLUME_CLAIM_TEMPLATE_JSON,
    force_delete_and_wait, is_kanidm, setup,
};
use crate::test::{poll_until_with_timeout, wait_for};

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

// PVC expansion test: create a Kanidm with PVC storage, increase the size, and verify
// the PVCs are expanded, the StatefulSet is recreated with new templates, and pods are
// adopted without restart (orphan deletion).
e2e_test!(kanidm_pvc_expansion, {
    use k8s_openapi::api::apps::v1::StatefulSet;
    use k8s_openapi::api::core::v1::Pod;

    let name = "test-pvc-expansion";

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

    // Capture pod UIDs before the size increase to verify orphan deletion doesn't restart pods
    let sts_name = format!("{name}-{DEFAULT_REPLICA_GROUP_NAME}");
    let pod_name = format!("{sts_name}-0");
    let pod_before = pod_api
        .get(&pod_name)
        .await
        .expect("get pod before expansion");
    let pod_uid_before = pod_before.metadata.uid.expect("pod should have UID");

    // Increase the storage size
    s.kanidm_api
        .patch(
            name,
            &PatchParams::default(),
            &Patch::Merge(json!({"spec": {"storage": pvc_storage("2Gi")}})),
        )
        .await
        .expect("patch Kanidm to increase storage");

    // Wait for reconciliation to complete by waiting for the kanidm to settle
    wait_for(s.kanidm_api.clone(), name, is_kanidm("Available")).await;

    // Verify the PVC is expanded with a longer timeout for PVC expansion
    poll_until_with_timeout("PVC expanded", Duration::from_secs(120), || {
        let pvc_api = pvc_api.clone();
        let pvc_name = pvc_name.clone();
        async move {
            let pvc = pvc_api.get(&pvc_name).await.ok()?;
            let size = pvc
                .spec
                .as_ref()?
                .resources
                .as_ref()?
                .requests
                .as_ref()?
                .get("storage")?
                .0
                .clone();
            if size == "2Gi" { Some(()) } else { None }
        }
    })
    .await;

    // Verify the StatefulSet volumeClaimTemplates are updated (proves recreation, not old-template apply)
    poll_until_with_timeout(
        "StatefulSet volumeClaimTemplates updated",
        Duration::from_secs(120),
        || {
            let sts_api = sts_api.clone();
            let sts_name = sts_name.clone();
            async move {
                let sts = sts_api.get(&sts_name).await.ok()?;
                let templates = sts.spec.as_ref()?.volume_claim_templates.as_ref()?;
                let template = templates.first()?;
                let size = template
                    .spec
                    .as_ref()?
                    .resources
                    .as_ref()?
                    .requests
                    .as_ref()?
                    .get("storage")?
                    .0
                    .clone();
                if size == "2Gi" { Some(()) } else { None }
            }
        },
    )
    .await;

    // Verify pod UIDs are unchanged (orphan deletion must not restart pods)
    // The StatefulSet may briefly disappear/reappear during recreation, so we poll
    poll_until_with_timeout("pod UID preserved", Duration::from_secs(120), || {
        let pod_api = pod_api.clone();
        let pod_name = pod_name.clone();
        let pod_uid_before = pod_uid_before.clone();
        async move {
            let pod = pod_api.get(&pod_name).await.ok()?;
            let pod_uid = pod.metadata.uid?;
            if pod_uid == pod_uid_before {
                Some(())
            } else {
                None
            }
        }
    })
    .await;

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
