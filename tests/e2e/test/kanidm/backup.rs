use serial_test::serial;

use super::restore_marker::RestoreMarker;
use super::{
    DEFAULT_REPLICA_GROUP_NAME, KANIDM_DEFAULT_SPEC_JSON, MINIO_BUCKET, MINIO_CA_CM,
    MINIO_CREDS_INVALID_SECRET, MINIO_CREDS_LIMITED_SECRET, MINIO_CREDS_SECRET, MINIO_ENDPOINT,
    MINIO_LOCK_BUCKET, MINIO_REGION, STORAGE_VOLUME_CLAIM_TEMPLATE_JSON, assert_s3_prefix_empty,
    cleanup_test_resources, clear_retention_and_delete_s3_objects, create_backup_cr_and_wait,
    create_kek_secret, create_repository, create_repository_with_custom_auth,
    create_repository_with_encryption, data_mover_image, force_delete_and_wait, is_kanidm,
    is_repo_ready, is_statefulset_ready, minio_auth_with_deleter, minio_lock_s3_config,
    probe_limited_user_readiness, set_governance_retention_on_prefix, setup,
    trigger_backup_on_primary, upload_backup_to_s3, upload_backup_to_s3_in_bucket,
    upload_backup_to_s3_with_encryption_key,
};
use crate::test::{
    check_event_with_timeout, init_crypto_provider, poll_until, poll_until_with_timeout,
    wait_for as test_wait_for,
};

use kaniop_backup_core::crd::{
    BackupKanidmRef, BackupRepositoryRef, EncryptionKeyRef, EncryptionMode, KanidmBackup,
    KanidmBackupPhase, KanidmBackupRepository, KanidmBackupSchedule, KanidmBackupScheduleSpec,
    KanidmBackupSpec, RepositoryEncryption, RetentionPolicySpec, ScheduleKanidmRef,
    ScheduleRepositoryRef,
};
use kaniop_operator::kanidm::crd::Kanidm;
use kaniop_operator::kanidm::restore::{
    BREAK_GLASS_APPROVED_BY_ANNOTATION, BREAK_GLASS_REASON_ANNOTATION,
    DISASTER_RECOVERY_ANNOTATION, KanidmRestore, KanidmRestoreBackupRefSource,
    KanidmRestoreLocalSource, KanidmRestorePhase, KanidmRestoreSource, KanidmRestoreSpec,
    KanidmRestoreTargetRef, RESTORE_ANNOTATION, SafetyBackupConfig, SafetyBackupRepositoryRef,
};

use json_patch::merge;
use k8s_openapi::api::apps::v1::{Deployment, StatefulSet};
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{Event, Pod};
use kube::ResourceExt;
use kube::api::{Api, ListParams, LogParams, Patch, PatchParams, PostParams};
use kube::client::Client;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn is_backup_phase(phase: KanidmBackupPhase) -> impl kube::runtime::wait::Condition<KanidmBackup> {
    move |obj: Option<&KanidmBackup>| {
        obj.and_then(|backup| backup.status.as_ref())
            .is_some_and(|status| status.phase == phase)
    }
}

fn is_restore_phase(
    phase: KanidmRestorePhase,
) -> impl kube::runtime::wait::Condition<KanidmRestore> {
    move |obj: Option<&KanidmRestore>| {
        obj.and_then(|restore| restore.status.as_ref())
            .is_some_and(|status| status.phase == phase)
    }
}

#[allow(dead_code)]
fn has_database_mutation_started() -> impl kube::runtime::wait::Condition<KanidmRestore> {
    move |obj: Option<&KanidmRestore>| {
        obj.and_then(|restore| restore.status.as_ref())
            .is_some_and(|status| status.database_mutation_started)
    }
}

fn is_schedule_suspended() -> impl kube::runtime::wait::Condition<KanidmBackupSchedule> {
    move |obj: Option<&KanidmBackupSchedule>| {
        obj.and_then(|schedule| schedule.status.as_ref())
            .is_some_and(|status| {
                status
                    .conditions
                    .iter()
                    .any(|c| c.type_ == "Suspended" && c.status == "True")
            })
    }
}

fn has_break_glass_condition() -> impl kube::runtime::wait::Condition<KanidmRestore> {
    move |obj: Option<&KanidmRestore>| {
        obj.and_then(|restore| restore.status.as_ref())
            .is_some_and(|status| {
                status
                    .conditions
                    .iter()
                    .any(|c| c.type_ == "BreakGlassOverride" && c.status == "True")
            })
    }
}

fn has_disaster_recovery_condition() -> impl kube::runtime::wait::Condition<KanidmRestore> {
    move |obj: Option<&KanidmRestore>| {
        obj.and_then(|restore| restore.status.as_ref())
            .is_some_and(|status| {
                status.conditions.iter().any(|condition| {
                    condition.type_ == "DisasterRecoveryOverride" && condition.status == "True"
                })
            })
    }
}

fn is_deployment_ready() -> impl kube::runtime::wait::Condition<Deployment> {
    move |obj: Option<&Deployment>| {
        obj.and_then(|d| d.status.as_ref()).is_some_and(|s| {
            let desired = s.replicas.unwrap_or(0);
            desired > 0
                && s.ready_replicas == Some(desired)
                && s.updated_replicas == Some(desired)
                && s.available_replicas == Some(desired)
        })
    }
}

async fn wait_for_operator_and_webhook_ready(client: &Client) {
    let deploy_api = Api::<Deployment>::namespaced(client.clone(), "kaniop");
    test_wait_for(deploy_api.clone(), "kaniop", is_deployment_ready()).await;
    test_wait_for(deploy_api, "kaniop-webhook", is_deployment_ready()).await;
}

async fn restart_operator(client: &Client) {
    let pod_api = Api::<Pod>::namespaced(client.clone(), "kaniop");
    let pods = pod_api
        .list(&kube::api::ListParams::default().labels("app.kubernetes.io/component=operator"))
        .await
        .unwrap();
    let old_uids: Vec<String> = pods
        .items
        .iter()
        .filter_map(|pod| pod.metadata.uid.clone())
        .collect();
    assert!(
        !old_uids.is_empty(),
        "operator restart test requires at least one existing operator pod"
    );

    for pod in pods.items {
        if let Some(pod_name) = pod.metadata.name {
            eprintln!("Deleting operator pod for restart: {pod_name}");
            pod_api
                .delete(&pod_name, &Default::default())
                .await
                .unwrap();
        }
    }

    poll_until("operator pod replaced and ready", || {
        let pod_api = pod_api.clone();
        let old_uids = old_uids.clone();
        async move {
            let pods = pod_api
                .list(
                    &kube::api::ListParams::default()
                        .labels("app.kubernetes.io/component=operator"),
                )
                .await
                .ok()?;
            let old_pods_gone = pods.items.iter().all(|pod| {
                pod.metadata
                    .uid
                    .as_ref()
                    .is_none_or(|uid| !old_uids.contains(uid))
            });
            let replacement_ready = pods.items.iter().any(|pod| {
                let is_new = pod
                    .metadata
                    .uid
                    .as_ref()
                    .is_some_and(|uid| !old_uids.contains(uid));
                let is_ready = pod
                    .status
                    .as_ref()
                    .and_then(|status| status.conditions.as_ref())
                    .is_some_and(|conditions| {
                        conditions.iter().any(|condition| {
                            condition.type_ == "Ready" && condition.status == "True"
                        })
                    });
                is_new && is_ready
            });
            (old_pods_gone && replacement_ready).then_some(())
        }
    })
    .await;

    wait_for_operator_and_webhook_ready(client).await;
}

e2e_test!(
    #[serial(backup)]
    backup_transport_with_upgrade_checks_disabled,
    {
        use kaniop_operator::kanidm::crd::{KanidmUpgradeCheckResult, VersionCompatibilityResult};

        let name = "test-transport-checks-disabled";
        let repo_name = format!("{name}-repo");
        let schedule_name = format!("{name}-schedule");
        let s3_prefix = format!("e2e-transport-disabled-{}", uuid::Uuid::new_v4());

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;

        let s = setup(
            name,
            Some(json!({
                "disableUpgradeChecks": true,
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{
                    "name": DEFAULT_REPLICA_GROUP_NAME,
                    "replicas": 1,
                    "primaryNode": true
                }]
            })),
        )
        .await;

        test_wait_for(s.kanidm_api.clone(), name, |obj: Option<&Kanidm>| {
            obj.and_then(|kanidm| kanidm.status.as_ref())
                .and_then(|status| status.version.as_ref())
                .is_some_and(|version| {
                    !version.image_tag.is_empty()
                        && version.upgrade_check_result == KanidmUpgradeCheckResult::Skipped
                        && version.compatibility_result == VersionCompatibilityResult::NotChecked
                })
        })
        .await;

        create_repository(&s.client, &repo_name, &s3_prefix, MINIO_CREDS_SECRET).await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(s.client.clone(), "default");
        test_wait_for(repo_api, &repo_name, is_repo_ready()).await;

        let schedule_api = Api::<KanidmBackupSchedule>::namespaced(s.client.clone(), "default");
        // Keep this test focused on transport injection, not the backup upload schedule.
        let schedule = KanidmBackupSchedule::new(
            &schedule_name,
            KanidmBackupScheduleSpec {
                kanidm_ref: ScheduleKanidmRef {
                    name: name.to_string(),
                },
                repository_ref: ScheduleRepositoryRef {
                    name: repo_name.clone(),
                },
                schedule: "0 0 1 1 *".to_string(),
                time_zone: "UTC".to_string(),
                suspend: false,
                concurrency_policy: "Forbid".to_string(),
                jitter_seconds: None,
                local_versions: 3,
                retention: None,
            },
        );
        schedule_api
            .create(&PostParams::default(), &schedule)
            .await
            .unwrap();

        let sts_name = format!("{name}-{DEFAULT_REPLICA_GROUP_NAME}");
        let statefulset_api = Api::<StatefulSet>::namespaced(s.client.clone(), "default");
        test_wait_for(statefulset_api, &sts_name, |obj: Option<&StatefulSet>| {
            obj.and_then(|sts| sts.spec.as_ref())
                .and_then(|spec| spec.template.spec.as_ref())
                .and_then(|pod_spec| pod_spec.init_containers.as_ref())
                .is_some_and(|containers| {
                    containers
                        .iter()
                        .any(|container| container.name == "data-mover-transport")
                })
        })
        .await;

        cleanup_test_resources(&s.client, name, &repo_name).await;
    }
);

e2e_test!(
    #[serial(backup)]
    backup_repository_accepted_without_probe_job,
    {
        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        let repo_name = "test-repo-accepted-no-probe";

        cleanup_test_resources(&client, repo_name, repo_name).await;

        create_repository(
            &client,
            repo_name,
            "e2e-accepted-no-probe",
            MINIO_CREDS_SECRET,
        )
        .await;

        let api = Api::<KanidmBackupRepository>::namespaced(client.clone(), "default");
        test_wait_for(api.clone(), repo_name, is_repo_ready()).await;

        let repo = api.get(repo_name).await.unwrap();
        let status = repo.status.unwrap();
        let ready_cond = status
            .conditions
            .iter()
            .find(|c| c.type_ == "Ready")
            .expect("Ready condition should exist");
        assert_eq!(ready_cond.status, "True", "repository should be Ready");
        assert_eq!(
            ready_cond.reason, "Accepted",
            "Ready condition reason should be Accepted"
        );

        let job_api = Api::<Job>::namespaced(client.clone(), "default");
        let jobs = job_api
            .list(&kube::api::ListParams::default())
            .await
            .unwrap();
        let synthetic_jobs: Vec<_> = jobs
            .items
            .iter()
            .filter(|job| {
                job.metadata.name.as_ref().is_some_and(|n| {
                    n.starts_with("kaniop-backup-discover-") && n.contains(repo_name)
                })
            })
            .collect();
        assert!(
            synthetic_jobs.is_empty(),
            "no synthetic probe Job should appear for a configuration-accepted repository, found: {:?}",
            synthetic_jobs
                .iter()
                .map(|j| j.metadata.name.as_ref())
                .collect::<Vec<_>>()
        );

        cleanup_test_resources(&client, repo_name, repo_name).await;
    }
);

