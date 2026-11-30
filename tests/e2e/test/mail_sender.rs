use super::{kanidm::is_kanidm, poll_until, setup_kanidm_connection, wait_for};

use backon::{ExponentialBuilder, Retryable};
use kaniop_operator::kanidm::crd::{Kanidm, MailSenderSpec, MailSenderStatus};
use kaniop_operator::kanidm::reconcile::mail_sender::{
    mail_sender_config_map_name, mail_sender_deployment_name, mail_sender_service_account_name,
};

use std::collections::BTreeMap;

use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::{Namespace, Pod, Secret, SecurityContext};
use k8s_openapi::jiff::Timestamp;
use kube::api::{DeleteParams, ObjectMeta, Patch, PatchParams, PostParams};
use kube::runtime::{conditions, wait::Condition};
use kube::{Api, Client, ResourceExt};
use serde_json::json;

pub(crate) fn is_mail_sender_ready() -> impl Condition<Kanidm> {
    move |obj: Option<&Kanidm>| {
        obj.and_then(|kanidm| kanidm.status.as_ref())
            .and_then(|status| status.mail_sender.as_ref())
            .is_some_and(|ms| ms.ready)
    }
}

fn get_mail_sender_status(kanidm: &Kanidm) -> Option<MailSenderStatus> {
    kanidm.status.as_ref().and_then(|s| s.mail_sender.clone())
}

fn mail_sender_rust_log(deployment: &Deployment) -> Option<&str> {
    deployment
        .spec
        .as_ref()?
        .template
        .spec
        .as_ref()?
        .containers
        .first()?
        .env
        .as_ref()?
        .iter()
        .find(|env| env.name == "RUST_LOG")
        .and_then(|env| env.value.as_deref())
}

pub(crate) async fn create_smtp_secret(
    client: &Client,
    name: &str,
    username: &str,
    password: &str,
) {
    let secret_api = Api::<Secret>::namespaced(client.clone(), "default");

    let mut string_data = BTreeMap::new();
    string_data.insert("username".to_string(), username.to_string());
    string_data.insert("password".to_string(), password.to_string());

    let secret = Secret {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some("default".to_string()),
            ..Default::default()
        },
        string_data: Some(string_data),
        type_: Some("Opaque".to_string()),
        ..Default::default()
    };

    secret_api
        .patch(
            name,
            &PatchParams::apply("e2e-test").force(),
            &Patch::Apply(&secret),
        )
        .await
        .unwrap();
}

async fn create_smtp_secret_with_keys(
    client: &Client,
    name: &str,
    username_key: &str,
    username: &str,
    password_key: &str,
    password: &str,
) {
    let secret_api = Api::<Secret>::namespaced(client.clone(), "default");

    let mut string_data = BTreeMap::new();
    string_data.insert(username_key.to_string(), username.to_string());
    string_data.insert(password_key.to_string(), password.to_string());

    let secret = Secret {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some("default".to_string()),
            ..Default::default()
        },
        string_data: Some(string_data),
        type_: Some("Opaque".to_string()),
        ..Default::default()
    };

    secret_api
        .patch(
            name,
            &PatchParams::apply("e2e-test").force(),
            &Patch::Apply(&secret),
        )
        .await
        .unwrap();
}

async fn cleanup_smtp_secret(client: &Client, name: &str) {
    let secret_api = Api::<Secret>::namespaced(client.clone(), "default");
    match secret_api.delete(name, &DeleteParams::default()).await {
        Ok(_) => {}
        Err(kube::Error::Api(e)) if e.code == 404 => {}
        Err(e) => panic!("failed to delete SMTP credentials secret {name}: {e}"),
    }
}

pub(crate) async fn cleanup_mail_sender(
    client: &Client,
    kanidm_api: &Api<Kanidm>,
    kanidm_name: &str,
    smtp_secret_name: &str,
) {
    kanidm_api
        .patch(
            kanidm_name,
            &PatchParams::default(),
            &Patch::Merge(json!({"spec": {"mailSender": null}})),
        )
        .await
        .unwrap();

    poll_until("mail sender status to be removed", || async {
        kanidm_api
            .get(kanidm_name)
            .await
            .ok()
            .and_then(|k| k.status)
            .and_then(|s| s.mail_sender)
            .is_none()
            .then_some(())
    })
    .await;

    cleanup_smtp_secret(client, smtp_secret_name).await;
}

