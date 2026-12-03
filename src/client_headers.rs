use std::time::Duration;

use reqwest::header::USER_AGENT;
use reqwest::{Client, RequestBuilder};

pub const CLIENT_NAME: &str = env!("CARGO_PKG_NAME");
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const USER_AGENT_VALUE: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
pub const CLIENT_NAME_HEADER: &str = "X-AppSignal-Client";
pub const CLIENT_VERSION_HEADER: &str = "X-AppSignal-Client-Version";

pub fn with_user_agent(request: RequestBuilder) -> RequestBuilder {
    request.header(USER_AGENT, USER_AGENT_VALUE)
}

pub fn with_appsignal_headers(request: RequestBuilder) -> RequestBuilder {
    with_user_agent(request)
        .header(CLIENT_NAME_HEADER, CLIENT_NAME)
        .header(CLIENT_VERSION_HEADER, CLIENT_VERSION)
}

/// Maximum time to establish a connection to AppSignal.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time for a whole request, including reading the response body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// The HTTP client for AppSignal API and OAuth requests.
///
/// Requests time out instead of hanging forever when a server or network
/// stops responding. Use this instead of `reqwest::Client::new()`, which has
/// no timeouts (enforced by `clippy.toml`).
pub fn http_client() -> Client {
    http_client_with_timeouts(CONNECT_TIMEOUT, REQUEST_TIMEOUT)
}

fn http_client_with_timeouts(connect_timeout: Duration, request_timeout: Duration) -> Client {
    Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .build()
        .expect("HTTP client configuration is valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn http_client_times_out_slow_responses() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;

        let client = http_client_with_timeouts(Duration::from_secs(1), Duration::from_millis(200));
        let started = std::time::Instant::now();
        let error = client.get(server.uri()).send().await.unwrap_err();

        assert!(error.is_timeout());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn http_client_times_out_stalled_connections() {
        // A listener that accepts connections but never responds.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _accept = tokio::spawn(async move {
            let mut connections = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                connections.push(stream);
            }
        });

        let client = http_client_with_timeouts(Duration::from_secs(1), Duration::from_millis(200));
        let error = client
            .get(format!("http://{}/graphql", address))
            .send()
            .await
            .unwrap_err();

        assert!(error.is_timeout());
    }
}
