use crate::crd::{
    KanidmGroup, KanidmGroupAccountPolicyAttributes, KanidmGroupPosixAttributes, KanidmGroupStatus,
};

use kaniop_k8s_util::error::{Error, Result};
use kaniop_k8s_util::resources::last_transition_time;
use kaniop_k8s_util::types::{compare_mail, compare_names, get_first_cloned};
use kaniop_operator::controller::kanidm::{KanidmResource, is_resource_watched};
use kaniop_operator::controller::{
    context::{Context, IdmClientContext},
    idm_reconcile_interval,
};
use kaniop_operator::metrics::{
    KANIDM_OP_ACCOUNT_POLICY, KANIDM_OP_CREATE, KANIDM_OP_DELETE, KANIDM_OP_GET,
    KANIDM_OP_PURGE_ATTR, KANIDM_OP_SET_MAIL, KANIDM_OP_SET_MEMBERS, KANIDM_OP_UNIX_EXTEND,
    KANIDM_OP_UPDATE, KANIDM_OUTCOME_CHANGED, KANIDM_OUTCOME_ERROR, KANIDM_OUTCOME_UNCHANGED,
    KANIDM_RESOURCE_GROUP, record_kanidm_sdk_call,
};
use kaniop_operator::telemetry;

use std::sync::Arc;
use std::time::Duration;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kanidm_client::{ClientError, KanidmClient};
use kanidm_proto::constants::{
    ATTR_ALLOW_PRIMARY_CRED_FALLBACK, ATTR_CREDENTIAL_TYPE_MINIMUM, ATTR_DESCRIPTION,
    ATTR_ENTRY_MANAGED_BY, ATTR_MAIL, ATTR_MEMBER,
};
use kanidm_proto::v1::Entry;
use kube::api::{Api, Patch, PatchParams};
use kube::runtime::controller::Action;
use kube::runtime::events::{Event, EventType};
use kube::runtime::finalizer::{Error as FinalizerError, Event as Finalizer, finalizer};
use kube::{Resource, ResourceExt};
use tracing::{Span, debug, field, info, instrument, trace, warn};

pub static GROUP_OPERATOR_NAME: &str = "kanidmgroups.kaniop.rs";
pub static GROUP_FINALIZER: &str = "kanidmgroups.kaniop.rs/finalizer";

const TYPE_EXISTS: &str = "Exists";
const TYPE_DESCRIPTION_UPDATED: &str = "DescriptionUpdated";
const TYPE_MAIL_UPDATED: &str = "MailUpdated";
const TYPE_MANAGED_UPDATED: &str = "ManagedUpdated";
const TYPE_MEMBERS_UPDATED: &str = "MembersUpdated";
const TYPE_POSIX_INITIALIZED: &str = "PosixInitialized";
const TYPE_POSIX_UPDATED: &str = "PosixUpdated";
const TYPE_ACCOUNT_POLICY_ENABLED: &str = "AccountPolicyEnabled";
const TYPE_ACCOUNT_POLICY_UPDATED: &str = "AccountPolicyUpdated";
const REASON_ATTRIBUTE_MATCH: &str = "AttributeMatch";
const REASON_ATTRIBUTE_NOT_MATCH: &str = "AttributeNotMatch";
const REASON_ATTRIBUTES_MATCH: &str = "AttributesMatch";
const REASON_ATTRIBUTES_NOT_MATCH: &str = "AttributesNotMatch";
const CONDITION_TRUE: &str = "True";
const CONDITION_FALSE: &str = "False";

pub async fn watched_resource(group: &KanidmGroup, ctx: Arc<Context<KanidmGroup>>) -> bool {
    let kanidm = if let Some(k) = ctx.get_kanidm(group) {
        k
    } else {
        trace!("no kanidm found");
        return false;
    };

    is_resource_watched(group, &kanidm, &ctx.namespace_store, &ctx.client).await
}

