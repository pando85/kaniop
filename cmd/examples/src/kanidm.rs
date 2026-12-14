use std::collections::{BTreeMap, BTreeSet};

use gateway_api::apis::standard::httproutes::{HttpRouteRules, HttpRouteRulesBackendRefs};
use k8s_openapi::{
    api::{
        apps::v1::StatefulSetPersistentVolumeClaimRetentionPolicy,
        core::v1::{
            Affinity, Container, EnvVar, PersistentVolumeClaimSpec, PodAffinityTerm,
            PodAntiAffinity, PodSecurityContext, ResourceRequirements, SecretKeySelector,
            SecurityContext, Toleration, TopologySpreadConstraint, VolumeResourceRequirements,
        },
    },
    apimachinery::pkg::{api::resource::Quantity, apis::meta::v1::LabelSelector},
};
use kaniop_operator::kanidm::{
    crd::{
        CaBundleRef, DomainAppearanceImageSpec, DomainAppearanceSpec, ExternalReplicationNode,
        IpFamily, Kanidm, KanidmBackendTLSPolicy, KanidmBackendTLSPolicyValidation, KanidmGateway,
        KanidmGatewayParentRef, KanidmIngress, KanidmLogLevel, KanidmRegionIngress,
        KanidmReplicaGroupServices, KanidmServerRole, KanidmService, KanidmSpec, KanidmStorage,
        MailSenderCredentialsSecret, MailSenderLogLevel, MailSenderSpec,
        PersistentVolumeClaimTemplate, ReplicaGroup, ReplicationType,
    },
    reconcile::{CLUSTER_LABEL, statefulset::REPLICA_GROUP_LABEL},
};

use kube::api::ObjectMeta;