e2e_test!(mail_sender_create, {
    let name = "test-mail-sender-create";
    let s = setup_kanidm_connection(name).await;

    let smtp_secret_name = format!("{name}-smtp-credentials");
    create_smtp_secret(&s.client, &smtp_secret_name, "smtp-user", "smtp-password").await;

    let kanidm_api = Api::<Kanidm>::namespaced(s.client.clone(), "default");
    let mut kanidm = kanidm_api.get(name).await.unwrap();
    kanidm.spec.mail_sender = Some(MailSenderSpec {
        relay: "smtps://smtp.example.com".to_string(),
        credentials_secret: Some(kaniop_operator::kanidm::crd::MailSenderCredentialsSecret {
            name: smtp_secret_name.clone(),
            ..Default::default()
        }),
        from_address: "kanidm@example.com".to_string(),
        ..Default::default()
    });
    kanidm.metadata.managed_fields = None;
    kanidm_api
        .patch(
            name,
            &PatchParams::apply("e2e-test").force(),
            &Patch::Apply(&kanidm),
        )
        .await
        .unwrap();

    wait_for(kanidm_api.clone(), name, is_kanidm("Available")).await;
    wait_for(kanidm_api.clone(), name, is_mail_sender_ready()).await;

    let kanidm = kanidm_api.get(name).await.unwrap();
    let mail_sender_status = get_mail_sender_status(&kanidm).unwrap();

    assert!(mail_sender_status.ready);
    assert_eq!(
        mail_sender_status.service_account_name,
        mail_sender_service_account_name(name)
    );
    assert_eq!(
        mail_sender_status.token_secret_name,
        mail_sender_config_map_name(name)
    );
    assert_eq!(
        mail_sender_status.deployment_name,
        mail_sender_deployment_name(name)
    );
    assert_eq!(
        mail_sender_status.config_map_name,
        mail_sender_config_map_name(name)
    );

    let deployment_api = Api::<Deployment>::namespaced(s.client.clone(), "default");
    let deployment = deployment_api
        .get(&mail_sender_status.deployment_name)
        .await
        .unwrap();
    let deployment_spec = deployment.spec.unwrap();
    assert_eq!(deployment_spec.replicas, Some(1));
    let pod_spec = deployment_spec.template.spec.unwrap();
    let container = &pod_spec.containers[0];
    let security = container.security_context.as_ref().unwrap();
    assert_eq!(security.allow_privilege_escalation, Some(false));
    assert_eq!(
        security.capabilities.as_ref().unwrap().drop.as_deref(),
        Some(&["ALL".to_string()][..])
    );

    // Submit the real generated pod spec to restricted Pod Security Admission
    // without changing the shared namespace or starting a second mail sender.
    let namespaces = Api::<Namespace>::all(s.client.clone());
    let namespace = namespaces
        .create(
            &PostParams::default(),
            &Namespace {
                metadata: ObjectMeta {
                    generate_name: Some("mail-sender-restricted-pss-".to_string()),
                    labels: Some(BTreeMap::from([(
                        "pod-security.kubernetes.io/enforce".to_string(),
                        "restricted".to_string(),
                    )])),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .name_any();
    let pods = Api::<Pod>::namespaced(s.client.clone(), &namespace);
    let admission = pods
        .create(
            &PostParams {
                dry_run: true,
                ..Default::default()
            },
            &Pod {
                metadata: ObjectMeta {
                    name: Some("mail-sender".to_string()),
                    ..Default::default()
                },
                spec: Some(pod_spec.clone()),
                ..Default::default()
            },
        )
        .await;
    namespaces
        .delete(&namespace, &DeleteParams::default())
        .await
        .unwrap();
    admission.expect("generated mail sender must pass restricted Pod Security Admission");

    let expected_image = format!(
        "kanidm/tools:{}",
        crate::kanidm::get_dependency_version().unwrap()
    );
    assert_eq!(container.image.as_deref(), Some(expected_image.as_str()));
    assert!(
        container
            .env
            .as_ref()
            .is_none_or(|env| env.iter().all(|var| var.name != "RUST_LOG")),
        "mail sender default RUST_LOG must remain unchanged"
    );

    let secret_api = Api::<Secret>::namespaced(s.client.clone(), "default");
    let config_secret = secret_api
        .get(&mail_sender_status.config_map_name)
        .await
        .unwrap();
    let mail_config = config_secret
        .string_data
        .as_ref()
        .and_then(|data| data.get("mail-sender.toml").cloned())
        .or_else(|| {
            config_secret
                .data
                .as_ref()
                .and_then(|data| data.get("mail-sender.toml"))
                .map(|value| String::from_utf8_lossy(&value.0).to_string())
        })
        .expect("mail sender configuration is stored in a Secret");
    assert!(
        mail_config.contains("schedule = \"*/5 * * * * * *\""),
        "default queue polling must happen every 5 seconds"
    );

    let service_account_name = mail_sender_status.service_account_name;
    let kanidm_sa = s
        .kanidm_client
        .idm_service_account_get(&service_account_name)
        .await
        .unwrap();
    assert!(kanidm_sa.is_some());

    cleanup_mail_sender(&s.client, &kanidm_api, name, &smtp_secret_name).await;
});

e2e_test!(mail_sender_log_level_rollout, {
    let name = "test-mail-sender-log-level";
    let s = setup_kanidm_connection(name).await;
    let kanidm_api = Api::<Kanidm>::namespaced(s.client.clone(), "default");

    let mut kanidm = kanidm_api.get(name).await.unwrap();
    kanidm.spec.mail_sender = Some(MailSenderSpec {
        relay: "smtps://smtp.example.com".to_string(),
        from_address: "kanidm@example.com".to_string(),
        ..Default::default()
    });
    kanidm.metadata.managed_fields = None;
    kanidm_api
        .patch(
            name,
            &PatchParams::apply("e2e-test").force(),
            &Patch::Apply(&kanidm),
        )
        .await
        .unwrap();

    wait_for(kanidm_api.clone(), name, is_kanidm("Available")).await;
    wait_for(kanidm_api.clone(), name, is_mail_sender_ready()).await;

    let deployment_api = Api::<Deployment>::namespaced(s.client.clone(), "default");
    let deployment_name = mail_sender_deployment_name(name);
    let initial = deployment_api.get(&deployment_name).await.unwrap();
    let initial_generation = initial.metadata.generation.unwrap();
    assert_eq!(mail_sender_rust_log(&initial), None);
    let original_token_id = get_mail_sender_status(&kanidm_api.get(name).await.unwrap())
        .unwrap()
        .token_id;

    // A log-only spec change must modify the PodTemplate and roll the Deployment.
    kanidm_api
        .patch(
            name,
            &PatchParams::default(),
            &Patch::Merge(json!({"spec": {"mailSender": {"logLevel": "warn"}}})),
        )
        .await
        .unwrap();

    let updated = poll_until("mail sender warn log level rollout", || {
        let deployment_api = deployment_api.clone();
        let deployment_name = deployment_name.clone();
        async move {
            let deployment = deployment_api.get(&deployment_name).await.ok()?;
            let generation = deployment.metadata.generation?;
            let rolled_out = deployment.status.as_ref().is_some_and(|status| {
                status.observed_generation.unwrap_or(0) >= generation
                    && status.updated_replicas.unwrap_or(0) == 1
                    && status.ready_replicas.unwrap_or(0) == 1
            });
            (generation > initial_generation
                && mail_sender_rust_log(&deployment) == Some("warn")
                && rolled_out)
                .then_some(deployment)
        }
    })
    .await;
    let warn_generation = updated.metadata.generation.unwrap();

    // Removing the override must restore the original container environment.
    kanidm_api
        .patch(
            name,
            &PatchParams::default(),
            &Patch::Merge(json!({"spec": {"mailSender": {"logLevel": null}}})),
        )
        .await
        .unwrap();

    poll_until("mail sender default log level rollout", || {
        let deployment_api = deployment_api.clone();
        let deployment_name = deployment_name.clone();
        async move {
            let deployment = deployment_api.get(&deployment_name).await.ok()?;
            let generation = deployment.metadata.generation?;
            let rolled_out = deployment.status.as_ref().is_some_and(|status| {
                status.observed_generation.unwrap_or(0) >= generation
                    && status.updated_replicas.unwrap_or(0) == 1
                    && status.ready_replicas.unwrap_or(0) == 1
            });
            (generation > warn_generation
                && mail_sender_rust_log(&deployment).is_none()
                && rolled_out)
                .then_some(())
        }
    })
    .await;

    assert_eq!(
        get_mail_sender_status(&kanidm_api.get(name).await.unwrap())
            .unwrap()
            .token_id,
        original_token_id,
        "updating log verbosity must not rotate the mail sender API token"
    );

    cleanup_mail_sender(
        &s.client,
        &kanidm_api,
        name,
        &format!("{name}-smtp-credentials"),
    )
    .await;
});

e2e_test!(mail_sender_without_smtp_auth, {
    let name = "test-mail-sender-without-auth";
    let s = setup_kanidm_connection(name).await;
    let kanidm_api = Api::<Kanidm>::namespaced(s.client.clone(), "default");
    let mut kanidm = kanidm_api.get(name).await.unwrap();
    kanidm.spec.mail_sender = Some(MailSenderSpec {
        relay: "smtp://smtp-relay.example.com:587".to_string(),
        credentials_secret: None,
        from_address: "kanidm@example.com".to_string(),
        security_context: Some(SecurityContext {
            run_as_group: Some(65534),
            ..Default::default()
        }),
        ..Default::default()
    });
    kanidm.metadata.managed_fields = None;
    kanidm_api
        .patch(
            name,
            &PatchParams::apply("e2e-test").force(),
            &Patch::Apply(&kanidm),
        )
        .await
        .unwrap();
    wait_for(kanidm_api.clone(), name, is_kanidm("Available")).await;
    wait_for(kanidm_api.clone(), name, is_mail_sender_ready()).await;

    let status = get_mail_sender_status(&kanidm_api.get(name).await.unwrap()).unwrap();
    assert!(status.ready);
    let deployment = Api::<Deployment>::namespaced(s.client.clone(), "default")
        .get(&status.deployment_name)
        .await
        .unwrap();
    let pod_spec = deployment.spec.unwrap().template.spec.unwrap();
    let security = pod_spec.containers[0].security_context.as_ref().unwrap();
    assert_eq!(security.run_as_group, Some(65534));
    assert_eq!(security.allow_privilege_escalation, Some(false));
    assert_eq!(
        security.capabilities.as_ref().unwrap().drop.as_deref(),
        Some(&["ALL".to_string()][..])
    );
    let secret_api = Api::<Secret>::namespaced(s.client.clone(), "default");
    let config_secret = secret_api.get(&status.config_map_name).await.unwrap();
    let config = config_secret
        .string_data
        .as_ref()
        .and_then(|data| data.get("mail-sender.toml").cloned())
        .or_else(|| {
            config_secret
                .data
                .as_ref()
                .and_then(|data| data.get("mail-sender.toml"))
                .map(|value| String::from_utf8_lossy(&value.0).to_string())
        })
        .expect("mail sender configuration is stored in a Secret");
    assert!(config.contains("mail_relay = \"smtp://smtp-relay.example.com:587\""));
    assert!(!config.contains("mail_username ="));
    assert!(!config.contains("mail_password ="));

    // Exercise a live rollout with the actual tools image and a read-only root.
    // Removing the override must restore defaults without rotating credentials.
    let deployment_api = Api::<Deployment>::namespaced(s.client.clone(), "default");
    let deployment_name = status.deployment_name.clone();
    let mut generation = deployment_api
        .get(&deployment_name)
        .await
        .unwrap()
        .metadata
        .generation
        .unwrap();
    for read_only in [true, false] {
        let security_context = if read_only {
            json!({"readOnlyRootFilesystem": true})
        } else {
            serde_json::Value::Null
        };
        kanidm_api
            .patch(
                name,
                &PatchParams::default(),
                &Patch::Merge(json!({
                    "spec": {"mailSender": {"securityContext": security_context}}
                })),
            )
            .await
            .unwrap();

        generation = poll_until("mail sender security context rollout", || {
            let deployment_api = deployment_api.clone();
            let deployment_name = deployment_name.clone();
            async move {
                let deployment = deployment_api.get(&deployment_name).await.ok()?;
                let current_generation = deployment.metadata.generation?;
                let rolled_out = deployment.status.as_ref().is_some_and(|status| {
                    status.observed_generation.unwrap_or(0) >= current_generation
                        && status.updated_replicas == Some(1)
                        && status.ready_replicas == Some(1)
                        && status.replicas == Some(1)
                });
                let pod = deployment.spec?.template.spec?;
                let security = pod.containers.first()?.security_context.as_ref()?;
                (current_generation > generation
                    && rolled_out
                    && security.read_only_root_filesystem == read_only.then_some(true)
                    && security.run_as_group == read_only.then_some(65534)
                    && security.allow_privilege_escalation == Some(false)
                    && security.capabilities.as_ref()?.drop.as_deref()
                        == Some(&["ALL".to_string()][..]))
                .then_some(current_generation)
            }
        })
        .await;

        poll_until(
            "mail sender ready status after security context rollout",
            || async {
                let kanidm = kanidm_api.get(name).await.ok()?;
                let current = get_mail_sender_status(&kanidm)?;
                (current.ready && current.reason.as_deref() == Some("Ready")).then_some(())
            },
        )
        .await;
        assert_eq!(
            get_mail_sender_status(&kanidm_api.get(name).await.unwrap())
                .unwrap()
                .token_id,
            status.token_id
        );
    }

    // The cleanup helper tolerates the absence of a credentials Secret.
    cleanup_mail_sender(
        &s.client,
        &kanidm_api,
        name,
        &format!("{name}-smtp-credentials"),
    )
    .await;
});

e2e_test!(mail_sender_disable, {
    let name = "test-mail-sender-disable";
    let s = setup_kanidm_connection(name).await;

    let smtp_secret_name = format!("{name}-smtp-credentials");
    create_smtp_secret(&s.client, &smtp_secret_name, "smtp-user", "smtp-password").await;

    let kanidm_api = Api::<Kanidm>::namespaced(s.client.clone(), "default");
    wait_for(kanidm_api.clone(), name, is_kanidm("Available")).await;

    let mut kanidm = kanidm_api.get(name).await.unwrap();
    kanidm.spec.mail_sender = Some(MailSenderSpec {
        relay: "smtps://smtp.example.com".to_string(),
        credentials_secret: Some(kaniop_operator::kanidm::crd::MailSenderCredentialsSecret {
            name: smtp_secret_name.clone(),
            ..Default::default()
        }),
        from_address: "kanidm@example.com".to_string(),
        ..Default::default()
    });
    kanidm.metadata.managed_fields = None;
    kanidm_api
        .patch(
            name,
            &PatchParams::apply("e2e-test").force(),
            &Patch::Apply(&kanidm),
        )
        .await
        .unwrap();

    wait_for(kanidm_api.clone(), name, is_kanidm("Available")).await;
    wait_for(kanidm_api.clone(), name, is_mail_sender_ready()).await;

    let kanidm = kanidm_api.get(name).await.unwrap();
    let mail_sender_status = get_mail_sender_status(&kanidm).unwrap();

    let deployment_api = Api::<Deployment>::namespaced(s.client.clone(), "default");
    let deployment = deployment_api
        .get(&mail_sender_status.deployment_name)
        .await
        .unwrap();
    let deployment_uid = deployment.uid().unwrap();

    let secret_api = Api::<Secret>::namespaced(s.client.clone(), "default");
    let config_secret = secret_api
        .get(&mail_sender_status.config_map_name)
        .await
        .unwrap();
    let config_secret_uid = config_secret.uid().unwrap();

    cleanup_mail_sender(&s.client, &kanidm_api, name, &smtp_secret_name).await;

    wait_for(kanidm_api.clone(), name, is_kanidm("Available")).await;

    wait_for(
        deployment_api.clone(),
        &mail_sender_status.deployment_name,
        conditions::is_deleted(&deployment_uid),
    )
    .await;

    wait_for(
        secret_api.clone(),
        &mail_sender_status.config_map_name,
        conditions::is_deleted(&config_secret_uid),
    )
    .await;
});

e2e_test!(mail_sender_update, {
    let name = "test-mail-sender-update";
    let s = setup_kanidm_connection(name).await;

    let smtp_secret_name = format!("{name}-smtp-credentials");
    create_smtp_secret(&s.client, &smtp_secret_name, "smtp-user", "smtp-password").await;

    let kanidm_api = Api::<Kanidm>::namespaced(s.client.clone(), "default");
    let kanidm_api_clone = kanidm_api.clone();
    let smtp_secret_name_clone = smtp_secret_name.clone();
    let retryable_patch = || async {
        let kanidm = kanidm_api_clone.get(name).await?;
        let mut patch_kanidm = kanidm.clone();
        patch_kanidm.spec.mail_sender = Some(MailSenderSpec {
            relay: "smtps://smtp.example.com".to_string(),
            credentials_secret: Some(kaniop_operator::kanidm::crd::MailSenderCredentialsSecret {
                name: smtp_secret_name_clone.clone(),
                ..Default::default()
            }),
            from_address: "kanidm@example.com".to_string(),
            reply_to_address: Some("admin@example.com".to_string()),
            ..Default::default()
        });
        patch_kanidm.metadata.managed_fields = None;
        kanidm_api_clone
            .patch(
                name,
                &PatchParams::apply("e2e-test").force(),
                &Patch::Apply(&patch_kanidm),
            )
            .await
    };
    retryable_patch
        .retry(ExponentialBuilder::default().with_max_times(5))
        .sleep(tokio::time::sleep)
        .await
        .unwrap();

    wait_for(kanidm_api.clone(), name, is_kanidm("Available")).await;
    wait_for(kanidm_api.clone(), name, is_mail_sender_ready()).await;

    let kanidm = kanidm_api.get(name).await.unwrap();
    let mail_sender_status = get_mail_sender_status(&kanidm).unwrap();

    let secret_api = Api::<Secret>::namespaced(s.client.clone(), "default");
    let config_secret = secret_api
        .get(&mail_sender_status.config_map_name)
        .await
        .unwrap();
    let mail_config = config_secret
        .string_data
        .as_ref()
        .and_then(|d| d.get("mail-sender.toml").cloned())
        .or_else(|| {
            config_secret
                .data
                .as_ref()
                .and_then(|d| d.get("mail-sender.toml"))
                .map(|v| String::from_utf8_lossy(&v.0).to_string())
        })
        .unwrap();
    assert!(mail_config.contains("mail_reply_to_address = \"admin@example.com\""));

    let kanidm_api_clone = kanidm_api.clone();
    let smtp_secret_name_clone = smtp_secret_name.clone();
    let retryable_update = || async {
        let kanidm = kanidm_api_clone.get(name).await?;
        let mut patch_kanidm = kanidm.clone();
        patch_kanidm.spec.mail_sender = Some(MailSenderSpec {
            relay: "smtp://smtp-new.example.com:587".to_string(),
            credentials_secret: Some(kaniop_operator::kanidm::crd::MailSenderCredentialsSecret {
                name: smtp_secret_name_clone.clone(),
                ..Default::default()
            }),
            from_address: "updated@example.com".to_string(),
            queue_poll_interval_seconds: Some(10),
            ..Default::default()
        });
        patch_kanidm.metadata.managed_fields = None;
        kanidm_api_clone
            .patch(
                name,
                &PatchParams::apply("e2e-test").force(),
                &Patch::Apply(&patch_kanidm),
            )
            .await
    };
    retryable_update
        .retry(ExponentialBuilder::default().with_max_times(5))
        .sleep(tokio::time::sleep)
        .await
        .unwrap();

    wait_for(kanidm_api.clone(), name, is_kanidm("Available")).await;
    wait_for(kanidm_api.clone(), name, is_mail_sender_ready()).await;

    let config_secret_name = mail_sender_status.config_map_name.clone();
    let updated_mail_config = poll_until("mail sender config to be updated", || {
        let secret_api = secret_api.clone();
        let config_secret_name = config_secret_name.clone();
        async move {
            let updated_secret = match secret_api.get(&config_secret_name).await {
                Ok(s) => s,
                Err(kube::Error::Api(e)) if e.code == 404 => return None,
                Err(e) => panic!("failed to get config secret: {e}"),
            };
            let config = updated_secret
                .string_data
                .as_ref()
                .and_then(|d| d.get("mail-sender.toml").cloned())
                .or_else(|| {
                    updated_secret
                        .data
                        .as_ref()
                        .and_then(|d| d.get("mail-sender.toml"))
                        .map(|v| String::from_utf8_lossy(&v.0).to_string())
                })
                .unwrap();
            config
                .contains("mail_from_address = \"updated@example.com\"")
                .then_some(config)
        }
    })
    .await;
    assert!(updated_mail_config.contains("mail_relay = \"smtp://smtp-new.example.com:587\""));
    assert!(updated_mail_config.contains("mail_from_address = \"updated@example.com\""));
    assert!(updated_mail_config.contains("mail_reply_to_address = \"updated@example.com\""));
    assert!(updated_mail_config.contains("schedule = \"*/10 * * * * * *\""));

    cleanup_mail_sender(&s.client, &kanidm_api, name, &smtp_secret_name).await;
});

e2e_test!(mail_sender_custom_keys, {
    let name = "test-mail-sender-custom-keys";
    let s = setup_kanidm_connection(name).await;

    let smtp_secret_name = format!("{name}-smtp-credentials");
    create_smtp_secret_with_keys(
        &s.client,
        &smtp_secret_name,
        "smtp-user",
        "custom-user",
        "smtp-pass",
        "custom-password",
    )
    .await;

    let kanidm_api = Api::<Kanidm>::namespaced(s.client.clone(), "default");
    let mut kanidm = kanidm_api.get(name).await.unwrap();
    kanidm.spec.mail_sender = Some(MailSenderSpec {
        relay: "smtps://smtp.example.com".to_string(),
        credentials_secret: Some(kaniop_operator::kanidm::crd::MailSenderCredentialsSecret {
            name: smtp_secret_name.clone(),
            username_key: "smtp-user".to_string(),
            password_key: "smtp-pass".to_string(),
        }),
        from_address: "kanidm@example.com".to_string(),
        ..Default::default()
    });
    kanidm.metadata.managed_fields = None;
    kanidm_api
        .patch(
            name,
            &PatchParams::apply("e2e-test").force(),
            &Patch::Apply(&kanidm),
        )
        .await
        .unwrap();

    wait_for(kanidm_api.clone(), name, is_kanidm("Available")).await;
    wait_for(kanidm_api.clone(), name, is_mail_sender_ready()).await;

    let kanidm = kanidm_api.get(name).await.unwrap();
    let mail_sender_status = get_mail_sender_status(&kanidm).unwrap();

    let secret_api = Api::<Secret>::namespaced(s.client.clone(), "default");
    let config_secret = secret_api
        .get(&mail_sender_status.config_map_name)
        .await
        .unwrap();
    let mail_config = config_secret
        .string_data
        .as_ref()
        .and_then(|d| d.get("mail-sender.toml").cloned())
        .or_else(|| {
            config_secret
                .data
                .as_ref()
                .and_then(|d| d.get("mail-sender.toml"))
                .map(|v| String::from_utf8_lossy(&v.0).to_string())
        })
        .unwrap();
    assert!(mail_config.contains("mail_username = \"custom-user\""));
    assert!(mail_config.contains("mail_password = \"custom-password\""));

    cleanup_mail_sender(&s.client, &kanidm_api, name, &smtp_secret_name).await;
});

e2e_test!(mail_sender_custom_image, {
    let name = "test-mail-sender-custom-image";
    let s = setup_kanidm_connection(name).await;

    let smtp_secret_name = format!("{name}-smtp-credentials");
    create_smtp_secret(&s.client, &smtp_secret_name, "smtp-user", "smtp-password").await;

    // The fully qualified Docker Hub reference differs from the derived
    // kanidm/tools:<tag> value, proving the override is not ignored.
    let custom_image = format!(
        "docker.io/kanidm/tools:{}",
        crate::kanidm::get_dependency_version().unwrap()
    );
    let kanidm_api = Api::<Kanidm>::namespaced(s.client.clone(), "default");
    let mut kanidm = kanidm_api.get(name).await.unwrap();
    kanidm.spec.mail_sender = Some(MailSenderSpec {
        relay: "smtps://smtp.example.com".to_string(),
        credentials_secret: Some(kaniop_operator::kanidm::crd::MailSenderCredentialsSecret {
            name: smtp_secret_name.clone(),
            ..Default::default()
        }),
        from_address: "kanidm@example.com".to_string(),
        image: Some(custom_image.clone()),
        ..Default::default()
    });
    kanidm.metadata.managed_fields = None;
    kanidm_api
        .patch(
            name,
            &PatchParams::apply("e2e-test").force(),
            &Patch::Apply(&kanidm),
        )
        .await
        .unwrap();

    wait_for(kanidm_api.clone(), name, is_kanidm("Available")).await;
    wait_for(kanidm_api.clone(), name, is_mail_sender_ready()).await;

    let kanidm = kanidm_api.get(name).await.unwrap();
    let mail_sender_status = get_mail_sender_status(&kanidm).unwrap();

    let deployment_api = Api::<Deployment>::namespaced(s.client.clone(), "default");
    let deployment = deployment_api
        .get(&mail_sender_status.deployment_name)
        .await
        .unwrap();
    let deployment_spec = deployment.spec.unwrap();
    let pod_spec = deployment_spec.template.spec.unwrap();
    let container = pod_spec.containers.first().unwrap();
    assert_eq!(container.image.as_deref().unwrap(), custom_image);

    cleanup_mail_sender(&s.client, &kanidm_api, name, &smtp_secret_name).await;
});

e2e_test!(mail_sender_idempotent_reconcile, {
    let name = "test-mail-sender-idempotent";
    let s = setup_kanidm_connection(name).await;

    let smtp_secret_name = format!("{name}-smtp-credentials");
    create_smtp_secret(&s.client, &smtp_secret_name, "smtp-user", "smtp-password").await;

    let kanidm_api = Api::<Kanidm>::namespaced(s.client.clone(), "default");
    let kanidm_api_clone = kanidm_api.clone();
    let smtp_secret_name_clone = smtp_secret_name.clone();
    let retryable_initial_patch = || async {
        let kanidm = kanidm_api_clone.get(name).await?;
        let mut patch_kanidm = kanidm.clone();
        patch_kanidm.spec.mail_sender = Some(MailSenderSpec {
            relay: "smtps://smtp.example.com".to_string(),
            credentials_secret: Some(kaniop_operator::kanidm::crd::MailSenderCredentialsSecret {
                name: smtp_secret_name_clone.clone(),
                ..Default::default()
            }),
            from_address: "kanidm@example.com".to_string(),
            ..Default::default()
        });
        patch_kanidm.metadata.managed_fields = None;
        kanidm_api_clone
            .patch(
                name,
                &PatchParams::apply("e2e-test").force(),
                &Patch::Apply(&patch_kanidm),
            )
            .await
    };
    retryable_initial_patch
        .retry(ExponentialBuilder::default().with_max_times(5))
        .sleep(tokio::time::sleep)
        .await
        .unwrap();

    wait_for(kanidm_api.clone(), name, is_kanidm("Available")).await;
    wait_for(kanidm_api.clone(), name, is_mail_sender_ready()).await;

    let kanidm = kanidm_api.get(name).await.unwrap();
    let mail_sender_status = get_mail_sender_status(&kanidm).unwrap();
    let original_token_id = mail_sender_status.token_id.clone();
    let service_account_name = mail_sender_status.service_account_name.clone();

    assert!(original_token_id.is_some());

    let kanidm_sa = s
        .kanidm_client
        .idm_service_account_get(&service_account_name)
        .await
        .unwrap();
    assert!(kanidm_sa.is_some());

    let kanidm_api_clone2 = kanidm_api.clone();
    let smtp_secret_name_clone2 = smtp_secret_name.clone();
    let retryable_patch = || async {
        let kanidm = kanidm_api_clone2.get(name).await?;
        let mut patch_kanidm = kanidm.clone();
        patch_kanidm.spec.mail_sender = Some(MailSenderSpec {
            relay: "smtps://smtp.example.com".to_string(),
            credentials_secret: Some(kaniop_operator::kanidm::crd::MailSenderCredentialsSecret {
                name: smtp_secret_name_clone2.clone(),
                ..Default::default()
            }),
            from_address: "kanidm@example.com".to_string(),
            queue_poll_interval_seconds: Some(30),
            ..Default::default()
        });
        patch_kanidm.metadata.managed_fields = None;
        kanidm_api_clone2
            .patch(
                name,
                &PatchParams::apply("e2e-test").force(),
                &Patch::Apply(&patch_kanidm),
            )
            .await
    };
    retryable_patch
        .retry(ExponentialBuilder::default().with_max_times(5))
        .sleep(tokio::time::sleep)
        .await
        .unwrap();

    wait_for(kanidm_api.clone(), name, is_kanidm("Available")).await;
    wait_for(kanidm_api.clone(), name, is_mail_sender_ready()).await;

    let kanidm = kanidm_api.get(name).await.unwrap();
    let mail_sender_status = get_mail_sender_status(&kanidm).unwrap();
    let updated_token_id = mail_sender_status.token_id.clone();

    assert_eq!(original_token_id, updated_token_id);

    let kanidm_sa = s
        .kanidm_client
        .idm_service_account_get(&service_account_name)
        .await
        .unwrap();
    assert!(kanidm_sa.is_some());

    cleanup_mail_sender(&s.client, &kanidm_api, name, &smtp_secret_name).await;
});

e2e_test!(mail_sender_config_secret_stable_across_reconciles, {
    let name = "test-mail-sender-secret-stable";
    let s = setup_kanidm_connection(name).await;

    let smtp_secret_name = format!("{name}-smtp-credentials");
    create_smtp_secret(&s.client, &smtp_secret_name, "smtp-user", "smtp-password").await;

    let kanidm_api = Api::<Kanidm>::namespaced(s.client.clone(), "default");
    let kanidm_api_clone = kanidm_api.clone();
    let smtp_secret_name_clone = smtp_secret_name.clone();
    let retryable_initial_patch = || async {
        let kanidm = kanidm_api_clone.get(name).await?;
        let mut patch_kanidm = kanidm.clone();
        patch_kanidm.spec.mail_sender = Some(MailSenderSpec {
            relay: "smtps://smtp.example.com".to_string(),
            credentials_secret: Some(kaniop_operator::kanidm::crd::MailSenderCredentialsSecret {
                name: smtp_secret_name_clone.clone(),
                ..Default::default()
            }),
            from_address: "kanidm@example.com".to_string(),
            ..Default::default()
        });
        patch_kanidm.metadata.managed_fields = None;
        kanidm_api_clone
            .patch(
                name,
                &PatchParams::apply("e2e-test").force(),
                &Patch::Apply(&patch_kanidm),
            )
            .await
    };
    retryable_initial_patch
        .retry(ExponentialBuilder::default().with_max_times(5))
        .sleep(tokio::time::sleep)
        .await
        .unwrap();

    wait_for(kanidm_api.clone(), name, is_kanidm("Available")).await;
    wait_for(kanidm_api.clone(), name, is_mail_sender_ready()).await;

    let kanidm = kanidm_api.get(name).await.unwrap();
    let mail_sender_status = get_mail_sender_status(&kanidm).unwrap();
    let original_token_id = mail_sender_status.token_id.clone();
    assert!(original_token_id.is_some());

    let secret_api = Api::<Secret>::namespaced(s.client.clone(), "default");
    let config_secret = secret_api
        .get(&mail_sender_status.config_map_name)
        .await
        .unwrap();
    let original_uid = config_secret.uid().unwrap();

    let kanidm_api_clone2 = kanidm_api.clone();
    let retryable_force_reconcile = || async {
        kanidm_api_clone2
            .patch(
                name,
                &PatchParams::default(),
                &Patch::Merge(&json!({"metadata": {"annotations": {"kanidm/force-update": Timestamp::now().to_string()}}})),
            )
            .await
    };
    retryable_force_reconcile
        .retry(ExponentialBuilder::default().with_max_times(5))
        .sleep(tokio::time::sleep)
        .await
        .unwrap();

    let observation_window = std::time::Duration::from_secs(
        std::env::var("E2E_MAIL_SENDER_OBSERVATION_SECONDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(15),
    );
    let poll_interval = std::time::Duration::from_secs(2);
    let start = std::time::Instant::now();
    while start.elapsed() < observation_window {
        tokio::time::sleep(poll_interval).await;

        match secret_api.get(&mail_sender_status.config_map_name).await {
            Ok(config_secret) => {
                assert_eq!(
                    config_secret.uid().unwrap(),
                    original_uid,
                    "config secret UID changed (deleted/recreated by GC)"
                );
            }
            Err(kube::Error::Api(e)) if e.code == 404 => {
                panic!(
                    "config secret {} was deleted (404) - bug #1024 reproduced",
                    mail_sender_status.config_map_name
                );
            }
            Err(e) => panic!("failed to get config secret: {e}"),
        }

        let kanidm = kanidm_api.get(name).await.unwrap();
        let mail_sender_status = get_mail_sender_status(&kanidm).unwrap();
        assert_eq!(
            mail_sender_status.token_id, original_token_id,
            "token_id changed (token rotated)"
        );
    }

    cleanup_mail_sender(&s.client, &kanidm_api, name, &smtp_secret_name).await;
});
