use crate::error::{Error, Result};
use crate::metrics::MetricsLayer;

use std::time::Duration;

use futures::StreamExt;
use hyper_util::rt::TokioExecutor;
use kube::api::AttachedProcess;
use kube::{Client, Config, client::ConfigExt};
use opentelemetry::metrics::Meter;
use tower::timeout::TimeoutLayer;
use tower::{BoxError, ServiceBuilder};

/// Longest wait for the response headers of a Kubernetes API request.
///
/// It matches the default `--request-timeout` of the API server. Bodies are not limited, so
/// watch, log and exec streams can stay open and idle for longer.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);

pub async fn new_client_with_metrics(config: Config, meter: &Meter) -> Result<Client> {
    build_client(config, meter, RESPONSE_TIMEOUT)
}

fn build_client(config: Config, meter: &Meter, response_timeout: Duration) -> Result<Client> {
    let metrics_layer = MetricsLayer::new(meter);
    let https = config.rustls_https_connector().map_err(|e| {
        Error::KubeError("failed to create HTTPS connector".to_string(), Box::new(e))
    })?;
    let auth_layer = config
        .auth_layer()
        .map_err(|e| Error::KubeError("failed to create auth layer".to_string(), Box::new(e)))?;

    let service = ServiceBuilder::new()
        .layer(metrics_layer)
        // Inside the metrics layer, so that a timeout counts as a transport failure.
        .layer(TimeoutLayer::new(response_timeout))
        .layer(config.base_uri_layer())
        .option_layer(auth_layer)
        .map_err(BoxError::from)
        .service(hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build(https));

    Ok(Client::new(service, config.default_namespace))
}

pub async fn get_output(mut attached: AttachedProcess) -> Result<String> {
    let stdout = tokio_util::io::ReaderStream::new(
        attached
            .stdout()
            .ok_or_else(|| Error::MissingData("stdout".to_string()))?,
    );
    let stderr = tokio_util::io::ReaderStream::new(
        attached
            .stderr()
            .ok_or_else(|| Error::MissingData("stderr".to_string()))?,
    );

    let status_fut = attached
        .take_status()
        .ok_or_else(|| Error::MissingData("status".to_string()))?;

    let output_fut = stdout
        .filter_map(|r| async { r.ok().and_then(|v| String::from_utf8(v.to_vec()).ok()) })
        .collect::<Vec<_>>();
    let stderr_fut = stderr
        .filter_map(|r| async { r.ok().and_then(|v| String::from_utf8(v.to_vec()).ok()) })
        .collect::<Vec<_>>();

    let (out_vec, err_vec, status_opt) = tokio::join!(output_fut, stderr_fut, status_fut);
    let out = out_vec.join("");

    let status =
        status_opt.ok_or_else(|| Error::KubeExecError("process status unavailable".to_string()))?;

    match status.status {
        Some(s) if s == "Success" => Ok(out),
        _ => Err(Error::KubeExecError(format!(
            "stderr: {}: stdout: {}",
            err_vec.join("").replace("\n", "\\n"),
            out.replace("\n", "\\n"),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use k8s_openapi::api::core::v1::Namespace;
    use kube::Api;
    use kube::api::{WatchEvent, WatchParams};
    use rustls::crypto::aws_lc_rs::default_provider;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const TEST_TIMEOUT: Duration = Duration::from_secs(1);

    /// An API server that reads the request, sends `headers` at once and `body` after `delay`,
    /// and then keeps the connection open.
    async fn client_for(headers: &'static str, delay: Duration, body: &'static str) -> Client {
        // Fails when another test has already installed it.
        let _ = default_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4096];
                    let _ = stream.read(&mut buffer).await;
                    let _ = stream.write_all(headers.as_bytes()).await;
                    tokio::time::sleep(delay).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                    while stream.read(&mut buffer).await.unwrap_or(0) > 0 {}
                });
            }
        });
        let config = Config::new(format!("http://{address}").parse().unwrap());
        let meter = opentelemetry::global::meter("test");
        build_client(config, &meter, TEST_TIMEOUT).unwrap()
    }

    #[tokio::test]
    async fn unanswered_request_ends_with_a_retryable_error() {
        let api = Api::<Namespace>::all(client_for("", Duration::ZERO, "").await);

        let error = tokio::time::timeout(TEST_TIMEOUT * 10, api.get("default"))
            .await
            .expect("the request must not wait forever")
            .unwrap_err();

        let error = Error::KubeError("failed to get namespace".to_string(), Box::new(error));
        assert!(error.is_retryable(), "{error}");
    }

    #[tokio::test]
    async fn idle_watch_outlives_the_response_timeout() {
        let api = Api::<Namespace>::all(
            client_for(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\r\n",
                TEST_TIMEOUT * 2,
                "{\"type\":\"ADDED\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Namespace\",\"metadata\":{\"name\":\"late\"}}}\n",
            )
            .await,
        );

        let mut events = api
            .watch(&WatchParams::default(), "0")
            .await
            .unwrap()
            .boxed();
        let event = tokio::time::timeout(TEST_TIMEOUT * 10, events.next())
            .await
            .expect("the watch must deliver the late event")
            .unwrap()
            .unwrap();

        assert!(
            matches!(&event, WatchEvent::Added(ns) if ns.metadata.name.as_deref() == Some("late")),
            "{event:?}"
        );
    }
}