e2e_test!(
    #[serial(backup)]
    backup_schedule_unique_per_kanidm,
    {
        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        let repo_name = "test-schedule-unique-repo";
        let kanidm_name = "test-schedule-unique-kanidm";

        cleanup_test_resources(&client, kanidm_name, repo_name).await;
        let schedule_api = Api::<KanidmBackupSchedule>::namespaced(client.clone(), "default");
        force_delete_and_wait(schedule_api.clone(), "test-schedule-1").await;
        force_delete_and_wait(schedule_api, "test-schedule-2").await;

        create_repository(
            &client,
            repo_name,
            "e2e-schedule-unique",
            MINIO_CREDS_SECRET,
        )
        .await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(client.clone(), "default");
        test_wait_for(repo_api, repo_name, is_repo_ready()).await;

        let mut spec_json = KANIDM_DEFAULT_SPEC_JSON.clone();
        merge(&mut spec_json, &STORAGE_VOLUME_CLAIM_TEMPLATE_JSON.clone());
        spec_json["replicaGroups"] = json!([{
            "name": DEFAULT_REPLICA_GROUP_NAME,
            "replicas": 1,
            "primaryNode": true
        }]);
        let kanidm = Kanidm::new(kanidm_name, serde_json::from_value(spec_json).unwrap());
        let kanidm_api = Api::<Kanidm>::namespaced(client.clone(), "default");
        kanidm_api
            .create(&PostParams::default(), &kanidm)
            .await
            .unwrap();

        let secret_api =
            Api::<k8s_openapi::api::core::v1::Secret>::namespaced(client.clone(), "default");
        let mut data = std::collections::BTreeMap::new();
        data.insert(
            "tls.crt".to_string(),
            k8s_openapi::ByteString(super::CERT.to_vec()),
        );
        data.insert(
            "tls.key".to_string(),
            k8s_openapi::ByteString(super::KEY.to_vec()),
        );
        let secret = k8s_openapi::api::core::v1::Secret {
            metadata: kube::api::ObjectMeta {
                name: Some(format!("{kanidm_name}-tls")),
                namespace: Some("default".to_string()),
                ..Default::default()
            },
            data: Some(data),
            type_: Some("kubernetes.io/tls".to_string()),
            ..Default::default()
        };
        secret_api
            .create(&PostParams::default(), &secret)
            .await
            .unwrap();

        test_wait_for(kanidm_api.clone(), kanidm_name, is_kanidm("Available")).await;

        let schedule_api = Api::<KanidmBackupSchedule>::namespaced(client.clone(), "default");

        let schedule1 = KanidmBackupSchedule::new(
            "test-schedule-1",
            KanidmBackupScheduleSpec {
                kanidm_ref: ScheduleKanidmRef {
                    name: kanidm_name.to_string(),
                },
                repository_ref: ScheduleRepositoryRef {
                    name: repo_name.to_string(),
                },
                schedule: "0 * * * *".to_string(),
                time_zone: "UTC".to_string(),
                suspend: true,
                concurrency_policy: "Forbid".to_string(),
                jitter_seconds: None,
                local_versions: 7,
                retention: None,
            },
        );
        schedule_api
            .create(&PostParams::default(), &schedule1)
            .await
            .unwrap();

        test_wait_for(
            schedule_api.clone(),
            "test-schedule-1",
            is_schedule_suspended(),
        )
        .await;

        tokio::time::sleep(Duration::from_secs(3)).await;

        let schedule2 = KanidmBackupSchedule::new(
            "test-schedule-2",
            KanidmBackupScheduleSpec {
                kanidm_ref: ScheduleKanidmRef {
                    name: kanidm_name.to_string(),
                },
                repository_ref: ScheduleRepositoryRef {
                    name: repo_name.to_string(),
                },
                schedule: "30 * * * *".to_string(),
                time_zone: "UTC".to_string(),
                suspend: true,
                concurrency_policy: "Forbid".to_string(),
                jitter_seconds: None,
                local_versions: 7,
                retention: None,
            },
        );
        let result = schedule_api
            .create(&PostParams::default(), &schedule2)
            .await;
        assert!(
            result.is_err(),
            "second schedule targeting same Kanidm should be rejected by webhook"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("only one KanidmBackupSchedule")
                || err_msg.contains("conflicting schedule"),
            "error should mention duplicate schedule target, got: {err_msg}"
        );

        cleanup_test_resources(&client, kanidm_name, repo_name).await;
        let schedule_api = Api::<KanidmBackupSchedule>::namespaced(client.clone(), "default");
        force_delete_and_wait(schedule_api, "test-schedule-1").await;
    }
);

e2e_test!(
    #[serial(restore)]
    restore_operator_restart_during_safety_backup,
    {
        let name = "test-safety-backup-ref";
        let repo_name = format!("{name}-repo");

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        create_repository(
            &s.client,
            &repo_name,
            "e2e-safety-backup",
            MINIO_CREDS_SECRET,
        )
        .await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(s.client.clone(), "default");
        test_wait_for(repo_api, &repo_name, is_repo_ready()).await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();
        let image = kanidm.spec.image.clone();

        let marker = RestoreMarker::create(name).await;
        let backup_name = super::restore::trigger_backup_on_primary(&s, name).await;
        marker.delete(name).await;

        let restore_name = format!("{name}-restore");
        let restore = KanidmRestore::new(
            &restore_name,
            KanidmRestoreSpec {
                target_ref: KanidmRestoreTargetRef {
                    name: name.to_string(),
                    uid: kanidm_uid.to_string(),
                },
                source: KanidmRestoreSource {
                    local: Some(KanidmRestoreLocalSource {
                        file_name: backup_name.clone(),
                    }),
                    backup_ref: None,
                },
                restore_image: image,
                safety_backup: Some(SafetyBackupConfig {
                    repository_ref: Some(SafetyBackupRepositoryRef {
                        name: repo_name.clone(),
                    }),
                    skip: false,
                }),
            },
        );

        let restore_api = Api::<KanidmRestore>::namespaced(s.client.clone(), "default");
        restore_api
            .create(&PostParams::default(), &restore)
            .await
            .unwrap();

        test_wait_for(
            restore_api.clone(),
            &restore_name,
            is_restore_phase(KanidmRestorePhase::SafetyBackup),
        )
        .await;

        restart_operator(&s.client).await;

        test_wait_for(
            restore_api.clone(),
            &restore_name,
            is_restore_phase(KanidmRestorePhase::Completed),
        )
        .await;

        let final_restore = restore_api.get(&restore_name).await.unwrap();
        let final_status = final_restore.status.unwrap();
        assert_eq!(final_status.phase, KanidmRestorePhase::Completed);
        assert!(
            final_status.safety_backup_ref.is_some(),
            "safety_backup_ref must be persisted across a restart during SafetyBackup"
        );
        assert!(final_status.database_mutation_started);
        marker.assert_restored(name).await;

        cleanup_test_resources(&s.client, name, &repo_name).await;
    }
);

e2e_test!(
    #[serial(restore)]
    restore_break_glass_without_annotations_rejected,
    {
        let name = "test-break-glass-no-annot";
        let repo_name = format!("{name}-repo");

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();
        let image = kanidm.spec.image.clone();

        let backup_name = super::restore::trigger_backup_on_primary(&s, name).await;

        let restore_name = format!("{name}-restore");
        let restore = KanidmRestore::new(
            &restore_name,
            KanidmRestoreSpec {
                target_ref: KanidmRestoreTargetRef {
                    name: name.to_string(),
                    uid: kanidm_uid.to_string(),
                },
                source: KanidmRestoreSource {
                    local: Some(KanidmRestoreLocalSource {
                        file_name: backup_name,
                    }),
                    backup_ref: None,
                },
                restore_image: image,
                safety_backup: Some(SafetyBackupConfig {
                    repository_ref: None,
                    skip: true,
                }),
            },
        );

        let restore_api = Api::<KanidmRestore>::namespaced(s.client.clone(), "default");
        restore_api
            .create(&PostParams::default(), &restore)
            .await
            .unwrap();

        test_wait_for(
            restore_api.clone(),
            &restore_name,
            is_restore_phase(KanidmRestorePhase::Failed),
        )
        .await;

        let final_restore = restore_api.get(&restore_name).await.unwrap();
        let status = final_restore.status.unwrap();
        assert_eq!(status.phase, KanidmRestorePhase::Failed);
        assert!(
            status
                .message
                .as_ref()
                .is_some_and(|m| m.contains("break-glass")),
            "failure message should mention break-glass"
        );

        cleanup_test_resources(&s.client, name, &repo_name).await;
    }
);

e2e_test!(
    #[serial(restore)]
    restore_break_glass_with_annotations_succeeds,
    {
        let name = "test-break-glass-ok";
        let repo_name = format!("{name}-repo");

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();
        let image = kanidm.spec.image.clone();

        let marker = RestoreMarker::create(name).await;
        let backup_name = super::restore::trigger_backup_on_primary(&s, name).await;
        marker.delete(name).await;

        let restore_name = format!("{name}-restore");
        let mut restore = KanidmRestore::new(
            &restore_name,
            KanidmRestoreSpec {
                target_ref: KanidmRestoreTargetRef {
                    name: name.to_string(),
                    uid: kanidm_uid.to_string(),
                },
                source: KanidmRestoreSource {
                    local: Some(KanidmRestoreLocalSource {
                        file_name: backup_name,
                    }),
                    backup_ref: None,
                },
                restore_image: image,
                safety_backup: Some(SafetyBackupConfig {
                    repository_ref: None,
                    skip: true,
                }),
            },
        );
        restore.metadata.annotations = Some(
            [
                (
                    BREAK_GLASS_REASON_ANNOTATION.to_string(),
                    "emergency restore in e2e test".to_string(),
                ),
                (
                    BREAK_GLASS_APPROVED_BY_ANNOTATION.to_string(),
                    "e2e-test-runner".to_string(),
                ),
            ]
            .into_iter()
            .collect(),
        );

        let restore_api = Api::<KanidmRestore>::namespaced(s.client.clone(), "default");
        restore_api
            .create(&PostParams::default(), &restore)
            .await
            .unwrap();

        test_wait_for(
            restore_api.clone(),
            &restore_name,
            has_break_glass_condition(),
        )
        .await;

        test_wait_for(
            restore_api.clone(),
            &restore_name,
            is_restore_phase(KanidmRestorePhase::Completed),
        )
        .await;

        let final_restore = restore_api.get(&restore_name).await.unwrap();
        let status = final_restore.status.unwrap();
        assert_eq!(status.phase, KanidmRestorePhase::Completed);
        marker.assert_restored(name).await;
        assert!(
            status
                .conditions
                .iter()
                .any(|c| c.type_ == "BreakGlassOverride" && c.status == "True"),
            "BreakGlassOverride condition should be True"
        );

        cleanup_test_resources(&s.client, name, &repo_name).await;
    }
);

e2e_test!(
    #[serial(restore)]
    restore_operator_restart_during_preparing_source_remote_round_trip,
    {
        let name = "test-remote-restore-rt";
        let repo_name = format!("{name}-repo");

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        create_repository(&s.client, &repo_name, "e2e-remote-rt", MINIO_CREDS_SECRET).await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(s.client.clone(), "default");
        test_wait_for(repo_api, &repo_name, is_repo_ready()).await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();
        let image = kanidm.spec.image.clone();
        let domain = kanidm.spec.domain.clone();
        let kanidm_version = kanidm
            .status
            .as_ref()
            .and_then(|s| s.version.as_ref())
            .map(|v| v.image_tag.clone())
            .unwrap_or_else(|| "unknown".to_string());

        let marker = RestoreMarker::create(name).await;
        let backup_name = trigger_backup_on_primary(&s.client, name).await;

        // Hold normal Kanidm reconciliation while the upload Job mounts the
        // primary PVC. Without the maintenance annotation, the controller can
        // race this test by restoring the StatefulSet to its desired replica count.
        s.kanidm_api
            .patch(
                name,
                &PatchParams::default(),
                &Patch::Merge(json!({
                    "metadata": {
                        "annotations": {
                            RESTORE_ANNOTATION: "e2e-source-staging"
                        }
                    }
                })),
            )
            .await
            .unwrap();

        let sts_name = format!("{name}-{DEFAULT_REPLICA_GROUP_NAME}");
        super::scale_statefulset_and_wait(&s.client, &sts_name, 0).await;

        let backup_id = uuid::Uuid::new_v4().to_string();
        let manifest_key = upload_backup_to_s3(
            &s.client,
            super::UploadOptions::new(
                name,
                "e2e-remote-rt",
                &backup_name,
                &backup_id,
                &kanidm_uid,
                &domain,
            )
            .with_extra_fields(Some(json!({"kanidmVersion": kanidm_version}))),
        )
        .await;

        let backup_cr_name = create_backup_cr_and_wait(
            &s.client,
            &backup_id,
            name,
            &kanidm_uid,
            &repo_name,
            &manifest_key,
        )
        .await;

        s.kanidm_api
            .patch(
                name,
                &PatchParams::default(),
                &Patch::Merge(json!({
                    "metadata": {
                        "annotations": {
                            RESTORE_ANNOTATION: null
                        }
                    }
                })),
            )
            .await
            .unwrap();
        super::scale_statefulset_and_wait(&s.client, &sts_name, 1).await;

        test_wait_for(s.kanidm_api.clone(), name, is_kanidm("Available")).await;
        marker.delete(name).await;

        let restore_name = format!("{name}-restore");
        let restore = KanidmRestore::new(
            &restore_name,
            KanidmRestoreSpec {
                target_ref: KanidmRestoreTargetRef {
                    name: name.to_string(),
                    uid: kanidm_uid.to_string(),
                },
                source: KanidmRestoreSource {
                    local: None,
                    backup_ref: Some(KanidmRestoreBackupRefSource {
                        name: backup_cr_name.clone(),
                    }),
                },
                restore_image: image,
                safety_backup: Some(SafetyBackupConfig {
                    repository_ref: Some(SafetyBackupRepositoryRef {
                        name: repo_name.clone(),
                    }),
                    skip: false,
                }),
            },
        );

        let restore_api = Api::<KanidmRestore>::namespaced(s.client.clone(), "default");
        restore_api
            .create(&PostParams::default(), &restore)
            .await
            .unwrap();

        test_wait_for(
            restore_api.clone(),
            &restore_name,
            is_restore_phase(KanidmRestorePhase::PreparingSource),
        )
        .await;

        restart_operator(&s.client).await;

        test_wait_for(
            restore_api.clone(),
            &restore_name,
            is_restore_phase(KanidmRestorePhase::Completed),
        )
        .await;

        let final_restore = restore_api.get(&restore_name).await.unwrap();
        let status = final_restore.status.unwrap();
        assert_eq!(status.phase, KanidmRestorePhase::Completed);
        assert!(status.database_mutation_started);
        marker.assert_restored(name).await;
        assert!(status.safety_backup_ref.is_some());

        cleanup_test_resources(&s.client, name, &repo_name).await;
    }
);