pub fn example() -> Kanidm {
    let name = "my-idm";
    let replica_group_name = "default";
    Kanidm {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some("default".to_string()),
            ..Default::default()
        },
        spec: KanidmSpec {
            domain: format!("{name}.localhost"),
            origin: Some(format!("https://{name}.localhost")),
            replica_groups: vec![ReplicaGroup {
                name: replica_group_name.to_string(),
                replicas: 1,
                role: KanidmServerRole::WriteReplica,
                primary_node: true,
                services: Some(KanidmReplicaGroupServices {
                    annotations_template: Some(BTreeMap::from([
                        (
                            "external-dns.alpha.kubernetes.io/enabled".to_string(),
                            "true".to_string(),
                        ),
                        (
                            "external-dns.alpha.kubernetes.io/hostname".to_string(),
                            "{pod_name}.nz.{domain}".to_string(),
                        ),
                        (
                            "lbipam.cilium.io/ips".to_string(),
                            "10.200.20.{replica_index}".to_string(),
                        ),
                    ])),
                    replication_hostname_template: Some("{pod_name}.nz.{domain}".to_string()),
                    additional_labels: Some(BTreeMap::from([(
                        "io.kubernetes.service.loadbalancer.ipam".to_string(),
                        "internal-pool".to_string(),
                    )])),
                }),
                stateful_set_annotations: Some(BTreeMap::from([(
                    "reloader.stakater.com/auto".to_string(),
                    "true".to_string(),
                )])),
                pod_annotations: Some(BTreeMap::from([
                    (
                        "backup.velero.io/backup-volumes".to_string(),
                        "kanidm-data,kanidm-config".to_string(),
                    ),
                    (
                        "example.com/replica-group".to_string(),
                        "default".to_string(),
                    ),
                ])),
                pod_labels: Some(BTreeMap::from([(
                    "example.com/replica-group".to_string(),
                    "default".to_string(),
                )])),
                stateful_set_labels: Some(BTreeMap::from([(
                    "example.com/workload".to_string(),
                    "identity".to_string(),
                )])),
                resources: Some(ResourceRequirements {
                    requests: Some(BTreeMap::from([
                        ("cpu".to_string(), Quantity("100m".to_string())),
                        ("memory".to_string(), Quantity("64Mi".to_string())),
                    ])),
                    limits: Some(BTreeMap::from([
                        ("cpu".to_string(), Quantity("1".to_string())),
                        ("memory".to_string(), Quantity("128Mi".to_string())),
                    ])),
                    ..Default::default()
                }),
                priority_class_name: Some("platform-critical".to_string()),
                node_selector: Some(BTreeMap::from([(
                    "kubernetes.io/arch".to_string(),
                    "arm64".to_string(),
                )])),
                affinity: Some(Affinity {
                    node_affinity: Some(Default::default()),
                    pod_affinity: Some(Default::default()),
                    pod_anti_affinity: Some(PodAntiAffinity {
                        preferred_during_scheduling_ignored_during_execution: Default::default(),
                        required_during_scheduling_ignored_during_execution: Some(vec![
                            PodAffinityTerm {
                                label_selector: Some(LabelSelector {
                                    match_labels: Some(BTreeMap::from([
                                        (CLUSTER_LABEL.to_string(), name.to_string()),
                                        (
                                            REPLICA_GROUP_LABEL.to_string(),
                                            replica_group_name.to_string(),
                                        ),
                                    ])),
                                    ..Default::default()
                                }),
                                topology_key: "kubernetes.io/hostname".to_string(),
                                ..Default::default()
                            },
                        ]),
                    }),
                }),
                tolerations: Some(vec![Toleration {
                    key: Some("dedicated".to_string()),
                    operator: Some("Equal".to_string()),
                    value: Some("kanidm".to_string()),
                    effect: Some("NoSchedule".to_string()),
                    ..Default::default()
                }]),
                topology_spread_constraints: Some(vec![TopologySpreadConstraint {
                    max_skew: 1,
                    topology_key: "kubernetes.io/hostname".to_string(),
                    when_unsatisfiable: "DoNotSchedule".to_string(),
                    label_selector: Some(LabelSelector {
                        match_labels: Some(BTreeMap::from([
                            (CLUSTER_LABEL.to_string(), name.to_string()),
                            (
                                REPLICA_GROUP_LABEL.to_string(),
                                replica_group_name.to_string(),
                            ),
                        ])),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                // The replica group's storage fully overrides `spec.storage` for this group.
                storage: Some(KanidmStorage {
                    empty_dir: None,
                    ephemeral: None,
                    volume_claim_template: Some(PersistentVolumeClaimTemplate {
                        metadata: Some(Default::default()),
                        spec: Some(PersistentVolumeClaimSpec {
                            access_modes: Some(vec!["ReadWriteOnce".to_string()]),
                            storage_class_name: Some("fast".to_string()),
                            resources: Some(VolumeResourceRequirements {
                                requests: Some(BTreeMap::from([(
                                    "storage".to_string(),
                                    Quantity("200Mi".to_string()),
                                )])),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                    }),
                }),
            }],
            external_replication_nodes: vec![ExternalReplicationNode {
                name: "my-idm-external".to_string(),
                hostname: "my-idm-external.localhost".to_string(),
                port: 8444,
                certificate: SecretKeySelector {
                    name: "my-idm-external-certificate".to_string(),
                    key: "tls.der.b64url".to_string(),
                    optional: Some(false),
                },
                _type: ReplicationType::MutualPull,
                automatic_refresh: true,
            }],
            image: "kanidm/server:latest".to_string(),
            disable_upgrade_checks: false,
            log_level: KanidmLogLevel::Info,
            port_name: "https".to_string(),
            image_pull_policy: Some("Always".to_string()),
            env: Some(vec![
                EnvVar {
                    name: "KANIDM_DB_ARC_SIZE".to_string(),
                    value: Some("2048".to_string()),
                    ..Default::default()
                },
                EnvVar {
                    name: "KANIDM_TRUST_X_FORWARDED_FOR".to_string(),
                    value: Some("true".to_string()),
                    ..Default::default()
                },
            ]),
            oauth2_client_namespace_selector: Some(Default::default()),
            group_namespace_selector: Some(Default::default()),
            person_namespace_selector: Some(Default::default()),
            service_account_namespace_selector: Some(Default::default()),
            radius_server_namespace_selector: Some(Default::default()),
            storage: Some(KanidmStorage {
                empty_dir: None,
                ephemeral: None,
                volume_claim_template: Some(PersistentVolumeClaimTemplate {
                    // metadata is now optional!
                    metadata: Some(Default::default()),
                    spec: Some(PersistentVolumeClaimSpec {
                        access_modes: Some(vec!["ReadWriteOnce".to_string()]),
                        resources: Some(VolumeResourceRequirements {
                            requests: Some(BTreeMap::from([(
                                "storage".to_string(),
                                Quantity("100Mi".to_string()),
                            )])),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                }),
            }),
            ldap_port_name: Some("ldaps".to_string()),
            tls_secret_name: Some("my-idm-tls".to_string()),
            service: Some(KanidmService {
                annotations: Some(BTreeMap::from([(
                    "service.beta.kubernetes.io/aws-load-balancer-backend-protocol".to_string(),
                    "tcp".to_string(),
                )])),
                type_: Some("ClusterIP".to_string()),
                additional_labels: Some(BTreeMap::from([(
                    "io.kubernetes.service.loadbalancer.ipam".to_string(),
                    "internal-pool".to_string(),
                )])),
            }),
            ingress: Some(KanidmIngress {
                annotations: Some(BTreeMap::from([(
                    "nginx.ingress.kubernetes.io/backend-protocol".to_string(),
                    "HTTPS".to_string(),
                )])),
                ingress_class_name: Some("nginx".to_string()),
                tls_secret_name: Some("my-idm-tls".to_string()),
                extra_tls_hosts: Some(BTreeSet::from(["ldaps.{name}.localhost".to_string()])),
            }),
            region_ingress: Some(KanidmRegionIngress {
                region: "nz".to_string(),
                annotations: Some(BTreeMap::from([(
                    "nginx.ingress.kubernetes.io/backend-protocol".to_string(),
                    "HTTPS".to_string(),
                )])),
                ingress_class_name: Some("nginx".to_string()),
                tls_secret_name: Some("my-idm-nz-tls".to_string()),
            }),
            gateway: Some(KanidmGateway {
                parent_refs: vec![KanidmGatewayParentRef {
                    group: Some("gateway.networking.k8s.io".to_string()),
                    kind: Some("Gateway".to_string()),
                    name: "public".to_string(),
                    namespace: Some("gateway-system".to_string()),
                    section_name: Some("https".to_string()),
                    port: Some(443),
                }],
                hostnames: Some(vec![format!("{name}.localhost")]),
                annotations: Some(BTreeMap::new()),
                rules: Some(vec![HttpRouteRules {
                    backend_refs: Some(vec![HttpRouteRulesBackendRefs {
                        group: Some("".to_string()),
                        kind: Some("Service".to_string()),
                        name: name.to_string(),
                        namespace: None,
                        port: Some(8443),
                        weight: Some(1),
                        filters: None,
                    }]),
                    ..HttpRouteRules::default()
                }]),
                backend_tls_policy: Some(KanidmBackendTLSPolicy {
                    annotations: Some(BTreeMap::new()),
                    validation: KanidmBackendTLSPolicyValidation {
                        hostname: Some(format!("{name}.localhost")),
                        well_known_ca_certificates: Some("System".to_string()),
                        ca_certificate_refs: None,
                    },
                }),
            }),
            security_context: Some(PodSecurityContext {
                run_as_non_root: Some(true),
                run_as_user: Some(389),
                run_as_group: Some(389),
                fs_group: Some(389),
                fs_group_change_policy: Some("OnRootMismatch".to_string()),
                seccomp_profile: Some(k8s_openapi::api::core::v1::SeccompProfile {
                    type_: "RuntimeDefault".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            volumes: Some(vec![]),
            volume_mounts: Some(vec![]),
            persistent_volume_claim_retention_policy: Some(
                StatefulSetPersistentVolumeClaimRetentionPolicy {
                    ..Default::default()
                },
            ),
            dns_config: Some(Default::default()),
            dns_policy: Some(Default::default()),
            containers: Some(vec![Container {
                name: "kanidm".to_string(),
                security_context: Some(SecurityContext {
                    allow_privilege_escalation: Some(false),
                    capabilities: Some(k8s_openapi::api::core::v1::Capabilities {
                        drop: Some(vec!["ALL".to_string()]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            init_containers: Some(vec![Container {
                name: "kanidm-generate-replication-config".to_string(),
                security_context: Some(SecurityContext {
                    allow_privilege_escalation: Some(false),
                    capabilities: Some(k8s_openapi::api::core::v1::Capabilities {
                        drop: Some(vec!["ALL".to_string()]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            min_ready_seconds: Some(0),
            host_aliases: Some(vec![]),
            pod_annotations: Some(BTreeMap::from([
                (
                    "backup.velero.io/backup-volumes".to_string(),
                    "kanidm-data".to_string(),
                ),
                ("example.com/global".to_string(), "global-value".to_string()),
            ])),
            pod_labels: Some(BTreeMap::from([(
                "example.com/network-policy".to_string(),
                "identity".to_string(),
            )])),
            stateful_set_labels: Some(BTreeMap::from([(
                "example.com/team".to_string(),
                "platform".to_string(),
            )])),
            host_network: Some(false),
            ip_family: IpFamily::default(),
            runtime_class_name: Some("gvisor".to_string()),
            priority_class_name: Some("platform-high".to_string()),
            automount_service_account_token: Some(false),
            enable_service_links: false,
            host_users: Some(false),
            domain_appearance: Some(DomainAppearanceSpec {
                display_name: Some("My Company Identity Portal".to_string()),
                image: Some(DomainAppearanceImageSpec {
                    url: "https://example.com/logo.png".to_string(),
                }),
            }),
            mail_sender: Some(MailSenderSpec {
                relay: "smtps://smtp.example.com".to_string(),
                credentials_secret: Some(MailSenderCredentialsSecret {
                    name: "smtp-credentials".to_string(),
                    username_key: "username".to_string(),
                    password_key: "password".to_string(),
                }),
                ca_bundle_ref: Some(CaBundleRef {
                    name: "private-pki".to_string(),
                    key: "ca.crt".to_string(),
                }),
                smtp_ca_bundle_ref: Some(CaBundleRef {
                    name: "smtp-private-pki".to_string(),
                    key: "ca.crt".to_string(),
                }),
                from_address: "kanidm@example.com".to_string(),
                reply_to_address: Some("admin@example.com".to_string()),
                log_level: Some(MailSenderLogLevel::Warn),
                queue_poll_interval_seconds: Some(5),
                connect_timeout_seconds: Some(15),
                image: Some("kanidm/tools:latest".to_string()),
                security_context: Some(SecurityContext {
                    read_only_root_filesystem: Some(true),
                    ..Default::default()
                }),
                resources: Some(ResourceRequirements {
                    requests: Some(BTreeMap::from([
                        ("cpu".to_string(), Quantity("10m".to_string())),
                        ("memory".to_string(), Quantity("16Mi".to_string())),
                    ])),
                    limits: Some(BTreeMap::from([
                        ("cpu".to_string(), Quantity("100m".to_string())),
                        ("memory".to_string(), Quantity("64Mi".to_string())),
                    ])),
                    ..Default::default()
                }),
                node_selector: Some(BTreeMap::from([(
                    "kubernetes.io/arch".to_string(),
                    "arm64".to_string(),
                )])),
                affinity: None,
                tolerations: Some(vec![Toleration {
                    key: Some("dedicated".to_string()),
                    operator: Some("Equal".to_string()),
                    value: Some("kanidm".to_string()),
                    effect: Some("NoSchedule".to_string()),
                    ..Default::default()
                }]),
            }),
        },
        status: Default::default(),
    }
}