#[instrument(skip(ctx, group))]
pub async fn reconcile_group(
    group: Arc<KanidmGroup>,
    ctx: Arc<Context<KanidmGroup>>,
) -> Result<(Action, bool)> {
    let trace_id = telemetry::get_trace_id();
    Span::current().record("trace_id", field::display(&trace_id));
    let _timer = ctx.metrics.reconcile_count_and_measure(&trace_id);
    if !ctx.kanidm_write_allowed(&group) {
        debug!("Kanidm restore in progress, pausing identity writes");
        return Ok((Action::requeue(Duration::from_secs(5)), false));
    }
    let kanidm_client = ctx.get_idm_client(&group).await?;

    if !watched_resource(&group, ctx.clone()).await {
        debug!("resource not watched, skipping reconcile");
        ctx.recorder
        .publish(
            &Event {
                type_: EventType::Warning,
                reason: "ResourceNotWatched".to_string(),
                note: Some("configure `groupNamespaceSelector` on Kanidm resource to watch this namespace".to_string()),
                action: "Reconcile".to_string(),
                secondary: None,
            },
            &group.object_ref(&()),
        )
        .await
        .map_err(|e| {
            warn!(error = %e, "failed to publish ResourceNotWatched event");
            Error::kube_error("publish", "event", group.get_namespace(), group.name_any(), e)
        })?;
        return Ok((Action::requeue(idm_reconcile_interval()), false));
    }

    info!("reconciling group");

    // safe unwrap: group is namespaced scoped
    let namespace = group.get_namespace();
    let status = group
        .update_status(kanidm_client.clone(), ctx.clone())
        .await
        .map_err(|e| {
            debug!(error = %e, "failed to reconcile status");
            ctx.metrics.status_update_errors_inc();
            e
        })?;
    let groups_api: Api<KanidmGroup> = Api::namespaced(ctx.client.clone(), &namespace);
    let outcome = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let outcome_clone = outcome.clone();
    let action = finalizer(&groups_api, GROUP_FINALIZER, group, move |event| {
        let outcome = outcome_clone.clone();
        let ctx = ctx.clone();
        let status = status.clone();
        let kanidm_client = kanidm_client.clone();
        async move {
            match event {
                Finalizer::Apply(g) => {
                    let (action, changed) = g.reconcile(kanidm_client, status, ctx).await?;
                    outcome.store(changed, std::sync::atomic::Ordering::Relaxed);
                    Ok(action)
                }
                Finalizer::Cleanup(g) => {
                    let (action, changed) = g.cleanup(kanidm_client, status, ctx).await?;
                    outcome.store(changed, std::sync::atomic::Ordering::Relaxed);
                    Ok(action)
                }
            }
        }
    })
    .await
    .or_else(|e| match e {
        FinalizerError::RemoveFinalizer(kube::Error::Api(ae)) if ae.code == 404 => {
            debug!("resource already removed during finalizer cleanup");
            Ok(Action::requeue(idm_reconcile_interval()))
        }
        _ => Err(Error::FinalizerError(
            "failed on group finalizer".to_string(),
            Box::new(e),
        )),
    })?;
    let changed = outcome.load(std::sync::atomic::Ordering::Relaxed);
    Ok((action, changed))
}

impl KanidmGroup {
    #[inline]
    fn get_namespace(&self) -> String {
        // safe unwrap: group is namespaced scoped
        self.namespace().unwrap()
    }

    #[inline]
    async fn reconcile(
        &self,
        kanidm_client: Arc<KanidmClient>,
        status: KanidmGroupStatus,
        ctx: Arc<Context<KanidmGroup>>,
    ) -> Result<(Action, bool)> {
        match self
            .internal_reconcile(kanidm_client, status, ctx.clone())
            .await
        {
            Ok(result) => Ok(result),
            Err(e) => match e {
                Error::KanidmClientError(_, _) => {
                    ctx.recorder
                        .publish(
                            &Event {
                                type_: EventType::Warning,
                                reason: "KanidmError".to_string(),
                                note: Some(format!("{e:?}")),
                                action: "KanidmRequest".to_string(),
                                secondary: None,
                            },
                            &self.object_ref(&()),
                        )
                        .await
                        .map_err(|e| {
                            warn!(error = %e, "failed to publish KanidmError event");
                            Error::kube_error(
                                "publish",
                                "event",
                                self.get_namespace(),
                                self.name_any(),
                                e,
                            )
                        })?;
                    Err(e)
                }
                _ => Err(e),
            },
        }
    }

    #[inline]
    async fn internal_reconcile(
        &self,
        kanidm_client: Arc<KanidmClient>,
        status: KanidmGroupStatus,
        ctx: Arc<Context<KanidmGroup>>,
    ) -> Result<(Action, bool)> {
        let name = &self.kanidm_entity_name();
        let metrics = &ctx.metrics;
        let mut require_status_update = false;
        let mut changed = false;
        if is_group_false(TYPE_EXISTS, status.clone()) {
            // A stale management replica must not create another identity while
            // any other local replica still has an entry with this name.
            if !ctx
                .verify_other_local_replicas(self, &kanidm_client, |client| async move {
                    Ok(client.idm_group_get(name).await?.is_none())
                })
                .await?
            {
                debug!("identity creation pending replica agreement");
                return Ok((Action::requeue(Duration::from_secs(5)), false));
            }
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_CREATE,
                KANIDM_OUTCOME_CHANGED,
                self.create(&kanidm_client, name),
            )
            .await?;
            require_status_update = true;
            changed = true;
        }