e2e_test!(
    #[serial(restore)]
    restore_cross_uid_disaster_recovery,
    {
        let source_name = "test-dr-source";
        let target_name = "test-dr-target";
        let repo_name = "test-dr-repo";

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, target_name, "test-dr-unused").await;
        cleanup_test_resources(&client, source_name, repo_name).await;

        let source = setup(
            source_name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        create_repository(
            &source.client,
            repo_name,
            "e2e-cross-uid-dr",
            MINIO_CREDS_SECRET,
        )
        .await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(source.client.clone(), "default");
        test_wait_for(repo_api, repo_name, is_repo_ready()).await;

        let source_kanidm = source.kanidm_api.get(source_name).await.unwrap();
        let source_uid = source_kanidm.uid().unwrap();
        let source_domain = source_kanidm.spec.domain.clone();
        let source_image = source_kanidm.spec.image.clone();
        let source_version = source_kanidm
            .status
            .as_ref()
            .and_then(|status| status.version.as_ref())
            .map(|version| version.image_tag.clone())
            .unwrap_or_else(|| "unknown".to_string());

        let marker = RestoreMarker::create(source_name).await;
        let backup_name = trigger_backup_on_primary(&source.client, source_name).await;
        source
            .kanidm_api
            .patch(
                source_name,
                &PatchParams::default(),
                &Patch::Merge(json!({
                    "metadata": {
                        "annotations": {
                            RESTORE_ANNOTATION: "e2e-source-staging"
                        }
                    }
                })),
            )
            .await
            .unwrap();
        let source_sts_name = format!("{source_name}-{DEFAULT_REPLICA_GROUP_NAME}");
        super::scale_statefulset_and_wait(&source.client, &source_sts_name, 0).await;

        let backup_id = uuid::Uuid::new_v4().to_string();
        let manifest_key = upload_backup_to_s3(
            &source.client,
            super::UploadOptions::new(
                source_name,
                "e2e-cross-uid-dr",
                &backup_name,
                &backup_id,
                &source_uid,
                &source_domain,
            )
            .with_extra_fields(Some(json!({"kanidmVersion": source_version}))),
        )
        .await;
        force_delete_and_wait(source.kanidm_api.clone(), source_name).await;

        // Reconstruct the catalog only after the original Kanidm is gone. This
        // exercises the clean-cluster DR path documented for retained manifests.
        let backup_cr_name = create_backup_cr_and_wait(
            &source.client,
            &backup_id,
            source_name,
            &source_uid,
            repo_name,
            &manifest_key,
        )
        .await;

        let target = setup(
            target_name,
            Some(json!({
                "domain": source_domain,
                "image": source_image,
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;
        let target_kanidm = target.kanidm_api.get(target_name).await.unwrap();
        let target_uid = target_kanidm.uid().unwrap();
        assert_ne!(
            source_uid, target_uid,
            "DR target must have a new Kubernetes UID"
        );

        let restore_api = Api::<KanidmRestore>::namespaced(target.client.clone(), "default");
        let unapproved_restore_name = format!("{target_name}-unapproved-restore");
        let unapproved_restore = KanidmRestore::new(
            &unapproved_restore_name,
            KanidmRestoreSpec {
                target_ref: KanidmRestoreTargetRef {
                    name: target_name.to_string(),
                    uid: target_uid.clone(),
                },
                source: KanidmRestoreSource {
                    local: None,
                    backup_ref: Some(KanidmRestoreBackupRefSource {
                        name: backup_cr_name.clone(),
                    }),
                },
                restore_image: target_kanidm.spec.image.clone(),
                safety_backup: Some(SafetyBackupConfig {
                    repository_ref: Some(SafetyBackupRepositoryRef {
                        name: repo_name.to_string(),
                    }),
                    skip: false,
                }),
            },
        );
        restore_api
            .create(&PostParams::default(), &unapproved_restore)
            .await
            .unwrap();
        test_wait_for(
            restore_api.clone(),
            &unapproved_restore_name,
            is_restore_phase(KanidmRestorePhase::Failed),
        )
        .await;
        let rejected = restore_api.get(&unapproved_restore_name).await.unwrap();
        let rejected_status = rejected.status.unwrap();
        assert!(!rejected_status.database_mutation_started);
        assert!(
            rejected_status
                .message
                .as_deref()
                .is_some_and(|message| message.contains("disaster-recovery")),
            "unapproved cross-UID restore should fail with an actionable DR message"
        );
        force_delete_and_wait(restore_api.clone(), &unapproved_restore_name).await;

        let restore_name = format!("{target_name}-restore");
        let mut restore = KanidmRestore::new(
            &restore_name,
            KanidmRestoreSpec {
                target_ref: KanidmRestoreTargetRef {
                    name: target_name.to_string(),
                    uid: target_uid,
                },
                source: KanidmRestoreSource {
                    local: None,
                    backup_ref: Some(KanidmRestoreBackupRefSource {
                        name: backup_cr_name,
                    }),
                },
                restore_image: target_kanidm.spec.image.clone(),
                safety_backup: Some(SafetyBackupConfig {
                    repository_ref: Some(SafetyBackupRepositoryRef {
                        name: repo_name.to_string(),
                    }),
                    skip: false,
                }),
            },
        );
        restore.metadata.annotations = Some(
            [
                (DISASTER_RECOVERY_ANNOTATION.to_string(), "true".to_string()),
                (
                    BREAK_GLASS_REASON_ANNOTATION.to_string(),
                    "source cluster lost during disaster-recovery e2e".to_string(),
                ),
                (
                    BREAK_GLASS_APPROVED_BY_ANNOTATION.to_string(),
                    "e2e-test-runner".to_string(),
                ),
            ]
            .into_iter()
            .collect(),
        );

        restore_api
            .create(&PostParams::default(), &restore)
            .await
            .unwrap();

        test_wait_for(
            restore_api.clone(),
            &restore_name,
            has_disaster_recovery_condition(),
        )
        .await;
        test_wait_for(
            restore_api.clone(),
            &restore_name,
            is_restore_phase(KanidmRestorePhase::Completed),
        )
        .await;

        let completed = restore_api.get(&restore_name).await.unwrap();
        let status = completed.status.unwrap();
        assert!(status.database_mutation_started);
        marker.assert_restored(target_name).await;
        assert!(status.conditions.iter().any(|condition| {
            condition.type_ == "DisasterRecoveryOverride" && condition.status == "True"
        }));

        cleanup_test_resources(&target.client, target_name, "test-dr-unused").await;
        cleanup_test_resources(&client, source_name, repo_name).await;
    }
);

e2e_test!(
    #[serial(restore)]
    restore_controller_restart_resilience,
    {
        let name = "test-ctrl-restart";

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &format!("{name}-unused")).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();
        let image = kanidm.spec.image.clone();

        let marker = RestoreMarker::create(name).await;
        let backup_name = super::restore::trigger_backup_on_primary(&s, name).await;
        marker.delete(name).await;

        let restore_name = format!("{name}-restore");
        let mut restore = KanidmRestore::new(
            &restore_name,
            KanidmRestoreSpec {
                target_ref: KanidmRestoreTargetRef {
                    name: name.to_string(),
                    uid: kanidm_uid.to_string(),
                },
                source: KanidmRestoreSource {
                    local: Some(KanidmRestoreLocalSource {
                        file_name: backup_name,
                    }),
                    backup_ref: None,
                },
                restore_image: image,
                safety_backup: Some(SafetyBackupConfig {
                    repository_ref: None,
                    skip: true,
                }),
            },
        );
        restore.metadata.annotations = Some(
            [
                (
                    BREAK_GLASS_REASON_ANNOTATION.to_string(),
                    "controller restart resilience e2e test".to_string(),
                ),
                (
                    BREAK_GLASS_APPROVED_BY_ANNOTATION.to_string(),
                    "e2e-test-runner".to_string(),
                ),
            ]
            .into_iter()
            .collect(),
        );

        let restore_api = Api::<KanidmRestore>::namespaced(s.client.clone(), "default");
        restore_api
            .create(&PostParams::default(), &restore)
            .await
            .unwrap();

        test_wait_for(
            restore_api.clone(),
            &restore_name,
            is_restore_phase(KanidmRestorePhase::Quiescing),
        )
        .await;

        let pod_api = Api::<Pod>::namespaced(s.client.clone(), "kaniop");
        let pods = pod_api
            .list(&kube::api::ListParams::default().labels("app.kubernetes.io/component=operator"))
            .await
            .unwrap();

        for pod in pods.items {
            if let Some(pod_name) = pod.metadata.name {
                eprintln!("Deleting operator pod: {pod_name}");
                pod_api.delete(&pod_name, &Default::default()).await.ok();
            }
        }

        let deploy_api = Api::<Deployment>::namespaced(s.client.clone(), "kaniop");
        test_wait_for(deploy_api.clone(), "kaniop", is_deployment_ready()).await;
        test_wait_for(deploy_api, "kaniop-webhook", is_deployment_ready()).await;

        test_wait_for(
            restore_api.clone(),
            &restore_name,
            is_restore_phase(KanidmRestorePhase::Completed),
        )
        .await;

        let final_restore = restore_api.get(&restore_name).await.unwrap();
        let status = final_restore.status.unwrap();
        assert_eq!(status.phase, KanidmRestorePhase::Completed);
        marker.assert_restored(name).await;

        wait_for_operator_and_webhook_ready(&s.client).await;
        cleanup_test_resources(&s.client, name, &format!("{name}-unused")).await;
    }
);

e2e_test!(
    #[serial(restore)]
    restore_safety_backup_failure_resumes_service,
    {
        let name = "test-safety-fail-resume";
        let repo_name = format!("{name}-repo");
        let safety_repo_name = format!("{name}-safety-repo");

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(client.clone(), "default");
        force_delete_and_wait(repo_api.clone(), &safety_repo_name).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        create_repository(&s.client, &repo_name, "e2e-safety-fail", MINIO_CREDS_SECRET).await;
        test_wait_for(repo_api.clone(), &repo_name, is_repo_ready()).await;

        create_repository(
            &s.client,
            &safety_repo_name,
            "e2e-safety-fail-safety",
            MINIO_CREDS_INVALID_SECRET,
        )
        .await;
        test_wait_for(repo_api.clone(), &safety_repo_name, is_repo_ready()).await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();
        let image = kanidm.spec.image.clone();

        let backup_name = super::restore::trigger_backup_on_primary(&s, name).await;

        let restore_name = format!("{name}-restore");
        let restore = KanidmRestore::new(
            &restore_name,
            KanidmRestoreSpec {
                target_ref: KanidmRestoreTargetRef {
                    name: name.to_string(),
                    uid: kanidm_uid.to_string(),
                },
                source: KanidmRestoreSource {
                    local: Some(KanidmRestoreLocalSource {
                        file_name: backup_name,
                    }),
                    backup_ref: None,
                },
                restore_image: image,
                safety_backup: Some(SafetyBackupConfig {
                    repository_ref: Some(SafetyBackupRepositoryRef {
                        name: safety_repo_name.clone(),
                    }),
                    skip: false,
                }),
            },
        );

        let restore_api = Api::<KanidmRestore>::namespaced(s.client.clone(), "default");
        restore_api
            .create(&PostParams::default(), &restore)
            .await
            .unwrap();

        test_wait_for(
            restore_api.clone(),
            &restore_name,
            is_restore_phase(KanidmRestorePhase::Failed),
        )
        .await;

        let final_restore = restore_api.get(&restore_name).await.unwrap();
        let status = final_restore.status.as_ref().unwrap();
        assert_eq!(status.phase, KanidmRestorePhase::Failed);
        assert!(
            !status.database_mutation_started,
            "database_mutation_started must be false after safety backup failure"
        );
        assert!(
            status
                .message
                .as_ref()
                .is_some_and(|m| m.contains("safety backup")),
            "failure message should mention safety backup, got: {:?}",
            status.message
        );

        test_wait_for(s.kanidm_api.clone(), name, is_kanidm("Available")).await;

        cleanup_test_resources(&s.client, name, &repo_name).await;
        force_delete_and_wait(repo_api, &safety_repo_name).await;
    }
);

e2e_test!(
    #[serial(backup)]
    backup_spec_update_rejected_by_webhook,
    {
        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        let backup_name = "test-backup-immutable";

        let backup_api = Api::<KanidmBackup>::namespaced(client.clone(), "default");
        backup_api
            .delete(backup_name, &Default::default())
            .await
            .ok();
        poll_until("backup deleted", || {
            let api = backup_api.clone();
            let name = backup_name.to_string();
            async move {
                if api.get(&name).await.is_err() {
                    Some(())
                } else {
                    None
                }
            }
        })
        .await;

        let backup = KanidmBackup {
            metadata: kube::api::ObjectMeta {
                name: Some(backup_name.to_string()),
                namespace: Some("default".to_string()),
                ..Default::default()
            },
            spec: KanidmBackupSpec {
                backup_id: "019c7c76-f423-7a12-8f41-2bea7588a303".to_string(),
                kanidm_ref: BackupKanidmRef {
                    name: "nonexistent".to_string(),
                    uid: "00000000-0000-0000-0000-000000000000".to_string(),
                },
                repository_ref: BackupRepositoryRef {
                    name: "nonexistent".to_string(),
                },
                manifest_key: "e2e/test/manifest.json".to_string(),
            },
            status: None,
        };
        backup_api
            .create(&PostParams::default(), &backup)
            .await
            .unwrap();

        let mut updated_backup = backup_api.get(backup_name).await.unwrap();
        updated_backup.spec.manifest_key = "e2e/test/manifest-v2.json".to_string();
        updated_backup.metadata.managed_fields = None;
        let result = backup_api
            .patch(
                backup_name,
                &kube::api::PatchParams::apply("e2e-test").force(),
                &kube::api::Patch::Apply(&updated_backup),
            )
            .await;
        assert!(result.is_err(), "spec update should be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("immutable") || err_msg.contains("KanidmBackup spec"),
            "error should mention immutability, got: {err_msg}"
        );

        let mut backup_for_labels = backup_api.get(backup_name).await.unwrap();
        backup_for_labels.metadata.labels = Some(
            [("e2e-test".to_string(), "true".to_string())]
                .into_iter()
                .collect(),
        );
        backup_for_labels.metadata.managed_fields = None;
        backup_api
            .patch(
                backup_name,
                &kube::api::PatchParams::apply("e2e-test").force(),
                &kube::api::Patch::Apply(&backup_for_labels),
            )
            .await
            .expect("metadata-only update should be allowed");

        let labeled = backup_api.get(backup_name).await.unwrap();
        assert_eq!(
            labeled
                .metadata
                .labels
                .as_ref()
                .and_then(|l| l.get("e2e-test"))
                .map(|v| v.as_str()),
            Some("true"),
            "label should be applied"
        );

        backup_api
            .delete(backup_name, &Default::default())
            .await
            .ok();
    }
);

e2e_test!(
    #[serial(backup)]
    backup_repository_immutable_fields_after_use,
    {
        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        let repo_name = "test-repo-immutable-fields";

        cleanup_test_resources(&client, repo_name, repo_name).await;
        create_repository(&client, repo_name, "e2e-immutable", MINIO_CREDS_SECRET).await;

        let api = Api::<KanidmBackupRepository>::namespaced(client.clone(), "default");
        test_wait_for(api.clone(), repo_name, is_repo_ready()).await;

        let mut repo = api.get(repo_name).await.unwrap();
        repo.spec.s3.bucket = "different-bucket".to_string();
        repo.metadata.managed_fields = None;
        let result = api
            .patch(
                repo_name,
                &kube::api::PatchParams::apply("e2e-test").force(),
                &kube::api::Patch::Apply(&repo),
            )
            .await;
        assert!(result.is_err(), "bucket change should be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("immutable") || err_msg.contains("bucket"),
            "error should mention immutability or bucket, got: {err_msg}"
        );

        let mut repo = api.get(repo_name).await.unwrap();
        repo.spec.s3.prefix = "different-prefix".to_string();
        repo.metadata.managed_fields = None;
        let result = api
            .patch(
                repo_name,
                &kube::api::PatchParams::apply("e2e-test").force(),
                &kube::api::Patch::Apply(&repo),
            )
            .await;
        assert!(result.is_err(), "prefix change should be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("immutable") || err_msg.contains("prefix"),
            "error should mention immutability or prefix, got: {err_msg}"
        );

        let mut repo = api.get(repo_name).await.unwrap();
        repo.spec.s3.endpoint = "https://other.endpoint.example.com".to_string();
        repo.metadata.managed_fields = None;
        let result = api
            .patch(
                repo_name,
                &kube::api::PatchParams::apply("e2e-test").force(),
                &kube::api::Patch::Apply(&repo),
            )
            .await;
        assert!(result.is_err(), "endpoint change should be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("immutable") || err_msg.contains("endpoint"),
            "error should mention immutability or endpoint, got: {err_msg}"
        );

        cleanup_test_resources(&client, repo_name, repo_name).await;
    }
);

e2e_test!(
    #[serial(backup)]
    backup_retention_deletes_old_cr_and_s3_objects,
    {
        let name = "test-retention-delete";
        let repo_name = format!("{name}-repo");

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        create_repository(&s.client, &repo_name, "e2e-retention", MINIO_CREDS_SECRET).await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(s.client.clone(), "default");
        test_wait_for(repo_api, &repo_name, is_repo_ready()).await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();
        // The `tenants/` segment of the S3 key is the namespace NAME (see `upload_backup_to_s3_internal`
        // and the matching producers in `transport.rs` / `legacy.rs` and consumer in `discovery.rs`).
        // Keep the manual discover Job's `namespaceUid` identical to what the helper uploaded under.
        let namespace_uid = "default";

        let mut backup_ids = Vec::new();
        for _ in 0..3 {
            let backup_name = trigger_backup_on_primary(&s.client, name).await;
            let backup_id = uuid::Uuid::new_v4().to_string();
            let manifest_key = upload_backup_to_s3(
                &s.client,
                super::UploadOptions::new(
                    name,
                    "e2e-retention",
                    &backup_name,
                    &backup_id,
                    &kanidm_uid,
                    &kanidm.spec.domain.clone(),
                ),
            )
            .await;
            let _backup_cr_name = create_backup_cr_and_wait(
                &s.client,
                &backup_id,
                name,
                &kanidm_uid,
                &repo_name,
                &manifest_key,
            )
            .await;
            backup_ids.push(backup_id);
        }

        assert!(
            backup_ids.len() >= 3,
            "should have created at least 3 backups"
        );

        let backup_api = Api::<KanidmBackup>::namespaced(s.client.clone(), "default");
        let old_backup_id = &backup_ids[0];
        let old_backup_cr_name = format!("kb-{}", &old_backup_id[..8]);

        backup_api
            .delete(&old_backup_cr_name, &Default::default())
            .await
            .ok();

        poll_until("old backup CR deleted", || {
            let api = backup_api.clone();
            let name = old_backup_cr_name.clone();
            async move {
                if api.get(&name).await.is_err() {
                    Some(())
                } else {
                    None
                }
            }
        })
        .await;

        let old_prefix = format!(
            "e2e-retention/v1/tenants/{namespace_uid}/clusters/{kanidm_uid}/backups/{old_backup_id}/"
        );

        let discover_op = serde_json::json!({
            "apiVersion": "backup.kaniop.rs/v1alpha1",
            "kind": "OperationDocument",
            "operation": "discover",
            "bucket": MINIO_BUCKET,
            "prefix": "e2e-retention",
            "endpoint": MINIO_ENDPOINT,
            "region": MINIO_REGION,
            "forcePathStyle": true,
            "caBundlePath": "/run/kaniop-ca-bundle/ca-bundle.pem",
            "namespaceUid": namespace_uid,
            "kanidmUid": kanidm_uid,
            "resultPath": "/run/kaniop-result/result.json",
            "maxResults": 1000,
            "maxRetries": 3,
        });

        let data_mover_image = std::env::var("DATA_MOVER_IMAGE").unwrap_or_else(|_| {
            format!(
                "ghcr.io/pando85/kaniop-data-mover:{}",
                option_env!("GIT_SHA").unwrap_or("aed6d7e")
            )
        });

        let discover_cm_name = format!("{name}-discover-check");
        let cm_api =
            Api::<k8s_openapi::api::core::v1::ConfigMap>::namespaced(s.client.clone(), "default");
        force_delete_and_wait(cm_api.clone(), &discover_cm_name).await;
        let discover_cm = k8s_openapi::api::core::v1::ConfigMap {
            metadata: kube::api::ObjectMeta {
                name: Some(discover_cm_name.clone()),
                namespace: Some("default".to_string()),
                ..Default::default()
            },
            data: Some(
                [(
                    "operation.json".to_string(),
                    serde_json::to_string(&discover_op).unwrap(),
                )]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        };
        cm_api
            .create(&PostParams::default(), &discover_cm)
            .await
            .unwrap();

        let job_api = Api::<Job>::namespaced(s.client.clone(), "default");
        let discover_job_name = format!("{name}-discover-check");
        force_delete_and_wait(job_api.clone(), &discover_job_name).await;
        let discover_job: Job = serde_json::from_value(json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {
                "name": discover_job_name,
                "namespace": "default"
            },
            "spec": {
                "backoffLimit": 1,
                "template": {
                    "spec": {
                        "restartPolicy": "Never",
                        "containers": [{
                            "name": "data-mover",
                            "image": data_mover_image,
                            "command": ["/bin/kaniop-data-mover", "discover"],
                            "env": [
                                {"name": "AWS_ACCESS_KEY_ID", "valueFrom": {"secretKeyRef": {"name": MINIO_CREDS_SECRET, "key": "AWS_ACCESS_KEY_ID"}}},
                                {"name": "AWS_SECRET_ACCESS_KEY", "valueFrom": {"secretKeyRef": {"name": MINIO_CREDS_SECRET, "key": "AWS_SECRET_ACCESS_KEY"}}},
                                {"name": "RUST_LOG", "value": "info"},
                                {"name": "SSL_CERT_FILE", "value": "/run/kaniop-ca-bundle/ca-bundle.pem"}
                            ],
                            "terminationMessagePath": "/run/kaniop-result/result.json",
                            "volumeMounts": [
                                {"name": "operation", "mountPath": "/run/kaniop"},
                                {"name": "ca-bundle", "mountPath": "/run/kaniop-ca-bundle"},
                                {"name": "result", "mountPath": "/run/kaniop-result"}
                            ]
                        }],
                        "volumes": [
                            {"name": "operation", "configMap": {"name": discover_cm_name}},
                            {"name": "ca-bundle", "configMap": {"name": MINIO_CA_CM, "items": [{"key": "ca.crt", "path": "ca-bundle.pem"}]}},
                            {"name": "result", "emptyDir": {}}
                        ]
                    }
                }
            }
        }))
        .unwrap();

        job_api
            .create(&PostParams::default(), &discover_job)
            .await
            .unwrap();

        poll_until("discover job completes", || {
            let job_api = job_api.clone();
            let job_name = discover_job_name.clone();
            async move {
                let job = job_api.get(&job_name).await.ok()?;
                if job
                    .status
                    .as_ref()
                    .is_some_and(|s| s.succeeded.is_some_and(|v| v > 0))
                {
                    Some(())
                } else {
                    None
                }
            }
        })
        .await;

        let pod_api = Api::<Pod>::namespaced(s.client.clone(), "default");
        let pods = pod_api
            .list(
                &kube::api::ListParams::default().labels(&format!("job-name={discover_job_name}")),
            )
            .await
            .unwrap();
        let succeeded_pod = pods
            .items
            .iter()
            .find(|p| {
                p.status.as_ref().and_then(|s| s.phase.as_ref()) == Some(&"Succeeded".to_string())
            })
            .expect("discover job should have a succeeded pod");

        let container_status = succeeded_pod
            .status
            .as_ref()
            .unwrap()
            .container_statuses
            .as_ref()
            .unwrap()
            .iter()
            .find(|cs| cs.name == "data-mover")
            .unwrap();
        let termination_msg = container_status
            .state
            .as_ref()
            .and_then(|s| s.terminated.as_ref())
            .and_then(|t| t.message.as_ref())
            .expect("termination message should exist");

        let result: serde_json::Value = serde_json::from_str(termination_msg).unwrap();
        let manifest_keys = result["discovery"]["manifestKeys"]
            .as_array()
            .expect("discovery should have manifestKeys");

        for key in manifest_keys {
            let key_str = key.as_str().unwrap();
            assert!(
                !key_str.contains(old_prefix.as_str()),
                "old backup prefix should be deleted, found: {key_str}"
            );
        }

        assert_s3_prefix_empty(
            &s.client,
            MINIO_BUCKET,
            &format!("e2e-retention/v1/tenants/{namespace_uid}/clusters/{kanidm_uid}/backups/{old_backup_id}"),
            &format!("{name}-retention-raw"),
        )
        .await;

        cleanup_test_resources(&s.client, name, &repo_name).await;
    }
);

e2e_test!(
    #[serial(backup)]
    backup_schedule_invalid_cron_rejected_by_webhook,
    {
        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        let schedule_api = Api::<KanidmBackupSchedule>::namespaced(client.clone(), "default");

        let cases: Vec<(&str, &str)> = vec![
            ("not-a-cron", "test-invalid-cron-nonsense"),
            ("60 * * * *", "test-invalid-cron-60-minute"),
            // Parses but never fires: Kanidm would refuse to start with it.
            ("0 0 31 2 *", "test-invalid-cron-never-fires"),
        ];

        for (invalid_cron, schedule_name) in cases {
            force_delete_and_wait(schedule_api.clone(), schedule_name).await;

            let schedule = KanidmBackupSchedule::new(
                schedule_name,
                KanidmBackupScheduleSpec {
                    kanidm_ref: ScheduleKanidmRef {
                        name: "nonexistent-kanidm".to_string(),
                    },
                    repository_ref: ScheduleRepositoryRef {
                        name: "nonexistent-repo".to_string(),
                    },
                    schedule: invalid_cron.to_string(),
                    time_zone: "UTC".to_string(),
                    suspend: true,
                    concurrency_policy: "Forbid".to_string(),
                    jitter_seconds: None,
                    local_versions: 7,
                    retention: None,
                },
            );
            let result = schedule_api.create(&PostParams::default(), &schedule).await;
            assert!(
                result.is_err(),
                "schedule with invalid cron '{invalid_cron}' should be rejected by webhook"
            );
            let err_msg = result.unwrap_err().to_string();
            assert!(
                err_msg.contains("invalid cron schedule"),
                "error should mention invalid cron schedule for '{invalid_cron}', got: {err_msg}"
            );
        }
    }
);

e2e_test!(
    #[serial(backup)]
    backup_schedule_single_local_version_rejected,
    {
        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        let schedule_api = Api::<KanidmBackupSchedule>::namespaced(client.clone(), "default");
        let schedule_name = "test-single-local-version";
        force_delete_and_wait(schedule_api.clone(), schedule_name).await;

        let schedule = KanidmBackupSchedule::new(
            schedule_name,
            KanidmBackupScheduleSpec {
                kanidm_ref: ScheduleKanidmRef {
                    name: "nonexistent-kanidm".to_string(),
                },
                repository_ref: ScheduleRepositoryRef {
                    name: "nonexistent-repo".to_string(),
                },
                schedule: "0 2 * * *".to_string(),
                time_zone: "UTC".to_string(),
                suspend: true,
                concurrency_policy: "Forbid".to_string(),
                jitter_seconds: None,
                local_versions: 1,
                retention: None,
            },
        );
        let result = schedule_api.create(&PostParams::default(), &schedule).await;
        assert!(
            result.is_err(),
            "schedule with localVersions 1 should be rejected"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("localVersions must be"),
            "error should mention the localVersions minimum, got: {err_msg}"
        );
    }
);

e2e_test!(
    #[serial(backup)]
    backup_finalizer_holds_deletion_until_s3_cleanup,
    {
        let name = "test-finalizer-hold";
        let repo_name = format!("{name}-repo");

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        create_repository(&s.client, &repo_name, "e2e-finalizer", MINIO_CREDS_SECRET).await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(s.client.clone(), "default");
        test_wait_for(repo_api, &repo_name, is_repo_ready()).await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();

        let backup_name = trigger_backup_on_primary(&s.client, name).await;
        let backup_id = uuid::Uuid::new_v4().to_string();
        let manifest_key = upload_backup_to_s3(
            &s.client,
            super::UploadOptions::new(
                name,
                "e2e-finalizer",
                &backup_name,
                &backup_id,
                &kanidm_uid,
                &kanidm.spec.domain.clone(),
            ),
        )
        .await;
        let backup_cr_name = create_backup_cr_and_wait(
            &s.client,
            &backup_id,
            name,
            &kanidm_uid,
            &repo_name,
            &manifest_key,
        )
        .await;

        let backup_api = Api::<KanidmBackup>::namespaced(s.client.clone(), "default");
        let backup_with_finalizer = backup_api.get(&backup_cr_name).await.unwrap();
        assert!(
            backup_with_finalizer
                .metadata
                .finalizers
                .as_ref()
                .is_some_and(|f| f.iter().any(|s| s == "kanidmbackups.kaniop.rs/finalizer")),
            "backup should have finalizer attached"
        );

        backup_api
            .delete(&backup_cr_name, &Default::default())
            .await
            .ok();

        tokio::time::sleep(Duration::from_secs(2)).await;

        let deleting_backup = backup_api.get(&backup_cr_name).await.unwrap();
        assert!(
            deleting_backup.metadata.deletion_timestamp.is_some(),
            "backup should have deletionTimestamp set"
        );
        assert!(
            deleting_backup
                .metadata
                .finalizers
                .as_ref()
                .is_some_and(|f| f.iter().any(|s| s == "kanidmbackups.kaniop.rs/finalizer")),
            "finalizer should still be present during deletion"
        );

        poll_until("backup CR fully deleted", || {
            let api = backup_api.clone();
            let name = backup_cr_name.clone();
            async move {
                if api.get(&name).await.is_err() {
                    Some(())
                } else {
                    None
                }
            }
        })
        .await;

        cleanup_test_resources(&s.client, name, &repo_name).await;
    }
);

e2e_test!(
    #[serial(backup)]
    backup_phantom_discovered_record_is_discarded,
    {
        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        let kanidm_name = "test-phantom-missing";
        let repo_name = "test-phantom-repo";
        let s3_prefix = format!("e2e-phantom-{}", &uuid::Uuid::new_v4().to_string()[..8]);

        cleanup_test_resources(&client, kanidm_name, repo_name).await;

        // Validation only needs a repository: no Kanidm instance and no upload. Both records
        // address a well-formed key inside the repository prefix that was never written, so the
        // data mover gets a real NoSuchKey back from MinIO.
        create_repository(&client, repo_name, &s3_prefix, MINIO_CREDS_SECRET).await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(client.clone(), "default");
        test_wait_for(repo_api, repo_name, is_repo_ready()).await;

        // The `tenants/` segment of the S3 key is the namespace NAME (see `upload_backup_to_s3_internal`
        // and the matching producers in `transport.rs` / `legacy.rs` and consumer in `discovery.rs`).
        // Nothing is uploaded here, but keep the convention so this fixture cannot be "corrected"
        // back to a real Namespace UID (naming debt tracked as issue #1084).
        let namespace_uid = "default";
        let kanidm_uid = uuid::Uuid::new_v4().to_string();

        let user_backup_id = uuid::Uuid::new_v4().to_string();
        let discovered_backup_id = uuid::Uuid::new_v4().to_string();
        let user_cr_name = format!("kb-{}", &user_backup_id[..8]);
        let discovered_cr_name = format!("kb-{}", &discovered_backup_id[..8]);

        let phantom_backup = |name: &str, backup_id: &str, discovered: bool| {
            let mut labels = std::collections::BTreeMap::from([
                ("kaniop.rs/backup-id".to_string(), backup_id.to_string()),
                ("kaniop.rs/repository".to_string(), repo_name.to_string()),
            ]);
            if discovered {
                labels.insert("kaniop.rs/discovered".to_string(), "true".to_string());
            }
            KanidmBackup {
                metadata: kube::api::ObjectMeta {
                    name: Some(name.to_string()),
                    namespace: Some("default".to_string()),
                    labels: Some(labels),
                    ..Default::default()
                },
                spec: KanidmBackupSpec {
                    backup_id: backup_id.to_string(),
                    kanidm_ref: BackupKanidmRef {
                        name: kanidm_name.to_string(),
                        uid: kanidm_uid.clone(),
                    },
                    repository_ref: BackupRepositoryRef {
                        name: repo_name.to_string(),
                    },
                    manifest_key: format!(
                        "{s3_prefix}/v1/tenants/{namespace_uid}/clusters/{kanidm_uid}/backups/{backup_id}/manifest.json"
                    ),
                },
                status: None,
            }
        };

        let backup_api = Api::<KanidmBackup>::namespaced(client.clone(), "default");
        backup_api
            .create(
                &PostParams::default(),
                &phantom_backup(&user_cr_name, &user_backup_id, false),
            )
            .await
            .unwrap();
        backup_api
            .create(
                &PostParams::default(),
                &phantom_backup(&discovered_cr_name, &discovered_backup_id, true),
            )
            .await
            .unwrap();

        // User-authored record: an absent manifest is a real error, so it is parked Invalid.
        test_wait_for(
            backup_api.clone(),
            &user_cr_name,
            is_backup_phase(KanidmBackupPhase::Invalid),
        )
        .await;

        let user_backup = backup_api.get(&user_cr_name).await.unwrap();
        let user_status = user_backup.status.as_ref().unwrap();
        assert_eq!(
            user_status.phase,
            KanidmBackupPhase::Invalid,
            "a user-authored backup with an absent manifest should be Invalid"
        );
        let ready_cond = user_status
            .conditions
            .iter()
            .find(|c| c.type_ == "Ready")
            .expect("Ready condition should exist for the user-authored record");
        assert_eq!(
            ready_cond.status, "False",
            "an absent manifest must not report Ready"
        );
        assert_eq!(
            ready_cond.reason, "ManifestAbsent",
            "Ready condition reason should be ManifestAbsent, got: {}",
            ready_cond.reason
        );

        // Discovered record: same absent manifest, but it is only a catalogue entry, so it is
        // discarded through the normal deletion flow (validation Job fails -> delete -> finalizer
        // cleanup), which requeues on a timer. Allow more than the default polling budget.
        poll_until_with_timeout(
            "phantom discovered backup record is discarded",
            Duration::from_secs(180),
            || {
                let api = backup_api.clone();
                let cr_name = discovered_cr_name.clone();
                async move {
                    if api.get(&cr_name).await.is_err() {
                        Some(())
                    } else {
                        None
                    }
                }
            },
        )
        .await;

        assert!(
            backup_api.get(&user_cr_name).await.is_ok(),
            "only the discovered record is discarded; the user-authored record must survive"
        );

        let event_api = Api::<Event>::namespaced(client.clone(), "default");
        let event_opts = ListParams::default().fields(&format!(
            "involvedObject.kind=KanidmBackup,involvedObject.apiVersion=kaniop.rs/v1alpha1,involvedObject.name={discovered_cr_name}"
        ));
        check_event_with_timeout(&event_api, &event_opts).await;
        let events = event_api.list(&event_opts).await.unwrap();
        assert!(
            !events.items.is_empty(),
            "events should exist for the discarded record {discovered_cr_name}"
        );
        assert!(
            events.items.iter().any(|event| {
                event.type_.as_deref() == Some("Warning")
                    && event.reason.as_deref() == Some("ManifestAbsent")
                    && event.action.as_deref() == Some("PhantomBackupDiscarded")
            }),
            "expected a Warning ManifestAbsent/PhantomBackupDiscarded event, got: {:?}",
            events
                .items
                .iter()
                .map(|event| {
                    (
                        event.type_.clone(),
                        event.reason.clone(),
                        event.action.clone(),
                    )
                })
                .collect::<Vec<_>>()
        );

        cleanup_test_resources(&client, kanidm_name, repo_name).await;
    }
);

e2e_test!(
    #[serial(backup)]
    backup_discovery_prunes_dangling_invalid_record,
    {
        let name = "test-dangling-prune";
        let repo_name = format!("{name}-repo");
        let schedule_name = format!("{name}-schedule");
        let s3_prefix = format!("e2e-dangling-{}", &uuid::Uuid::new_v4().to_string()[..8]);

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;
        let schedule_api = Api::<KanidmBackupSchedule>::namespaced(client.clone(), "default");
        force_delete_and_wait(schedule_api.clone(), &schedule_name).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        create_repository(&s.client, &repo_name, &s3_prefix, MINIO_CREDS_SECRET).await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(s.client.clone(), "default");
        test_wait_for(repo_api, &repo_name, is_repo_ready()).await;

        let sts_name = format!("{name}-{DEFAULT_REPLICA_GROUP_NAME}");
        let statefulset_api = Api::<StatefulSet>::namespaced(s.client.clone(), "default");
        test_wait_for(statefulset_api.clone(), &sts_name, is_statefulset_ready).await;
        test_wait_for(s.kanidm_api.clone(), name, is_kanidm("Available")).await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();

        // A live (non-suspended) schedule is what drives discovery scans, but the cron is set to
        // once a year so Kanidm cannot produce and upload further backups while the test runs.
        // Retention is left unset, which keeps the default 24h minAge: the record under test is
        // far too young for the retention path, so the dangling prune is the only thing that can
        // delete it.
        let schedule_api = Api::<KanidmBackupSchedule>::namespaced(s.client.clone(), "default");
        let schedule = KanidmBackupSchedule::new(
            &schedule_name,
            KanidmBackupScheduleSpec {
                kanidm_ref: ScheduleKanidmRef {
                    name: name.to_string(),
                },
                repository_ref: ScheduleRepositoryRef {
                    name: repo_name.to_string(),
                },
                schedule: "0 0 1 1 *".to_string(),
                time_zone: "UTC".to_string(),
                suspend: false,
                concurrency_policy: "Forbid".to_string(),
                jitter_seconds: None,
                local_versions: 3,
                retention: None,
            },
        );
        schedule_api
            .create(&PostParams::default(), &schedule)
            .await
            .unwrap();

        // Wait for the first successful discovery scan to establish a baseline timestamp.
        // This ensures we can verify that the prune operation advances the timestamp.
        poll_until_with_timeout(
            "first discovery scan completes",
            Duration::from_secs(180),
            || {
                let sched_api = schedule_api.clone();
                let sched_name = schedule_name.clone();
                async move {
                    let schedule = sched_api.get(&sched_name).await.ok()?;
                    let status = schedule.status.as_ref()?;
                    let discovery = status.discovery.as_ref()?;
                    discovery.last_successful_scan_time.as_ref()?;
                    Some(())
                }
            },
        )
        .await;

        // Capture the baseline timestamp immediately before inserting the dangling backup,
        // parsed as a `jiff::Timestamp` (the type the controller serializes) so the later
        // comparison is not sensitive to the fractional-second precision the controller happened
        // to emit.
        let baseline_schedule = schedule_api.get(&schedule_name).await.unwrap();
        let baseline_scan_time: jiff::Timestamp = baseline_schedule
            .status
            .as_ref()
            .and_then(|s| s.discovery.as_ref())
            .and_then(|d| d.last_successful_scan_time.as_deref())
            .expect("baseline scan time should exist after first successful scan")
            .parse()
            .expect("baseline scan time should be a valid RFC 3339 timestamp");

        let backup_id = uuid::Uuid::new_v4().to_string();
        let dangling_cr_name = format!("kb-{}", &backup_id[..8]);
        let backup_api = Api::<KanidmBackup>::namespaced(s.client.clone(), "default");

        // The `tenants/` segment is the namespace NAME, matching what the discover Job scans (see
        // the note in `upload_backup_to_s3_internal` and issue #1084). The manifest is NEVER
        // uploaded, so this key can never appear in a snapshot and no payload cleanup can find it.
        let manifest_key = format!(
            "{s3_prefix}/v1/tenants/default/clusters/{kanidm_uid}/backups/{backup_id}/manifest.json"
        );

        // A USER-AUTHORED record (status: None, no `kaniop.rs/discovered` label yet). The harness
        // writes only the spec it creates and the metadata label below; it NEVER touches
        // `.status`, so the controller owns `.status.phase` throughout. This is what makes the
        // dangling prune provably the only possible deleter.
        let record = KanidmBackup {
            metadata: kube::api::ObjectMeta {
                name: Some(dangling_cr_name.clone()),
                namespace: Some("default".to_string()),
                labels: Some(
                    [
                        ("kaniop.rs/backup-id".to_string(), backup_id.clone()),
                        ("kaniop.rs/repository".to_string(), repo_name.clone()),
                    ]
                    .into_iter()
                    .collect(),
                ),
                ..Default::default()
            },
            spec: KanidmBackupSpec {
                backup_id: backup_id.clone(),
                kanidm_ref: BackupKanidmRef {
                    name: name.to_string(),
                    uid: kanidm_uid.to_string(),
                },
                repository_ref: BackupRepositoryRef {
                    name: repo_name.to_string(),
                },
                manifest_key: manifest_key.clone(),
            },
            status: None,
        };
        backup_api
            .create(&PostParams::default(), &record)
            .await
            .unwrap();

        // Let the controller park the record in `Invalid` itself: the validation Job reads a
        // manifest that was never written, `handle_manifest_absent` sees a user-authored record,
        // and `mark_backup_invalid` sets phase `Invalid` with a `ManifestAbsent` Ready condition.
        // Because the status is controller-owned, no field-manager conflict is possible here.
        test_wait_for(
            backup_api.clone(),
            &dangling_cr_name,
            is_backup_phase(KanidmBackupPhase::Invalid),
        )
        .await;

        let parked = backup_api.get(&dangling_cr_name).await.unwrap();
        assert!(
            parked.status.as_ref().is_some_and(|status| {
                status.created_at.is_none()
                    && status
                        .conditions
                        .iter()
                        .any(|c| c.type_ == "Ready" && c.reason == "ManifestAbsent")
            }),
            "the controller should park a user-authored absent manifest as Invalid/ManifestAbsent \
             with no createdAt, got: {:?}",
            parked.status
        );

        // NOW attach `kaniop.rs/discovered=true`, which the prune requires. Ordering is load-
        // bearing: while the record was user-authored it parked Invalid; once it is Invalid the
        // controller's Invalid arm only re-applies status (no re-validation, no validation Job),
        // so re-labelling cannot route it into the phantom-discard path. This is a METADATA-only
        // change: merge-patch the label map, leaving spec, finalizers, and status untouched. The
        // webhook's `validate_backup_immutable_spec` compares spec only, so a label-only patch is
        // accepted.
        let mut labeled = backup_api.get(&dangling_cr_name).await.unwrap();
        labeled
            .metadata
            .labels
            .get_or_insert_with(std::collections::BTreeMap::new)
            .insert("kaniop.rs/discovered".to_string(), "true".to_string());
        backup_api
            .patch(
                &dangling_cr_name,
                &PatchParams::default(),
                &Patch::Merge(json!({ "metadata": { "labels": labeled.metadata.labels.clone() } })),
            )
            .await
            .unwrap();

        // The record must still exist at this point: it is only not-yet-discovered, its manifest
        // was never uploaded, and nothing has deleted it yet.
        assert!(
            backup_api.get(&dangling_cr_name).await.is_ok(),
            "the labeled record should still exist before a discovery scan prunes it"
        );

        // The durable signal for a prune is the operator log line `pruned dangling discovered
        // backup` plus the `kaniop_backup_discovery_dangling_pruned_total` counter; what the
        // cluster itself keeps proving is that the record is gone. Pruning happens on a scan tick
        // whose snapshot is complete (e2e cadence: 30s scan tick, 60s stale threshold), so the
        // budget is generous. The single-SSA-apply fix (issue #1082) keeps the `Discovered`
        // condition message intact for the tick that prunes; a later scan legitimately replaces it
        // with a message that has no prune suffix. We therefore latch the prune-message
        // observation and keep polling until it is seen together with the CR deletion and an
        // advanced `lastSuccessfulScanTime`. The predicate is re-evaluated on each poll (its API
        // reads are not atomic), which also covers the CR deletion appearing before the schedule
        // status patch.
        let prune_observed = Arc::new(AtomicBool::new(false));
        poll_until_with_timeout(
            "dangling backup record is pruned by discovery with status",
            Duration::from_secs(300),
            || {
                let api = backup_api.clone();
                let cr_name = dangling_cr_name.clone();
                let sched_api = schedule_api.clone();
                let sched_name = schedule_name.clone();
                let baseline = baseline_scan_time;
                let prune_observed = prune_observed.clone();
                async move {
                    // Read the schedule status first so the prune message is latched even if the
                    // CR deletion has not landed yet or a later scan has already replaced it.
                    let schedule = sched_api.get(&sched_name).await.ok()?;
                    let status = schedule.status.as_ref()?;
                    let discovery = status.discovery.as_ref()?;
                    let discovered_cond = discovery
                        .conditions
                        .iter()
                        .find(|c| c.type_ == "Discovered")?;
                    if discovered_cond.status == "True"
                        && discovered_cond.reason == "DiscoveryComplete"
                        && discovered_cond.message.contains(", pruned 1 dangling")
                    {
                        prune_observed.store(true, Ordering::Relaxed);
                    }
                    // Verify lastSuccessfulScanTime strictly advances past the baseline captured
                    // before the dangling record was inserted. Parsed as timestamps so varying
                    // fractional-second precision cannot make a string comparison wrong.
                    let current_scan_time: jiff::Timestamp = discovery
                        .last_successful_scan_time
                        .as_deref()?
                        .parse()
                        .ok()?;
                    if current_scan_time <= baseline {
                        return None;
                    }
                    // Only a 404 proves the record is actually gone. A live record (even one
                    // still parked `Invalid`) and any other error — a transient 5xx, a timeout,
                    // a non-`Api` client error — keep polling, so the poll cannot be satisfied
                    // without the destructive prune really having run.
                    match api.get(&cr_name).await {
                        Err(kube::Error::Api(err)) if err.code == 404 => {}
                        _ => return None,
                    }
                    // The exact suffix `, pruned 1 dangling` must have been observed at some point
                    // in this poll window; the later scans that clear it cannot erase the latch.
                    if !prune_observed.load(Ordering::Relaxed) {
                        return None;
                    }
                    Some(())
                }
            },
        )
        .await;

        let pruned_schedule = schedule_api.get(&schedule_name).await.unwrap();
        let discovery_conditions = &pruned_schedule
            .status
            .as_ref()
            .expect("schedule status should exist")
            .discovery
            .as_ref()
            .expect("discovery status should exist")
            .conditions;
        assert!(
            !discovery_conditions
                .iter()
                .any(|c| c.type_ == "DiscoveryTruncated" && c.status == "True"),
            "a dangling prune requires a complete snapshot, got: {discovery_conditions:?}"
        );

        // Prove it was the PRUNE, not the phantom-discard path. Only `discard_phantom_backup`
        // publishes a `Warning` event with reason `ManifestAbsent` and action
        // `PhantomBackupDiscarded`; the prune deletes through the normal finalizer flow and emits
        // no such event, so the absence of that event on this record confirms the prune did it.
        let event_api = Api::<Event>::namespaced(s.client.clone(), "default");
        let event_opts = ListParams::default().fields(&format!(
            "involvedObject.kind=KanidmBackup,involvedObject.apiVersion=kaniop.rs/v1alpha1,involvedObject.name={dangling_cr_name}"
        ));
        let events = event_api.list(&event_opts).await.unwrap();
        assert!(
            !events.items.iter().any(|event| {
                event.type_.as_deref() == Some("Warning")
                    && event.reason.as_deref() == Some("ManifestAbsent")
                    && event.action.as_deref() == Some("PhantomBackupDiscarded")
            }),
            "the dangling prune, not the phantom-discard path, must delete the record; found a \
             PhantomBackupDiscarded event: {:?}",
            events
                .items
                .iter()
                .map(|event| {
                    (
                        event.type_.clone(),
                        event.reason.clone(),
                        event.action.clone(),
                    )
                })
                .collect::<Vec<_>>()
        );

        cleanup_test_resources(&s.client, name, &repo_name).await;
        force_delete_and_wait(schedule_api, &schedule_name).await;
    }
);

e2e_test!(
    #[serial(restore)]
    backup_client_side_encryption_roundtrip,
    {
        let name = "test-cse-roundtrip";
        let repo_name = format!("{name}-repo");
        let kek_secret_name = format!("{name}-kek");
        let kek_secret_key = "ENCRYPTION_KEY";

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        // This Secret intentionally lacks the legacy "encryption-key" entry.
        create_kek_secret(&s.client, &kek_secret_name, kek_secret_key, &[0x42u8; 32]).await;

        create_repository_with_encryption(
            &s.client,
            &repo_name,
            "e2e-cse-rt",
            MINIO_CREDS_SECRET,
            Some(RepositoryEncryption {
                mode: EncryptionMode::ClientSide,
                key_id: None,
                key_ref: Some(EncryptionKeyRef {
                    name: kek_secret_name.clone(),
                    key: kek_secret_key.to_string(),
                }),
            }),
        )
        .await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(s.client.clone(), "default");
        test_wait_for(repo_api, &repo_name, is_repo_ready()).await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();
        let image = kanidm.spec.image.clone();
        let domain = kanidm.spec.domain.clone();
        let kanidm_version = kanidm
            .status
            .as_ref()
            .and_then(|s| s.version.as_ref())
            .map(|v| v.image_tag.clone())
            .unwrap_or_else(|| "unknown".to_string());

        let marker = RestoreMarker::create(name).await;
        let backup_name = trigger_backup_on_primary(&s.client, name).await;

        let sts_name = format!("{name}-{DEFAULT_REPLICA_GROUP_NAME}");
        let statefulset_api =
            Api::<k8s_openapi::api::apps::v1::StatefulSet>::namespaced(s.client.clone(), "default");
        let mut sts = statefulset_api.get(&sts_name).await.unwrap();
        sts.spec.as_mut().unwrap().replicas = Some(0);
        sts.metadata.managed_fields = None;
        statefulset_api
            .patch(
                &sts_name,
                &kube::api::PatchParams::apply("e2e-test").force(),
                &kube::api::Patch::Apply(&sts),
            )
            .await
            .unwrap();

        poll_until("kanidm scaled to 0", || {
            let statefulset_api = statefulset_api.clone();
            let sts_name = sts_name.clone();
            async move {
                let sts = statefulset_api.get(&sts_name).await.ok()?;
                let ready = sts
                    .status
                    .as_ref()
                    .and_then(|s| s.ready_replicas)
                    .unwrap_or(0);
                if ready == 0 { Some(()) } else { None }
            }
        })
        .await;

        let backup_id = uuid::Uuid::new_v4().to_string();
        let manifest_key = upload_backup_to_s3_with_encryption_key(
            &s.client,
            super::UploadOptions::new(
                name,
                "e2e-cse-rt",
                &backup_name,
                &backup_id,
                &kanidm_uid,
                &domain,
            )
            .with_encryption(&kek_secret_name, kek_secret_key)
            .with_extra_fields(Some(json!({
                "encryptionMode": "clientSide",
                "kanidmVersion": kanidm_version
            }))),
        )
        .await;
        let backup_cr_name = create_backup_cr_and_wait(
            &s.client,
            &backup_id,
            name,
            &kanidm_uid,
            &repo_name,
            &manifest_key,
        )
        .await;

        let backup_api = Api::<KanidmBackup>::namespaced(s.client.clone(), "default");
        let ready_backup = backup_api.get(&backup_cr_name).await.unwrap();
        let ready_status = ready_backup.status.as_ref().unwrap();
        assert!(
            ready_status.consistency.is_some(),
            "encrypted backup should report consistency"
        );
        assert!(
            ready_status.size_bytes.is_some_and(|s| s > 0),
            "encrypted backup should report non-zero size"
        );

        let mut sts = statefulset_api.get(&sts_name).await.unwrap();
        sts.spec.as_mut().unwrap().replicas = Some(1);
        sts.metadata.managed_fields = None;
        statefulset_api
            .patch(
                &sts_name,
                &kube::api::PatchParams::apply("e2e-test").force(),
                &kube::api::Patch::Apply(&sts),
            )
            .await
            .unwrap();

        test_wait_for(s.kanidm_api.clone(), name, is_kanidm("Available")).await;
        marker.delete(name).await;

        let restore_name = format!("{name}-restore");
        let restore = KanidmRestore::new(
            &restore_name,
            KanidmRestoreSpec {
                target_ref: KanidmRestoreTargetRef {
                    name: name.to_string(),
                    uid: kanidm_uid.to_string(),
                },
                source: KanidmRestoreSource {
                    local: None,
                    backup_ref: Some(KanidmRestoreBackupRefSource {
                        name: backup_cr_name.clone(),
                    }),
                },
                restore_image: image,
                safety_backup: Some(SafetyBackupConfig {
                    repository_ref: Some(SafetyBackupRepositoryRef {
                        name: repo_name.clone(),
                    }),
                    skip: false,
                }),
            },
        );

        let restore_api = Api::<KanidmRestore>::namespaced(s.client.clone(), "default");
        restore_api
            .create(&PostParams::default(), &restore)
            .await
            .unwrap();

        test_wait_for(
            restore_api.clone(),
            &restore_name,
            is_restore_phase(KanidmRestorePhase::Completed),
        )
        .await;

        let final_restore = restore_api.get(&restore_name).await.unwrap();
        let status = final_restore.status.unwrap();
        assert_eq!(status.phase, KanidmRestorePhase::Completed);
        assert!(status.database_mutation_started);
        marker.assert_restored(name).await;
        assert!(status.safety_backup_ref.is_some());

        cleanup_test_resources(&s.client, name, &repo_name).await;
        let secret_api =
            Api::<k8s_openapi::api::core::v1::Secret>::namespaced(s.client.clone(), "default");
        force_delete_and_wait(secret_api, &kek_secret_name).await;
    }
);

e2e_test!(
    #[serial(restore)]
    backup_provider_managed_sse_roundtrip,
    {
        let name = "test-sse-pm-roundtrip";
        let repo_name = format!("{name}-repo");

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        create_repository_with_encryption(
            &s.client,
            &repo_name,
            "e2e-sse-pm",
            MINIO_CREDS_SECRET,
            Some(RepositoryEncryption {
                mode: EncryptionMode::ProviderManaged,
                key_id: None,
                key_ref: None,
            }),
        )
        .await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(s.client.clone(), "default");
        test_wait_for(repo_api, &repo_name, is_repo_ready()).await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();
        let image = kanidm.spec.image.clone();
        let domain = kanidm.spec.domain.clone();
        let kanidm_version = kanidm
            .status
            .as_ref()
            .and_then(|s| s.version.as_ref())
            .map(|v| v.image_tag.clone())
            .unwrap_or_else(|| "unknown".to_string());

        let marker = RestoreMarker::create(name).await;
        let backup_name = trigger_backup_on_primary(&s.client, name).await;

        let sts_name = format!("{name}-{DEFAULT_REPLICA_GROUP_NAME}");
        let statefulset_api =
            Api::<k8s_openapi::api::apps::v1::StatefulSet>::namespaced(s.client.clone(), "default");
        let mut sts = statefulset_api.get(&sts_name).await.unwrap();
        sts.spec.as_mut().unwrap().replicas = Some(0);
        sts.metadata.managed_fields = None;
        statefulset_api
            .patch(
                &sts_name,
                &kube::api::PatchParams::apply("e2e-test").force(),
                &kube::api::Patch::Apply(&sts),
            )
            .await
            .unwrap();

        poll_until("kanidm scaled to 0", || {
            let statefulset_api = statefulset_api.clone();
            let sts_name = sts_name.clone();
            async move {
                let sts = statefulset_api.get(&sts_name).await.ok()?;
                let ready = sts
                    .status
                    .as_ref()
                    .and_then(|s| s.ready_replicas)
                    .unwrap_or(0);
                if ready == 0 { Some(()) } else { None }
            }
        })
        .await;

        let backup_id = uuid::Uuid::new_v4().to_string();
        // The `tenants/` segment of the S3 key is the namespace NAME, not its UID, despite the
        // field being called `namespaceUid`. See `upload_backup_to_s3_internal` and issue #1084.
        let namespace_uid = "default";
        let manifest_key = format!(
            "e2e-sse-pm/v1/tenants/{namespace_uid}/clusters/{kanidm_uid}/backups/{backup_id}/manifest.json"
        );

        let operation_doc = serde_json::json!({
            "apiVersion": "backup.kaniop.rs/v1alpha1",
            "kind": "OperationDocument",
            "operation": "upload",
            "payloadPath": format!("/data/{backup_name}"),
            "bucket": MINIO_BUCKET,
            "prefix": "e2e-sse-pm",
            "endpoint": MINIO_ENDPOINT,
            "region": MINIO_REGION,
            "forcePathStyle": true,
            "caBundlePath": "/run/kaniop-ca-bundle/ca-bundle.pem",
            "backupId": backup_id,
            "namespaceUid": namespace_uid,
            "kanidmUid": kanidm_uid,
            "kanidmName": name,
            "domain": domain,
            "kanidmVersion": kanidm_version,
            "consistency": "kanidm-offline",
            "reason": "e2e-test",
            "resultPath": "/run/kaniop-result/result.json",
            "maxConcurrentParts": 4,
            "maxRetries": 3,
            "encryptionMode": "providerManaged",
        });

        let data_mover_image = std::env::var("DATA_MOVER_IMAGE").unwrap_or_else(|_| {
            format!(
                "ghcr.io/pando85/kaniop-data-mover:{}",
                option_env!("GIT_SHA").unwrap_or("aed6d7e")
            )
        });

        let op_cm_name = format!("{name}-upload-op");
        let cm_api =
            Api::<k8s_openapi::api::core::v1::ConfigMap>::namespaced(s.client.clone(), "default");
        force_delete_and_wait(cm_api.clone(), &op_cm_name).await;
        let op_cm = k8s_openapi::api::core::v1::ConfigMap {
            metadata: kube::api::ObjectMeta {
                name: Some(op_cm_name.clone()),
                namespace: Some("default".to_string()),
                ..Default::default()
            },
            data: Some(
                [(
                    "operation.json".to_string(),
                    serde_json::to_string(&operation_doc).unwrap(),
                )]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        };
        cm_api.create(&PostParams::default(), &op_cm).await.unwrap();

        let job_api = Api::<Job>::namespaced(s.client.clone(), "default");
        let upload_job_name = format!("{name}-upload");
        force_delete_and_wait(job_api.clone(), &upload_job_name).await;
        let upload_job: Job = serde_json::from_value(json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {
                "name": upload_job_name,
                "namespace": "default"
            },
            "spec": {
                "backoffLimit": 1,
                "template": {
                    "spec": {
                        "restartPolicy": "Never",
                        "containers": [{
                            "name": "data-mover",
                            "image": data_mover_image,
                            "command": ["/bin/kaniop-data-mover", "upload"],
                            "env": [
                                {"name": "AWS_ACCESS_KEY_ID", "valueFrom": {"secretKeyRef": {"name": MINIO_CREDS_SECRET, "key": "AWS_ACCESS_KEY_ID"}}},
                                {"name": "AWS_SECRET_ACCESS_KEY", "valueFrom": {"secretKeyRef": {"name": MINIO_CREDS_SECRET, "key": "AWS_SECRET_ACCESS_KEY"}}},
                                {"name": "RUST_LOG", "value": "info"},
                                {"name": "SSL_CERT_FILE", "value": "/run/kaniop-ca-bundle/ca-bundle.pem"}
                            ],
                            "volumeMounts": [
                                {"name": "data", "mountPath": "/data"},
                                {"name": "operation", "mountPath": "/run/kaniop"},
                                {"name": "ca-bundle", "mountPath": "/run/kaniop-ca-bundle"},
                                {"name": "result", "mountPath": "/run/kaniop-result"}
                            ]
                        }],
                        "volumes": [
                            {"name": "data", "persistentVolumeClaim": {"claimName": format!("kanidm-data-{sts_name}-0")}},
                            {"name": "operation", "configMap": {"name": op_cm_name}},
                            {"name": "ca-bundle", "configMap": {"name": MINIO_CA_CM, "items": [{"key": "ca.crt", "path": "ca-bundle.pem"}]}},
                            {"name": "result", "emptyDir": {}}
                        ]
                    }
                }
            }
        }))
        .unwrap();

        job_api
            .create(&PostParams::default(), &upload_job)
            .await
            .unwrap();

        let job_outcome = poll_until_with_timeout(
            "upload job reaches terminal state",
            Duration::from_secs(120),
            || {
                let job_api = job_api.clone();
                let job_name = upload_job_name.clone();
                async move {
                    let job = job_api.get(&job_name).await.ok()?;
                    let status = job.status.as_ref()?;
                    if status.succeeded.is_some_and(|v| v > 0) {
                        Some("succeeded")
                    } else if status.failed.is_some_and(|v| v > 0) {
                        Some("failed")
                    } else {
                        None
                    }
                }
            },
        )
        .await;

        if job_outcome == "failed" {
            let pod_api_for_logs = Api::<Pod>::namespaced(s.client.clone(), "default");
            let pods = pod_api_for_logs
                .list(
                    &kube::api::ListParams::default()
                        .labels(&format!("job-name={upload_job_name}")),
                )
                .await
                .unwrap();
            let mut logs = String::new();
            for pod in &pods.items {
                let pod_name = pod.metadata.name.as_ref().unwrap();
                if let Ok(pod_logs) = pod_api_for_logs.logs(pod_name, &LogParams::default()).await {
                    if !pod_logs.is_empty() {
                        logs = pod_logs;
                        break;
                    }
                }
            }
            let logs_lower = logs.to_lowercase();
            assert!(
                logs_lower.contains("encryption")
                    || logs_lower.contains("sse")
                    || logs_lower.contains("kes")
                    || logs_lower.contains("notimplemented")
                    || logs_lower.contains("server side encryption")
                    || logs_lower.contains("accessdenied"),
                "upload job failed but logs do not contain expected SSE/encryption rejection error.\n\
                 This proves the providerManaged SSE header was sent and rejected by the storage provider.\n\
                 Logs:\n{logs}"
            );
            eprintln!(
                "providerManaged SSE upload rejected by storage provider as expected (no KES). \
                 This validates that the x-amz-server-side-encryption header was sent."
            );
            cleanup_test_resources(&s.client, name, &repo_name).await;
        } else {
            let backup_cr_name = format!("kb-{}", &backup_id[..8]);
            let backup_cr = KanidmBackup {
                metadata: kube::api::ObjectMeta {
                    name: Some(backup_cr_name.clone()),
                    namespace: Some("default".to_string()),
                    ..Default::default()
                },
                spec: KanidmBackupSpec {
                    backup_id: backup_id.clone(),
                    kanidm_ref: BackupKanidmRef {
                        name: name.to_string(),
                        uid: kanidm_uid.to_string(),
                    },
                    repository_ref: BackupRepositoryRef {
                        name: repo_name.clone(),
                    },
                    manifest_key: manifest_key.clone(),
                },
                status: None,
            };
            let backup_api = Api::<KanidmBackup>::namespaced(s.client.clone(), "default");
            backup_api
                .create(&PostParams::default(), &backup_cr)
                .await
                .unwrap();

            test_wait_for(
                backup_api.clone(),
                &backup_cr_name,
                is_backup_phase(KanidmBackupPhase::Ready),
            )
            .await;

            let mut sts = statefulset_api.get(&sts_name).await.unwrap();
            sts.spec.as_mut().unwrap().replicas = Some(1);
            sts.metadata.managed_fields = None;
            statefulset_api
                .patch(
                    &sts_name,
                    &kube::api::PatchParams::apply("e2e-test").force(),
                    &kube::api::Patch::Apply(&sts),
                )
                .await
                .unwrap();

            test_wait_for(s.kanidm_api.clone(), name, is_kanidm("Available")).await;
            marker.delete(name).await;

            let restore_name = format!("{name}-restore");
            let restore = KanidmRestore::new(
                &restore_name,
                KanidmRestoreSpec {
                    target_ref: KanidmRestoreTargetRef {
                        name: name.to_string(),
                        uid: kanidm_uid.to_string(),
                    },
                    source: KanidmRestoreSource {
                        local: None,
                        backup_ref: Some(KanidmRestoreBackupRefSource {
                            name: backup_cr_name.clone(),
                        }),
                    },
                    restore_image: image,
                    safety_backup: Some(SafetyBackupConfig {
                        repository_ref: Some(SafetyBackupRepositoryRef {
                            name: repo_name.clone(),
                        }),
                        skip: false,
                    }),
                },
            );

            let restore_api = Api::<KanidmRestore>::namespaced(s.client.clone(), "default");
            restore_api
                .create(&PostParams::default(), &restore)
                .await
                .unwrap();

            test_wait_for(
                restore_api.clone(),
                &restore_name,
                is_restore_phase(KanidmRestorePhase::Completed),
            )
            .await;

            let final_restore = restore_api.get(&restore_name).await.unwrap();
            let status = final_restore.status.unwrap();
            assert_eq!(status.phase, KanidmRestorePhase::Completed);
            assert!(status.database_mutation_started);
            marker.assert_restored(name).await;

            eprintln!(
                "providerManaged SSE upload succeeded: MinIO accepted the x-amz-server-side-encryption header. Full roundtrip completed."
            );

            cleanup_test_resources(&s.client, name, &repo_name).await;
        }
    }
);

e2e_test!(
    #[serial(backup)]
    backup_schedule_retention_keep_last_deletes_expired_cr_and_s3_prefix,
    {
        let name = "test-ret-keep2";
        let repo_name = format!("{name}-repo");
        let schedule_name = format!("{name}-schedule");
        let s3_prefix = format!("e2e-ret-keep2-{}", &uuid::Uuid::new_v4().to_string()[..8]);

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;
        let schedule_api = Api::<KanidmBackupSchedule>::namespaced(client.clone(), "default");
        force_delete_and_wait(schedule_api.clone(), &schedule_name).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        create_repository(&s.client, &repo_name, &s3_prefix, MINIO_CREDS_SECRET).await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(s.client.clone(), "default");
        test_wait_for(repo_api, &repo_name, is_repo_ready()).await;

        let schedule_api = Api::<KanidmBackupSchedule>::namespaced(s.client.clone(), "default");
        let schedule = KanidmBackupSchedule::new(
            &schedule_name,
            KanidmBackupScheduleSpec {
                kanidm_ref: ScheduleKanidmRef {
                    name: name.to_string(),
                },
                repository_ref: ScheduleRepositoryRef {
                    name: repo_name.to_string(),
                },
                schedule: "*/5 * * * *".to_string(),
                time_zone: "UTC".to_string(),
                suspend: false,
                concurrency_policy: "Forbid".to_string(),
                jitter_seconds: None,
                local_versions: 3,
                retention: Some(RetentionPolicySpec {
                    keep_last: 2,
                    daily: 0,
                    weekly: 0,
                    monthly: 0,
                    min_age: "0h".to_string(),
                }),
            },
        );
        schedule_api
            .create(&PostParams::default(), &schedule)
            .await
            .unwrap();

        let sts_name = format!("{name}-{DEFAULT_REPLICA_GROUP_NAME}");
        let statefulset_api = Api::<StatefulSet>::namespaced(s.client.clone(), "default");
        test_wait_for(statefulset_api.clone(), &sts_name, is_statefulset_ready).await;
        test_wait_for(s.kanidm_api.clone(), name, is_kanidm("Available")).await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();
        // The `tenants/` segment of the S3 key is the namespace NAME (see `upload_backup_to_s3_internal`
        // and the matching producers in `transport.rs` / `legacy.rs` and consumer in `discovery.rs`).
        // Keep the manual discover Job's `namespaceUid` identical to what the helper uploaded under.
        let namespace_uid = "default";

        let mut backup_ids = Vec::new();
        for _ in 0..3 {
            let backup_name = trigger_backup_on_primary(&s.client, name).await;
            let backup_id = uuid::Uuid::new_v4().to_string();
            let manifest_key = upload_backup_to_s3(
                &s.client,
                super::UploadOptions::new(
                    name,
                    &s3_prefix,
                    &backup_name,
                    &backup_id,
                    &kanidm_uid,
                    &kanidm.spec.domain.clone(),
                ),
            )
            .await;
            let _backup_cr_name = create_backup_cr_and_wait(
                &s.client,
                &backup_id,
                name,
                &kanidm_uid,
                &repo_name,
                &manifest_key,
            )
            .await;
            backup_ids.push(backup_id);
        }

        assert_eq!(backup_ids.len(), 3);

        let expired_backup_id = &backup_ids[0];
        let expired_cr_name = format!("kb-{}", &expired_backup_id[..8]);
        let expired_prefix = format!(
            "{s3_prefix}/v1/tenants/{namespace_uid}/clusters/{kanidm_uid}/backups/{expired_backup_id}/"
        );

        let mut schedule_obj = schedule_api.get(&schedule_name).await.unwrap();
        schedule_obj.metadata.managed_fields = None;
        let mut annotations = schedule_obj
            .metadata
            .annotations
            .clone()
            .unwrap_or_default();
        annotations.insert("kaniop.rs/trigger-retention".to_string(), "now".to_string());
        schedule_obj.metadata.annotations = Some(annotations);
        schedule_api
            .replace(
                &schedule_name,
                &kube::api::PostParams::default(),
                &schedule_obj,
            )
            .await
            .unwrap();

        // Finalizer removal is now gated on discovery observing the deletion: a discover Job for
        // this schedule's repository that started before the deletion completed may still report
        // the expired manifest key, so the CR legitimately lingers in Terminating for one
        // discovery cycle (e2e cadence: 30s scan tick, 60s stale threshold, ~120s nominal) before
        // the key is absent from a snapshot. The same gate is what keeps the `remaining.len() == 2`
        // assertion below from being resurrected by a stale snapshot. The 300s budget allows ~2.5
        // nominal cycles.
        poll_until_with_timeout(
            "schedule retention deletes expired backup CR",
            Duration::from_secs(300),
            || {
                let backup_api = Api::<KanidmBackup>::namespaced(s.client.clone(), "default");
                let expired_cr_name = expired_cr_name.clone();
                async move {
                    if backup_api.get(&expired_cr_name).await.is_err() {
                        Some(())
                    } else {
                        None
                    }
                }
            },
        )
        .await;

        let backup_api = Api::<KanidmBackup>::namespaced(s.client.clone(), "default");
        let remaining: Vec<_> = backup_api
            .list(&Default::default())
            .await
            .unwrap()
            .items
            .into_iter()
            .filter(|b| b.spec.kanidm_ref.name == name && b.spec.repository_ref.name == repo_name)
            .collect();
        assert_eq!(
            remaining.len(),
            2,
            "keepLast=2 should retain exactly 2 backup CRs, found {}",
            remaining.len()
        );

        let discover_op = serde_json::json!({
            "apiVersion": "backup.kaniop.rs/v1alpha1",
            "kind": "OperationDocument",
            "operation": "discover",
            "bucket": MINIO_BUCKET,
            "prefix": s3_prefix,
            "endpoint": MINIO_ENDPOINT,
            "region": MINIO_REGION,
            "forcePathStyle": true,
            "caBundlePath": "/run/kaniop-ca-bundle/ca-bundle.pem",
            "namespaceUid": namespace_uid,
            "kanidmUid": kanidm_uid,
            "resultPath": "/run/kaniop-result/result.json",
            "maxResults": 1000,
            "maxRetries": 3,
        });

        let discover_cm_name = format!("{name}-discover-check");
        let cm_api =
            Api::<k8s_openapi::api::core::v1::ConfigMap>::namespaced(s.client.clone(), "default");
        force_delete_and_wait(cm_api.clone(), &discover_cm_name).await;
        let discover_cm = k8s_openapi::api::core::v1::ConfigMap {
            metadata: kube::api::ObjectMeta {
                name: Some(discover_cm_name.clone()),
                namespace: Some("default".to_string()),
                ..Default::default()
            },
            data: Some(
                [(
                    "operation.json".to_string(),
                    serde_json::to_string(&discover_op).unwrap(),
                )]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        };
        cm_api
            .create(&PostParams::default(), &discover_cm)
            .await
            .unwrap();

        let job_api = Api::<Job>::namespaced(s.client.clone(), "default");
        let discover_job_name = format!("{name}-discover-check");
        force_delete_and_wait(job_api.clone(), &discover_job_name).await;
        let discover_job: Job = serde_json::from_value(json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {
                "name": discover_job_name,
                "namespace": "default"
            },
            "spec": {
                "backoffLimit": 1,
                "template": {
                    "spec": {
                        "restartPolicy": "Never",
                        "containers": [{
                            "name": "data-mover",
                            "image": data_mover_image(),
                            "command": ["/bin/kaniop-data-mover", "discover"],
                            "env": [
                                {"name": "AWS_ACCESS_KEY_ID", "valueFrom": {"secretKeyRef": {"name": MINIO_CREDS_SECRET, "key": "AWS_ACCESS_KEY_ID"}}},
                                {"name": "AWS_SECRET_ACCESS_KEY", "valueFrom": {"secretKeyRef": {"name": MINIO_CREDS_SECRET, "key": "AWS_SECRET_ACCESS_KEY"}}},
                                {"name": "RUST_LOG", "value": "info"},
                                {"name": "SSL_CERT_FILE", "value": "/run/kaniop-ca-bundle/ca-bundle.pem"}
                            ],
                            "terminationMessagePath": "/run/kaniop-result/result.json",
                            "volumeMounts": [
                                {"name": "operation", "mountPath": "/run/kaniop"},
                                {"name": "ca-bundle", "mountPath": "/run/kaniop-ca-bundle"},
                                {"name": "result", "mountPath": "/run/kaniop-result"}
                            ]
                        }],
                        "volumes": [
                            {"name": "operation", "configMap": {"name": discover_cm_name}},
                            {"name": "ca-bundle", "configMap": {"name": MINIO_CA_CM, "items": [{"key": "ca.crt", "path": "ca-bundle.pem"}]}},
                            {"name": "result", "emptyDir": {}}
                        ]
                    }
                }
            }
        }))
        .unwrap();

        job_api
            .create(&PostParams::default(), &discover_job)
            .await
            .unwrap();

        poll_until("discover job completes", || {
            let job_api = job_api.clone();
            let job_name = discover_job_name.clone();
            async move {
                let job = job_api.get(&job_name).await.ok()?;
                if job
                    .status
                    .as_ref()
                    .is_some_and(|s| s.succeeded.is_some_and(|v| v > 0))
                {
                    Some(())
                } else {
                    None
                }
            }
        })
        .await;

        let pod_api = Api::<Pod>::namespaced(s.client.clone(), "default");
        let pods = pod_api
            .list(
                &kube::api::ListParams::default().labels(&format!("job-name={discover_job_name}")),
            )
            .await
            .unwrap();
        let succeeded_pod = pods
            .items
            .iter()
            .find(|p| {
                p.status.as_ref().and_then(|s| s.phase.as_ref()) == Some(&"Succeeded".to_string())
            })
            .expect("discover job should have a succeeded pod");

        let container_status = succeeded_pod
            .status
            .as_ref()
            .unwrap()
            .container_statuses
            .as_ref()
            .unwrap()
            .iter()
            .find(|cs| cs.name == "data-mover")
            .unwrap();
        let termination_msg = container_status
            .state
            .as_ref()
            .and_then(|s| s.terminated.as_ref())
            .and_then(|t| t.message.as_ref())
            .expect("termination message should exist");

        let result: serde_json::Value = serde_json::from_str(termination_msg).unwrap();
        let manifest_keys = result["discovery"]["manifestKeys"]
            .as_array()
            .expect("discovery should have manifestKeys");

        for key in manifest_keys {
            let key_str = key.as_str().unwrap();
            assert!(
                !key_str.contains(&expired_prefix),
                "expired backup prefix should be deleted from S3, found: {key_str}"
            );
        }

        assert_s3_prefix_empty(
            &s.client,
            MINIO_BUCKET,
            &format!(
                "{s3_prefix}/v1/tenants/{namespace_uid}/clusters/{kanidm_uid}/backups/{expired_backup_id}"
            ),
            &format!("{name}-retention-raw"),
        )
        .await;

        cleanup_test_resources(&s.client, name, &repo_name).await;
        let schedule_api = Api::<KanidmBackupSchedule>::namespaced(s.client.clone(), "default");
        force_delete_and_wait(schedule_api, &schedule_name).await;
    }
);

