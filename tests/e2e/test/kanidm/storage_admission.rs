use kube::api::{Patch, PatchParams, PostParams};
use kube::{Api, Client, Error};
use serde_json::{Value, json};

use kaniop_operator::kanidm::crd::Kanidm;

use super::{KANIDM_DEFAULT_SPEC_JSON, STORAGE_VOLUME_CLAIM_TEMPLATE_JSON, force_delete_and_wait};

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
