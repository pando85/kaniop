//! A restore that reports success must have replaced the database. Phase and topology
//! checks can not tell a real restore from one where the server silently restored nothing
//! (Kanidm 1.12 exits 0 when it can not read the backup), so restore tests also check data:
//! a group created right before the backup and deleted right after it is only present
//! again once the backup was really restored.

use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use k8s_openapi::api::core::v1::Secret;
use kanidm_client::{KanidmClient, KanidmClientBuilder};
use kube::api::Api;
use kube::client::Client;
use tokio::time::{Instant, sleep};

/// The replica group of the restore test clusters. This module is also built into the
/// `restore_hardening` test binary, so it does not depend on the rest of the e2e suite.
const DEFAULT_REPLICA_GROUP_NAME: &str = "default";
const MARKER_TIMEOUT: Duration = Duration::from_secs(300);

struct PortForward(Child);

impl Drop for PortForward {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// An `idm_admin` session on the primary pod of `kanidm_name`, through a port-forward, so
/// that it works without an ingress. The password is read from the admin Secret on each
/// call: a restore resets it, and the operator publishes the new one.
async fn idm_admin_session(kanidm_name: &str) -> Result<(PortForward, KanidmClient), String> {
    let client = Client::try_default().await.map_err(|e| e.to_string())?;
    let secret = Api::<Secret>::namespaced(client, "default")
        .get(&format!("{kanidm_name}-admin-passwords"))
        .await
        .map_err(|e| format!("admin Secret: {e}"))?;
    let password = secret
        .data
        .as_ref()
        .and_then(|data| data.get("IDM_ADMIN_PASSWORD"))
        .and_then(|value| String::from_utf8(value.0.clone()).ok())
        .ok_or("admin Secret has no IDM_ADMIN_PASSWORD")?;

    let port = TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map_err(|e| e.to_string())?
        .port();
    let pod = format!("{kanidm_name}-{DEFAULT_REPLICA_GROUP_NAME}-0");
    let forward = PortForward(
        Command::new("kubectl")
            .args([
                "port-forward",
                "-n",
                "default",
                &format!("pod/{pod}"),
                &format!("{port}:8443"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("kubectl port-forward: {e}"))?,
    );
    let kanidm_client = KanidmClientBuilder::new()
        .danger_accept_invalid_certs(true)
        .address(format!("https://127.0.0.1:{port}"))
        .connect_timeout(5)
        .request_timeout(10)
        .build()
        .map_err(|e| format!("{e:?}"))?;
    // The port-forward takes a moment to listen.
    let mut last_error = String::new();
    for _ in 0..10 {
        match kanidm_client
            .auth_simple_password("idm_admin", &password)
            .await
        {
            Ok(_) => return Ok((forward, kanidm_client)),
            Err(e) => last_error = format!("authenticate idm_admin on {pod}: {e:?}"),
        }
        sleep(Duration::from_secs(1)).await;
    }
    Err(last_error)
}

/// Run `operation` with an `idm_admin` session until it returns `Ok`, or panic with the
/// last error after [`MARKER_TIMEOUT`].
async fn with_session<T, F, Fut>(kanidm_name: &str, description: &str, operation: F) -> T
where
    F: Fn(KanidmClient) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let deadline = Instant::now() + MARKER_TIMEOUT;
    loop {
        let error = match idm_admin_session(kanidm_name).await {
            Ok((_forward, kanidm_client)) => match operation(kanidm_client).await {
                Ok(value) => return value,
                Err(e) => e,
            },
            Err(e) => e,
        };
        if Instant::now() >= deadline {
            panic!("{description} on Kanidm {kanidm_name}: {error}");
        }
        sleep(Duration::from_secs(3)).await;
    }
}

pub(super) struct RestoreMarker {
    group: String,
}

impl RestoreMarker {
    /// Create the marker in `kanidm_name`. Call it right before the backup is taken.
    pub(super) async fn create(kanidm_name: &str) -> Self {
        let group = format!("{kanidm_name}-restore-marker");
        with_session(kanidm_name, "create the restore marker", |kanidm_client| {
            let group = group.clone();
            async move {
                // A retry after a create whose response was lost finds it already there.
                if kanidm_client
                    .idm_group_get(&group)
                    .await
                    .map_err(|e| format!("{e:?}"))?
                    .is_some()
                {
                    return Ok(());
                }
                kanidm_client
                    .idm_group_create(&group, None)
                    .await
                    .map_err(|e| format!("create group {group}: {e:?}"))
            }
        })
        .await;
        Self { group }
    }

    /// Delete the marker from `kanidm_name`, right after the backup was taken: from then on
    /// only a restore of that backup brings it back.
    pub(super) async fn delete(&self, kanidm_name: &str) {
        with_session(kanidm_name, "delete the restore marker", |kanidm_client| {
            let group = self.group.clone();
            async move {
                if kanidm_client
                    .idm_group_get(&group)
                    .await
                    .map_err(|e| format!("{e:?}"))?
                    .is_none()
                {
                    return Ok(());
                }
                kanidm_client
                    .idm_group_delete(&group)
                    .await
                    .map_err(|e| format!("delete group {group}: {e:?}"))
            }
        })
        .await;
        self.assert_present(kanidm_name, false).await;
    }

    /// Assert that the marker was restored into `kanidm_name`: the restore really replaced
    /// its database with the backup's content.
    pub(super) async fn assert_restored(&self, kanidm_name: &str) {
        self.assert_present(kanidm_name, true).await;
    }

    async fn assert_present(&self, kanidm_name: &str, expected: bool) {
        let present = with_session(kanidm_name, "read the restore marker", |kanidm_client| {
            let group = self.group.clone();
            async move {
                kanidm_client
                    .idm_group_get(&group)
                    .await
                    .map(|entry| entry.is_some())
                    .map_err(|e| format!("read group {group}: {e:?}"))
            }
        })
        .await;
        if expected {
            assert!(
                present,
                "group {} created before the backup is missing from Kanidm {kanidm_name} after \
                 the restore completed: the database was not restored",
                self.group
            );
        } else {
            assert!(
                !present,
                "group {} is still in Kanidm {kanidm_name} after it was deleted",
                self.group
            );
        }
    }
}