e2e_test!(
    #[serial(backup)]
    backup_object_lock_defers_deletion,
    {
        let name = "test-objlock-defer";
        let repo_name = format!("{name}-repo");
        let s3_prefix = format!("e2e-objlock-{}", &uuid::Uuid::new_v4().to_string()[..8]);

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        let lock_s3 = minio_lock_s3_config(&s3_prefix);
        let lock_auth = minio_auth_with_deleter(MINIO_CREDS_SECRET, MINIO_CREDS_LIMITED_SECRET);
        create_repository_with_custom_auth(&s.client, &repo_name, lock_s3, lock_auth).await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(s.client.clone(), "default");
        test_wait_for(repo_api, &repo_name, is_repo_ready()).await;

        probe_limited_user_readiness(&s.client, MINIO_LOCK_BUCKET, &s3_prefix, name).await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();
        let domain = kanidm.spec.domain.clone();

        // The `tenants/` segment of the S3 key is the namespace NAME (see `upload_backup_to_s3_internal`
        // and the matching producers in `transport.rs` / `legacy.rs` and consumer in `discovery.rs`).
        // Keep it identical to what the helper uploaded under, so the retention-prefix operations hit
        // the real objects.
        let namespace_uid = "default";

        let backup_name = trigger_backup_on_primary(&s.client, name).await;
        let backup_id = uuid::Uuid::new_v4().to_string();
        let manifest_key = upload_backup_to_s3_in_bucket(
            &s.client,
            MINIO_LOCK_BUCKET,
            super::UploadOptions::new(
                name,
                &s3_prefix,
                &backup_name,
                &backup_id,
                &kanidm_uid,
                &domain,
            ),
        )
        .await;

        let backup_prefix = format!(
            "{s3_prefix}/v1/tenants/{namespace_uid}/clusters/{kanidm_uid}/backups/{backup_id}"
        );
        set_governance_retention_on_prefix(&s.client, MINIO_LOCK_BUCKET, &backup_prefix, name)
            .await;

        let backup_cr_name = create_backup_cr_and_wait(
            &s.client,
            &backup_id,
            name,
            &kanidm_uid,
            &repo_name,
            &manifest_key,
        )
        .await;

        let backup_api = Api::<KanidmBackup>::namespaced(s.client.clone(), "default");
        backup_api
            .delete(&backup_cr_name, &Default::default())
            .await
            .ok();

        poll_until(
            "DeletionDeferred condition appears with AccessDenied",
            || {
                let api = backup_api.clone();
                let cr_name = backup_cr_name.clone();
                async move {
                    let backup = api.get(&cr_name).await.ok()?;
                    let status = backup.status.as_ref()?;
                    let deferred = status
                        .conditions
                        .iter()
                        .find(|c| c.type_ == "DeletionDeferred")?;
                    if deferred.reason == "AccessDenied" || deferred.reason == "ObjectLockRetention"
                    {
                        Some(deferred.reason.clone())
                    } else {
                        None
                    }
                }
            },
        )
        .await;

        let deferred_backup = backup_api.get(&backup_cr_name).await.unwrap();
        let deferred_status = deferred_backup.status.as_ref().unwrap();
        let deferred_condition = deferred_status
            .conditions
            .iter()
            .find(|c| c.type_ == "DeletionDeferred")
            .unwrap();
        assert!(
            deferred_condition.reason == "AccessDenied"
                || deferred_condition.reason == "ObjectLockRetention",
            "expected AccessDenied or ObjectLockRetention, got: {}",
            deferred_condition.reason
        );
        assert!(
            deferred_backup.metadata.deletion_timestamp.is_some(),
            "backup should have deletionTimestamp set"
        );
        // The retry deadline must be persisted, not only returned as Action::requeue:
        // watch events and operator restarts can otherwise immediately recreate
        // another failed deletion Job against the protected object.
        let retry_not_before: i64 = deferred_backup
            .annotations()
            .get("kaniop.rs/deletion-retry-not-before")
            .expect("failed deletion must persist a retry deadline")
            .parse()
            .expect("retry deadline must be a Unix timestamp");
        let now = jiff::Timestamp::now().as_second();
        assert!(
            retry_not_before > now && retry_not_before <= now + 600,
            "retry deadline {retry_not_before} must be in the next 10 minutes (now={now})"
        );
        assert!(
            deferred_backup
                .metadata
                .finalizers
                .as_ref()
                .is_some_and(|f| !f.is_empty()),
            "finalizer should still be present while deletion is deferred"
        );

        clear_retention_and_delete_s3_objects(
            &s.client,
            MINIO_LOCK_BUCKET,
            &format!("{s3_prefix}/v1/tenants/{namespace_uid}/clusters/{kanidm_uid}"),
            name,
        )
        .await;

        poll_until_with_timeout(
            "backup CR fully deleted after retention cleared",
            Duration::from_secs(120),
            || {
                let api = backup_api.clone();
                let cr_name = backup_cr_name.clone();
                async move {
                    if api.get(&cr_name).await.is_err() {
                        Some(())
                    } else {
                        None
                    }
                }
            },
        )
        .await;

        cleanup_test_resources(&s.client, name, &repo_name).await;
    }
);