        if is_group_false(TYPE_MANAGED_UPDATED, status.clone()) {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_UPDATE,
                KANIDM_OUTCOME_CHANGED,
                self.update_managed_by(&kanidm_client, name),
            )
            .await?;
            require_status_update = true;
            changed = true;
        }

        if is_group_false(TYPE_DESCRIPTION_UPDATED, status.clone()) {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_UPDATE,
                KANIDM_OUTCOME_CHANGED,
                self.update_description(&kanidm_client, name),
            )
            .await?;
            require_status_update = true;
            changed = true;
        }

        if is_group_false(TYPE_MAIL_UPDATED, status.clone()) {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_SET_MAIL,
                KANIDM_OUTCOME_CHANGED,
                self.update_mail(&kanidm_client, name),
            )
            .await?;
            require_status_update = true;
            changed = true;
        }

        if is_group_false(TYPE_MEMBERS_UPDATED, status.clone()) {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_SET_MEMBERS,
                KANIDM_OUTCOME_CHANGED,
                self.update_members(&kanidm_client, name),
            )
            .await?;
            require_status_update = true;
            changed = true;
        }

        if is_group_false(TYPE_POSIX_UPDATED, status.clone())
            || (is_group_false(TYPE_POSIX_INITIALIZED, status.clone())
                && is_group(TYPE_POSIX_UPDATED, status.clone()))
        {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_UNIX_EXTEND,
                KANIDM_OUTCOME_CHANGED,
                self.update_posix_attributes(&kanidm_client, name),
            )
            .await?;
            require_status_update = true;
            changed = true;
        }

        // Account policy reconciliation: enable first if needed, then update settings
        if is_group_false(TYPE_ACCOUNT_POLICY_ENABLED, status.clone()) {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                self.enable_account_policy(&kanidm_client, name),
            )
            .await?;
            require_status_update = true;
            changed = true;
        }

        if is_group_false(TYPE_ACCOUNT_POLICY_UPDATED, status.clone()) {
            self.update_account_policy(&kanidm_client, name, metrics)
                .await?;
            require_status_update = true;
            changed = true;
        }

        if require_status_update {
            trace!("status update required, requeueing in 500ms");
            Ok((Action::requeue(Duration::from_millis(500)), changed))
        } else {
            Ok((Action::requeue(idm_reconcile_interval()), changed))
        }
    }

    async fn create(&self, kanidm_client: &KanidmClient, name: &str) -> Result<()> {
        debug!("create");
        let create_result = kanidm_client
            .idm_group_create(name, self.spec.entry_managed_by.as_deref())
            .await;

        match create_result {
            Ok(_) => Ok(()),
            Err(e) if is_already_exists_error(&e) => {
                // Entry already exists in Kanidm (e.g., after operator restart with stale
                // status, or if the management address changed). Verify the entry actually
                // exists by doing a GET, since 409 could indicate other conflicts.
                debug!("Group {name} already exists, verifying entry");
                match kanidm_client.idm_group_get(name).await {
                    Ok(Some(_entry)) => {
                        debug!("Group {name} verified to exist after 409");
                        Ok(())
                    }
                    Ok(None) => {
                        // 409 but entry doesn't exist — this is unexpected
                        Err(Error::MissingData(format!(
                            "Group {name} returned 409 but entry does not exist"
                        )))
                    }
                    Err(_get_err) => {
                        // Could not verify — propagate the original 409 error
                        Err(Error::kanidm_client_error(
                            "create",
                            name,
                            self.kanidm_namespace(),
                            self.kanidm_name(),
                            e,
                        ))
                    }
                }
            }
            Err(e) => Err(Error::kanidm_client_error(
                "create",
                name,
                self.kanidm_namespace(),
                self.kanidm_name(),
                e,
            )),
        }
    }

    async fn update_managed_by(&self, kanidm_client: &KanidmClient, name: &str) -> Result<()> {
        debug!(attribute = ATTR_ENTRY_MANAGED_BY, "updating attribute");
        let entry_managed_by =
            self.spec.entry_managed_by.as_ref().ok_or_else(|| {
                Error::MissingData("group entryManagedBy is not defined".to_string())
            })?;

        kanidm_client
            .idm_group_set_entry_managed_by(name, entry_managed_by)
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "update",
                    ATTR_ENTRY_MANAGED_BY,
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        Ok(())
    }

    async fn update_description(&self, kanidm_client: &KanidmClient, name: &str) -> Result<()> {
        debug!(attribute = ATTR_DESCRIPTION, "updating attribute");
        let description =
            self.spec.description.as_deref().ok_or_else(|| {
                Error::MissingData("group description is not defined".to_string())
            })?;

        let result = if description.is_empty() {
            kanidm_client.idm_group_purge_description(name).await
        } else {
            kanidm_client
                .idm_group_set_description(name, description)
                .await
        };
        result.map_err(|e| {
            Error::kanidm_client_error_attr(
                "update",
                ATTR_DESCRIPTION,
                name,
                self.kanidm_namespace(),
                self.kanidm_name(),
                e,
            )
        })?;
        Ok(())
    }

    async fn update_mail(&self, kanidm_client: &KanidmClient, name: &str) -> Result<()> {
        debug!(attribute = ATTR_MAIL, "updating attribute");
        let mail = self
            .spec
            .mail
            .as_ref()
            .ok_or_else(|| Error::MissingData("group mail is not defined".to_string()))?;

        if mail.is_empty() {
            kanidm_client
                .idm_group_purge_mail(name)
                .await
                .map_err(|e| {
                    Error::kanidm_client_error_attr(
                        "purge",
                        ATTR_MAIL,
                        name,
                        self.kanidm_namespace(),
                        self.kanidm_name(),
                        e,
                    )
                })?;
        } else {
            kanidm_client
                .idm_group_set_mail(name, mail)
                .await
                .map_err(|e| {
                    Error::kanidm_client_error_attr(
                        "update",
                        ATTR_MAIL,
                        name,
                        self.kanidm_namespace(),
                        self.kanidm_name(),
                        e,
                    )
                })?;
        }
        Ok(())
    }

    async fn update_members(&self, kanidm_client: &KanidmClient, name: &str) -> Result<()> {
        debug!(attribute = ATTR_MEMBER, "updating attribute");
        let members = self
            .spec
            .members
            .as_ref()
            .ok_or_else(|| Error::MissingData("group members is not defined".to_string()))?
            .iter()
            .map(|m| m.as_str())
            .collect::<Vec<&str>>();

        kanidm_client
            .idm_group_set_members(name, &members)
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "update",
                    ATTR_MEMBER,
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        Ok(())
    }

    async fn update_posix_attributes(
        &self,
        kanidm_client: &KanidmClient,
        name: &str,
    ) -> Result<()> {
        debug!("updating posix attributes");
        trace!(posix_attributes = ?self.spec.posix_attributes, "updating posix attributes");
        kanidm_client
            .idm_group_unix_extend(
                name,
                self.spec
                    .posix_attributes
                    .as_ref()
                    .and_then(|posix| posix.gidnumber),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error(
                    "unix extend",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        Ok(())
    }

    async fn enable_account_policy(&self, kanidm_client: &KanidmClient, name: &str) -> Result<()> {
        debug!("enabling account policy");
        kanidm_client
            .group_account_policy_enable(name)
            .await
            .map_err(|e| {
                Error::kanidm_client_error(
                    "enable account policy for",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        Ok(())
    }

    async fn update_account_policy(
        &self,
        kanidm_client: &KanidmClient,
        name: &str,
        metrics: &kaniop_operator::metrics::ControllerMetrics,
    ) -> Result<()> {
        debug!("updating account policy");
        let policy =
            self.spec.account_policy.as_ref().ok_or_else(|| {
                Error::MissingData("group accountPolicy is not defined".to_string())
            })?;
        trace!(policy = ?policy, "updating account policy");

        // Update or reset auth session expiry
        if let Some(expiry) = policy.auth_session_expiry {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.group_account_policy_authsession_expiry_set(name, expiry),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "set",
                    "auth session expiry",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        } else {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.group_account_policy_authsession_expiry_reset(name),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "reset",
                    "auth session expiry",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        }

        // Update or reset credential type minimum
        if let Some(ref cred_type) = policy.credential_type_minimum {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client
                    .group_account_policy_credential_type_minimum_set(name, &cred_type.to_string()),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "set",
                    ATTR_CREDENTIAL_TYPE_MINIMUM,
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        } else {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_PURGE_ATTR,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.idm_group_purge_attr(name, ATTR_CREDENTIAL_TYPE_MINIMUM),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "reset",
                    ATTR_CREDENTIAL_TYPE_MINIMUM,
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        }

        // Update or reset password minimum length
        if let Some(length) = policy.password_minimum_length {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.group_account_policy_password_minimum_length_set(name, length),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "set",
                    "password minimum length",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        } else {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.group_account_policy_password_minimum_length_reset(name),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "reset",
                    "password minimum length",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        }

        // Update or reset privilege expiry
        if let Some(expiry) = policy.privilege_expiry {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.group_account_policy_privilege_expiry_set(name, expiry),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "set",
                    "privilege expiry",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        } else {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.group_account_policy_privilege_expiry_reset(name),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "reset",
                    "privilege expiry",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        }

        // Update or reset webauthn attestation CA list
        if let Some(ref ca_list) = policy.webauthn_attestation_ca_list {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.group_account_policy_webauthn_attestation_set(name, ca_list),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "set",
                    "webauthn attestation CA list",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        } else {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.group_account_policy_webauthn_attestation_reset(name),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "reset",
                    "webauthn attestation CA list",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        }

        // Update or reset allow primary cred fallback
        if let Some(allow) = policy.allow_primary_cred_fallback {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.group_account_policy_allow_primary_cred_fallback(name, allow),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "set",
                    ATTR_ALLOW_PRIMARY_CRED_FALLBACK,
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        } else {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_PURGE_ATTR,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.idm_group_purge_attr(name, ATTR_ALLOW_PRIMARY_CRED_FALLBACK),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "reset",
                    ATTR_ALLOW_PRIMARY_CRED_FALLBACK,
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        }

        // Update or reset limit search max results
        if let Some(max_results) = policy.limit_search_max_results {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.group_account_policy_limit_search_max_results(name, max_results),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "set",
                    "limit search max results",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        } else {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.group_account_policy_limit_search_max_results_reset(name),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "reset",
                    "limit search max results",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        }

        // Update or reset limit search max filter test
        if let Some(max_filter_test) = policy.limit_search_max_filter_test {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client
                    .group_account_policy_limit_search_max_filter_test(name, max_filter_test),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "set",
                    "limit search max filter test",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        } else {
            record_kanidm_sdk_call(
                metrics,
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_ACCOUNT_POLICY,
                KANIDM_OUTCOME_CHANGED,
                kanidm_client.group_account_policy_limit_search_max_filter_test_reset(name),
            )
            .await
            .map_err(|e| {
                Error::kanidm_client_error_attr(
                    "reset",
                    "limit search max filter test",
                    name,
                    self.kanidm_namespace(),
                    self.kanidm_name(),
                    e,
                )
            })?;
        }

        Ok(())
    }

    async fn cleanup(
        &self,
        kanidm_client: Arc<KanidmClient>,
        status: KanidmGroupStatus,
        ctx: Arc<Context<KanidmGroup>>,
    ) -> Result<(Action, bool)> {
        let name = &self.kanidm_entity_name();
        let mut changed = false;

        if is_group(TYPE_EXISTS, status.clone()) {
            debug!("delete");
            let start = tokio::time::Instant::now();
            let result = kanidm_client.idm_group_delete(name).await;
            match result {
                Ok(()) => {
                    ctx.metrics.record_kanidm_sdk_outcome(
                        KANIDM_RESOURCE_GROUP,
                        KANIDM_OP_DELETE,
                        KANIDM_OUTCOME_CHANGED,
                        start.elapsed(),
                    );
                    changed = true;
                }
                Err(ClientError::Http(status, _, _)) if status == 403 => {
                    debug!("group cannot be deleted (likely a built-in group), skipping deletion");
                    ctx.metrics.record_kanidm_sdk_outcome(
                        KANIDM_RESOURCE_GROUP,
                        KANIDM_OP_DELETE,
                        KANIDM_OUTCOME_UNCHANGED,
                        start.elapsed(),
                    );
                }
                Err(e) => {
                    ctx.metrics.record_kanidm_sdk_outcome(
                        KANIDM_RESOURCE_GROUP,
                        KANIDM_OP_DELETE,
                        KANIDM_OUTCOME_ERROR,
                        start.elapsed(),
                    );
                    return Err(Error::kanidm_client_error(
                        "delete",
                        name,
                        self.kanidm_namespace(),
                        self.kanidm_name(),
                        e,
                    ));
                }
            }
        }
        Ok((Action::requeue(idm_reconcile_interval()), changed))
    }

    async fn update_status(
        &self,
        kanidm_client: Arc<KanidmClient>,
        ctx: Arc<Context<KanidmGroup>>,
    ) -> Result<KanidmGroupStatus> {
        // safe unwrap: person is namespaced scoped
        let namespace = self.get_namespace();
        let name = self.kanidm_entity_name();
        let start = tokio::time::Instant::now();
        let current_group = kanidm_client.idm_group_get(&name).await.map_err(|e| {
            ctx.metrics.record_kanidm_sdk_outcome(
                KANIDM_RESOURCE_GROUP,
                KANIDM_OP_GET,
                KANIDM_OUTCOME_ERROR,
                start.elapsed(),
            );
            Error::kanidm_client_error("get", &name, self.kanidm_namespace(), self.kanidm_name(), e)
        })?;
        ctx.metrics.record_kanidm_sdk_outcome(
            KANIDM_RESOURCE_GROUP,
            KANIDM_OP_GET,
            KANIDM_OUTCOME_UNCHANGED,
            start.elapsed(),
        );

        let status = self.generate_status(current_group)?;
        let status_patch = Patch::Apply(KanidmGroup {
            status: Some(status.clone()),
            ..KanidmGroup::default()
        });
        debug!("updating status");
        trace!(status_patch = ?status_patch, "status patch");
        let patch = PatchParams::apply(GROUP_OPERATOR_NAME).force();
        let kanidm_api = Api::<KanidmGroup>::namespaced(ctx.client.clone(), &namespace);
        let _o = kanidm_api
            .patch_status(&self.name_any(), &patch, &status_patch)
            .await
            .map_err(|e| Error::kube_status_error("KanidmGroup", namespace, self.name_any(), e))?;
        Ok(status)
    }

    /// Generate account policy conditions by comparing desired spec with current state.
    ///
    /// Returns conditions for:
    /// - AccountPolicyEnabled: Whether account policy is enabled on the group
    /// - AccountPolicyUpdated: Whether all policy settings match desired state (only if policy is in spec)
    fn generate_account_policy_conditions(
        &self,
        current: &KanidmGroupAccountPolicyAttributes,
    ) -> Vec<Condition> {
        let current_conditions = self.status.as_ref().and_then(|s| s.conditions.as_ref());
        let mut conditions = Vec::new();

        // Only generate conditions if account_policy is specified in the spec
        if let Some(ref policy) = self.spec.account_policy {
            // AccountPolicyEnabled condition - check if policy is enabled in Kanidm
            let enabled_condition = if current.enabled {
                Condition {
                    type_: TYPE_ACCOUNT_POLICY_ENABLED.to_string(),
                    status: CONDITION_TRUE.to_string(),
                    reason: "AccountPolicyEnabled".to_string(),
                    message: "Account policy is enabled on this group.".to_string(),
                    last_transition_time: last_transition_time(
                        current_conditions,
                        TYPE_ACCOUNT_POLICY_ENABLED,
                        CONDITION_TRUE,
                        "AccountPolicyEnabled",
                    ),
                    observed_generation: self.metadata.generation,
                }
            } else {
                Condition {
                    type_: TYPE_ACCOUNT_POLICY_ENABLED.to_string(),
                    status: CONDITION_FALSE.to_string(),
                    reason: "AccountPolicyNotEnabled".to_string(),
                    message: "Account policy is not enabled on this group.".to_string(),
                    last_transition_time: last_transition_time(
                        current_conditions,
                        TYPE_ACCOUNT_POLICY_ENABLED,
                        CONDITION_FALSE,
                        "AccountPolicyNotEnabled",
                    ),
                    observed_generation: self.metadata.generation,
                }
            };
            conditions.push(enabled_condition);

            // AccountPolicyUpdated condition - check if all settings match
            // Only check if policy is already enabled
            if current.enabled {
                let settings_match = self.account_policy_settings_match(policy, current);
                let updated_condition = if settings_match {
                    Condition {
                        type_: TYPE_ACCOUNT_POLICY_UPDATED.to_string(),
                        status: CONDITION_TRUE.to_string(),
                        reason: REASON_ATTRIBUTES_MATCH.to_string(),
                        message: "Account policy settings match desired state.".to_string(),
                        last_transition_time: last_transition_time(
                            current_conditions,
                            TYPE_ACCOUNT_POLICY_UPDATED,
                            CONDITION_TRUE,
                            REASON_ATTRIBUTES_MATCH,
                        ),
                        observed_generation: self.metadata.generation,
                    }
                } else {
                    Condition {
                        type_: TYPE_ACCOUNT_POLICY_UPDATED.to_string(),
                        status: CONDITION_FALSE.to_string(),
                        reason: REASON_ATTRIBUTES_NOT_MATCH.to_string(),
                        message: "Account policy settings do not match desired state.".to_string(),
                        last_transition_time: last_transition_time(
                            current_conditions,
                            TYPE_ACCOUNT_POLICY_UPDATED,
                            CONDITION_FALSE,
                            REASON_ATTRIBUTES_NOT_MATCH,
                        ),
                        observed_generation: self.metadata.generation,
                    }
                };
                conditions.push(updated_condition);
            }
        }

        conditions
    }

    /// Check if account policy settings in spec match current state in Kanidm.
    /// When a setting is specified in spec, it must match the current state.
    /// When a setting is None in spec, the current state should also be None (reset behavior).
    fn account_policy_settings_match(
        &self,
        policy: &crate::crd::KanidmGroupAccountPolicy,
        current: &KanidmGroupAccountPolicyAttributes,
    ) -> bool {
        // For each setting: if spec has Some(v), current must have Some(v)
        // If spec has None, current must also be None (to ensure reset happened)
        let auth_session_match = policy.auth_session_expiry == current.auth_session_expiry;

        let cred_type_match = policy.credential_type_minimum == current.credential_type_minimum;

        let password_len_match = policy.password_minimum_length == current.password_minimum_length;

        let privilege_match = policy.privilege_expiry == current.privilege_expiry;

        let webauthn_match =
            policy.webauthn_attestation_ca_list == current.webauthn_attestation_ca_list;

        let primary_cred_match =
            policy.allow_primary_cred_fallback == current.allow_primary_cred_fallback;

        let max_results_match = policy.limit_search_max_results == current.limit_search_max_results;

        let max_filter_match =
            policy.limit_search_max_filter_test == current.limit_search_max_filter_test;

        auth_session_match
            && cred_type_match
            && password_len_match
            && privilege_match
            && webauthn_match
            && primary_cred_match
            && max_results_match
            && max_filter_match
    }

    fn generate_status(&self, group: Option<Entry>) -> Result<KanidmGroupStatus> {
        let current_conditions = self.status.as_ref().and_then(|s| s.conditions.as_ref());
        match group {
            Some(g) => {
                let exist_condition = Condition {
                    type_: TYPE_EXISTS.to_string(),
                    status: CONDITION_TRUE.to_string(),
                    reason: "Exists".to_string(),
                    message: "Group exists.".to_string(),
                    last_transition_time: last_transition_time(
                        current_conditions,
                        TYPE_EXISTS,
                        CONDITION_TRUE,
                        "Exists",
                    ),
                    observed_generation: self.metadata.generation,
                };
                // Note: entry_managed_by cannot be modified after creation in kanidm 1.12+
                // (requires admin privileges), so we always consider it matching to avoid
                // infinite reconciliation loops trying to update it
                let managed_by_condition =
                    self.spec
                        .entry_managed_by
                        .as_ref()
                        .map(|_managed_by| Condition {
                            type_: TYPE_MANAGED_UPDATED.to_string(),
                            status: CONDITION_TRUE.to_string(),
                            reason: REASON_ATTRIBUTE_MATCH.to_string(),
                            message: format!(
                                "Group exists with desired {ATTR_ENTRY_MANAGED_BY} attribute."
                            ),
                            last_transition_time: last_transition_time(
                                current_conditions,
                                TYPE_MANAGED_UPDATED,
                                CONDITION_TRUE,
                                REASON_ATTRIBUTE_MATCH,
                            ),
                            observed_generation: self.metadata.generation,
                        });

                let description_condition = self.spec.description.as_ref().map(|description| {
                    let actual = get_first_cloned(&g, ATTR_DESCRIPTION).unwrap_or_default();
                    let (status, reason, message) = if description == &actual {
                        (
                            CONDITION_TRUE,
                            REASON_ATTRIBUTE_MATCH,
                            "Group exists with desired description attribute.",
                        )
                    } else {
                        (
                            CONDITION_FALSE,
                            REASON_ATTRIBUTE_NOT_MATCH,
                            "Group exists with different description attribute.",
                        )
                    };
                    Condition {
                        type_: TYPE_DESCRIPTION_UPDATED.to_string(),
                        status: status.to_string(),
                        reason: reason.to_string(),
                        message: message.to_string(),
                        last_transition_time: last_transition_time(
                            current_conditions,
                            TYPE_DESCRIPTION_UPDATED,
                            status,
                            reason,
                        ),
                        observed_generation: self.metadata.generation,
                    }
                });

                let mail_condition = self.spec.mail.as_ref().map(|mail| {
                    let empty_mail = Vec::new();
                    let current_mail = g.attrs.get(ATTR_MAIL).unwrap_or(&empty_mail);
                    if compare_mail(mail, current_mail) {
                        Condition {
                            type_: TYPE_MAIL_UPDATED.to_string(),
                            status: CONDITION_TRUE.to_string(),
                            reason: REASON_ATTRIBUTE_MATCH.to_string(),
                            message: format!("Group exists with desired {ATTR_MAIL} attribute."),
                            last_transition_time: last_transition_time(
                                current_conditions,
                                TYPE_MAIL_UPDATED,
                                CONDITION_TRUE,
                                REASON_ATTRIBUTE_MATCH,
                            ),
                            observed_generation: self.metadata.generation,
                        }
                    } else {
                        Condition {
                            type_: TYPE_MAIL_UPDATED.to_string(),
                            status: CONDITION_FALSE.to_string(),
                            reason: REASON_ATTRIBUTE_NOT_MATCH.to_string(),
                            message: format!("Group exists with different {ATTR_MAIL} attribute."),
                            last_transition_time: last_transition_time(
                                current_conditions,
                                TYPE_MAIL_UPDATED,
                                CONDITION_FALSE,
                                REASON_ATTRIBUTE_NOT_MATCH,
                            ),
                            observed_generation: self.metadata.generation,
                        }
                    }
                });

                let members_condition = self.spec.members.as_ref().map(|members| {
                    if compare_names(members, g.attrs.get(ATTR_MEMBER).unwrap_or(&Vec::new())) {
                        Condition {
                            type_: TYPE_MEMBERS_UPDATED.to_string(),
                            status: CONDITION_TRUE.to_string(),
                            reason: REASON_ATTRIBUTES_MATCH.to_string(),
                            message: format!("Group exists with desired {ATTR_MEMBER} attributes."),
                            last_transition_time: last_transition_time(
                                current_conditions,
                                TYPE_MEMBERS_UPDATED,
                                CONDITION_TRUE,
                                REASON_ATTRIBUTES_MATCH,
                            ),
                            observed_generation: self.metadata.generation,
                        }
                    } else {
                        Condition {
                            type_: TYPE_MEMBERS_UPDATED.to_string(),
                            status: CONDITION_FALSE.to_string(),
                            reason: REASON_ATTRIBUTES_NOT_MATCH.to_string(),
                            message: format!(
                                "Group exists with different {ATTR_MEMBER} attributes."
                            ),
                            last_transition_time: last_transition_time(
                                current_conditions,
                                TYPE_MEMBERS_UPDATED,
                                CONDITION_FALSE,
                                REASON_ATTRIBUTES_NOT_MATCH,
                            ),
                            observed_generation: self.metadata.generation,
                        }
                    }
                });

                // Account policy conditions
                let current_account_policy = KanidmGroupAccountPolicyAttributes::from(&g);
                let account_policy_conditions =
                    self.generate_account_policy_conditions(&current_account_policy);

                let current_group_posix = KanidmGroupPosixAttributes::from(g);
                let posix_initialized_condition = if current_group_posix.gidnumber.is_some() {
                    Condition {
                        type_: TYPE_POSIX_INITIALIZED.to_string(),
                        status: CONDITION_TRUE.to_string(),
                        reason: "PosixInitialized".to_string(),
                        message: "Group exists with POSIX attributes.".to_string(),
                        last_transition_time: last_transition_time(
                            current_conditions,
                            TYPE_POSIX_INITIALIZED,
                            CONDITION_TRUE,
                            "PosixInitialized",
                        ),
                        observed_generation: self.metadata.generation,
                    }
                } else {
                    Condition {
                        type_: TYPE_POSIX_INITIALIZED.to_string(),
                        status: CONDITION_FALSE.to_string(),
                        reason: "PosixNotInitialized".to_string(),
                        message: "Group exists without POSIX attributes.".to_string(),
                        last_transition_time: last_transition_time(
                            current_conditions,
                            TYPE_POSIX_INITIALIZED,
                            CONDITION_FALSE,
                            "PosixNotInitialized",
                        ),
                        observed_generation: self.metadata.generation,
                    }
                };

                let posix_updated_condition = self.spec.posix_attributes.as_ref().map(|posix| {
                    if posix == &current_group_posix {
                        Condition {
                            type_: TYPE_POSIX_UPDATED.to_string(),
                            status: CONDITION_TRUE.to_string(),
                            reason: REASON_ATTRIBUTES_MATCH.to_string(),
                            message: "Group exists with desired POSIX attributes.".to_string(),
                            last_transition_time: last_transition_time(
                                current_conditions,
                                TYPE_POSIX_UPDATED,
                                CONDITION_TRUE,
                                REASON_ATTRIBUTES_MATCH,
                            ),
                            observed_generation: self.metadata.generation,
                        }
                    } else {
                        Condition {
                            type_: TYPE_POSIX_UPDATED.to_string(),
                            status: CONDITION_FALSE.to_string(),
                            reason: REASON_ATTRIBUTES_NOT_MATCH.to_string(),
                            message: "Group exists with different POSIX attributes.".to_string(),
                            last_transition_time: last_transition_time(
                                current_conditions,
                                TYPE_POSIX_UPDATED,
                                CONDITION_FALSE,
                                REASON_ATTRIBUTES_NOT_MATCH,
                            ),
                            observed_generation: self.metadata.generation,
                        }
                    }
                });
                let conditions = vec![exist_condition, posix_initialized_condition]
                    .into_iter()
                    .chain(managed_by_condition)
                    .chain(description_condition)
                    .chain(mail_condition)
                    .chain(members_condition)
                    .chain(posix_updated_condition)
                    .chain(account_policy_conditions)
                    .collect::<Vec<_>>();
                let status = conditions
                    .iter()
                    .filter(|c| {
                        c.type_ != TYPE_POSIX_INITIALIZED && c.type_ != TYPE_ACCOUNT_POLICY_ENABLED
                    })
                    .all(|c| c.status == CONDITION_TRUE);
                Ok(KanidmGroupStatus {
                    conditions: Some(conditions),
                    ready: status,
                    gid: current_group_posix.gidnumber,
                    kanidm_ref: self.kanidm_ref(),
                })
            }
            None => {
                let conditions = vec![Condition {
                    type_: TYPE_EXISTS.to_string(),
                    status: CONDITION_FALSE.to_string(),
                    reason: "NotExists".to_string(),
                    message: "Group is not present.".to_string(),
                    last_transition_time: last_transition_time(
                        current_conditions,
                        TYPE_EXISTS,
                        CONDITION_FALSE,
                        "NotExists",
                    ),
                    observed_generation: self.metadata.generation,
                }];
                Ok(KanidmGroupStatus {
                    conditions: Some(conditions),
                    ready: false,
                    gid: None,
                    kanidm_ref: self.kanidm_ref(),
                })
            }
        }
    }
}

pub fn is_group(type_: &str, status: KanidmGroupStatus) -> bool {
    status
        .conditions
        .unwrap_or_default()
        .iter()
        .any(|c| c.type_ == type_ && c.status == CONDITION_TRUE)
}

pub fn is_group_false(type_: &str, status: KanidmGroupStatus) -> bool {
    status
        .conditions
        .unwrap_or_default()
        .iter()
        .any(|c| c.type_ == type_ && c.status == CONDITION_FALSE)
}

/// Check if a Kanidm client error indicates the entry already exists (409 conflict).
/// This handles edge cases like operator restart with stale status, or management address changes.
fn is_already_exists_error(e: &ClientError) -> bool {
    matches!(
        e,
        ClientError::Http(status, _, _) if status.as_u16() == 409
    )
}

#[cfg(test)]
mod tests {
    use super::{TYPE_DESCRIPTION_UPDATED, TYPE_EXISTS};
    use crate::crd::{KanidmGroup, KanidmGroupStatus};

    use std::collections::BTreeMap;

    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};
    use k8s_openapi::jiff::Timestamp;
    use kanidm_proto::v1::Entry;
    use serde_json::json;

    fn old_time() -> Time {
        Time(Timestamp::from_second(1_704_067_200).unwrap())
    }

    /// Group using every optional field, so that every condition type is generated.
    fn group() -> KanidmGroup {
        let spec = json!({
            "kanidmRef": {"name": "test"},
            "description": "desired",
            "mail": ["group@example.com"],
            "entryManagedBy": "idm_admin",
            "members": ["alice"],
            "posixAttributes": {"gidnumber": 1000},
            "accountPolicy": {},
        });
        let mut group = KanidmGroup::new("group", serde_json::from_value(spec).unwrap());
        group.metadata.namespace = Some("default".to_string());
        group.metadata.generation = Some(1);
        group
    }

    fn entry(attrs: &[(&str, &str)]) -> Entry {
        Entry {
            attrs: attrs
                .iter()
                .map(|(k, v)| (k.to_string(), vec![v.to_string()]))
                .collect::<BTreeMap<_, _>>(),
        }
    }

    fn matching_entry() -> Entry {
        entry(&[
            ("class", "account_policy"),
            ("description", "desired"),
            ("mail", "group@example.com"),
            ("member", "alice@example.com"),
            ("gidnumber", "1000"),
        ])
    }

    fn with_old_times(mut status: KanidmGroupStatus) -> KanidmGroupStatus {
        for condition in status.conditions.iter_mut().flatten() {
            condition.last_transition_time = old_time();
        }
        status
    }

    fn conditions(status: KanidmGroupStatus) -> Vec<Condition> {
        status.conditions.unwrap()
    }

    #[test]
    fn generate_status_keeps_transition_times_without_changes() {
        let policy_disabled = entry(&[("description", "desired")]);
        // Number of conditions expected for: all matching, all different with the policy
        // enabled, policy not enabled, and group missing.
        for (current, expected_conditions) in [
            (Some(matching_entry()), 9),
            (Some(entry(&[("class", "account_policy")])), 9),
            (Some(policy_disabled), 8),
            (None, 1),
        ] {
            let mut group = group();
            let previous = with_old_times(group.generate_status(current.clone()).unwrap());
            group.status = Some(previous.clone());

            let regenerated = conditions(group.generate_status(current).unwrap());

            assert_eq!(regenerated.len(), expected_conditions);
            assert_eq!(regenerated, conditions(previous));
        }
    }

    #[test]
    fn generate_status_updates_only_the_changed_condition_time() {
        let mut group = group();
        group.status = Some(with_old_times(
            group.generate_status(Some(matching_entry())).unwrap(),
        ));
        let mut changed = matching_entry();
        changed
            .attrs
            .insert("description".to_string(), vec!["other".to_string()]);

        let regenerated = conditions(group.generate_status(Some(changed)).unwrap());

        let moved = regenerated
            .iter()
            .filter(|c| c.last_transition_time != old_time())
            .map(|c| c.type_.as_str())
            .collect::<Vec<_>>();
        assert_eq!(moved, vec![TYPE_DESCRIPTION_UPDATED]);
        assert!(regenerated.iter().any(|c| c.type_ == TYPE_EXISTS));
    }
}