e2e_test!(
    #[serial(backup)]
    backup_active_restore_defers_deletion,
    {
        let name = "test-restore-defer";
        let repo_name = format!("{name}-repo");

        init_crypto_provider();
        let client = Client::try_default().await.unwrap();
        cleanup_test_resources(&client, name, &repo_name).await;

        let s = setup(
            name,
            Some(json!({
                "storage": STORAGE_VOLUME_CLAIM_TEMPLATE_JSON["storage"].clone(),
                "replicaGroups": [{"name": DEFAULT_REPLICA_GROUP_NAME, "replicas": 1, "primaryNode": true}]
            })),
        )
        .await;

        create_repository(
            &s.client,
            &repo_name,
            "e2e-restore-defer",
            MINIO_CREDS_SECRET,
        )
        .await;
        let repo_api = Api::<KanidmBackupRepository>::namespaced(s.client.clone(), "default");
        test_wait_for(repo_api, &repo_name, is_repo_ready()).await;

        let kanidm = s.kanidm_api.get(name).await.unwrap();
        let kanidm_uid = kanidm.uid().unwrap();
        let domain = kanidm.spec.domain.clone();

        let backup_name = trigger_backup_on_primary(&s.client, name).await;
        let backup_id = uuid::Uuid::new_v4().to_string();
        let manifest_key = upload_backup_to_s3(
            &s.client,
            super::UploadOptions::new(
                name,
                "e2e-restore-defer",
                &backup_name,
                &backup_id,
                &kanidm_uid,
                &domain,
            ),
        )
        .await;
        let backup_cr_name = create_backup_cr_and_wait(
            &s.client,
            &backup_id,
            name,
            &kanidm_uid,
            &repo_name,
            &manifest_key,
        )
        .await;

        let kanidm_api = Api::<Kanidm>::namespaced(s.client.clone(), "default");
        kanidm_api
            .patch(
                name,
                &PatchParams::default(),
                &Patch::Merge(json!({
                    "metadata": {
                        "annotations": {
                            RESTORE_ANNOTATION: "e2e-test-restore-uid"
                        }
                    }
                })),
            )
            .await
            .unwrap();

        let backup_api = Api::<KanidmBackup>::namespaced(s.client.clone(), "default");
        backup_api
            .delete(&backup_cr_name, &Default::default())
            .await
            .ok();

        poll_until("DeletionDeferred with ActiveRestoreReference", || {
            let api = backup_api.clone();
            let cr_name = backup_cr_name.clone();
            async move {
                let backup = api.get(&cr_name).await.ok()?;
                let status = backup.status.as_ref()?;
                let deferred = status
                    .conditions
                    .iter()
                    .find(|c| c.type_ == "DeletionDeferred")?;
                if deferred.reason == "ActiveRestoreReference" {
                    Some(())
                } else {
                    None
                }
            }
        })
        .await;

        let deferred_backup = backup_api.get(&backup_cr_name).await.unwrap();
        let deferred_status = deferred_backup.status.as_ref().unwrap();
        let deferred_condition = deferred_status
            .conditions
            .iter()
            .find(|c| c.type_ == "DeletionDeferred")
            .unwrap();
        assert_eq!(deferred_condition.reason, "ActiveRestoreReference");
        assert!(
            deferred_backup.metadata.deletion_timestamp.is_some(),
            "backup should have deletionTimestamp set"
        );
        assert!(
            deferred_backup
                .metadata
                .finalizers
                .as_ref()
                .is_some_and(|f| !f.is_empty()),
            "finalizer should still be present while deletion is deferred"
        );

        kanidm_api
            .patch(
                name,
                &PatchParams::default(),
                &Patch::Merge(json!({
                    "metadata": {
                        "annotations": {
                            RESTORE_ANNOTATION: null
                        }
                    }
                })),
            )
            .await
            .unwrap();

        poll_until(
            "backup CR fully deleted after restore annotation removed",
            || {
                let api = backup_api.clone();
                let cr_name = backup_cr_name.clone();
                async move {
                    if api.get(&cr_name).await.is_err() {
                        Some(())
                    } else {
                        None
                    }
                }
            },
        )
        .await;

        cleanup_test_resources(&s.client, name, &repo_name).await;
    }
);
