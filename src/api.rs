//! HTTP client for the Archee backend API; the only way the CLI reaches the server.

use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Method, RequestBuilder, Response};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::cli::PRODUCT_NAME;
use crate::models::{
    AssignmentListing, ClaimedAssignment, ExchangeResponse, LoginStarted, LoginTokens,
    OperationAck, OperationEnvelope, OperationResult, OutpostView, RegistrationIssued, User,
};
use crate::output::{CliError, EXIT_AUTH, EXIT_USAGE};

pub(crate) const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");
const CLI_CLIENT_ID: &str = "archee-cli";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// A failed call, keeping what the worker's retry rules and the user's next step depend on.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ApiError {
    #[error("the server answered {status}: {detail}")]
    Status { status: u16, detail: String },
    #[error("{code}: {description}")]
    OAuth { code: String, description: String },
    #[error("network error: {0}")]
    Network(String),
    #[error("decode error: {0}")]
    Decode(String),
}

impl ApiError {
    /// A hiccup that clears up on its own: no answer, an unreadable one, a rate limit or a server error.
    pub(crate) fn is_transient(&self) -> bool {
        match self {
            Self::Network(_) | Self::Decode(_) => true,
            Self::OAuth { code, .. } => code == "temporarily_unavailable",
            Self::Status { status, .. } => *status == 429 || *status >= 500,
        }
    }
}

impl From<ApiError> for CliError {
    fn from(error: ApiError) -> Self {
        match error {
            ApiError::Status { status: 401, .. } => {
                CliError::new("unauthorized", "you are not signed in")
                    .next("archee login")
                    .exit(EXIT_AUTH)
            }
            ApiError::Status {
                status: 403,
                detail,
            } => CliError::new("api", format!("access was denied: {detail}"))
                .next("check your account's access, then retry"),
            ApiError::Status { status, detail } => {
                CliError::new("api", format!("the server answered {status}: {detail}"))
                    .next("check the server response and retry; contact support if it continues")
            }
            ApiError::OAuth { code, description } => {
                CliError::new("authorization", format!("{code}: {description}"))
                    .next("archee login")
            }
            ApiError::Network(detail) => CliError::new(
                "network",
                format!("could not reach {PRODUCT_NAME}: {detail}"),
            )
            .next("check the connection and ARCHEE_URL, then retry"),
            // Also what a sign-in gate in front of the server looks like: a web page, not JSON.
            ApiError::Decode(detail) => CliError::new(
                "api",
                format!("{PRODUCT_NAME} sent an answer this CLI cannot read: {detail}"),
            )
            .next("check your account's access, or run `archee update` and retry"),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Client {
    base: String,
    http: reqwest::Client,
}

#[derive(Debug, Deserialize)]
struct Detail {
    detail: Box<serde_json::value::RawValue>,
}

fn extract_error_detail(text: String) -> String {
    match serde_json::from_str::<Detail>(&text) {
        Ok(Detail { detail }) => {
            serde_json::from_str::<String>(detail.get()).unwrap_or_else(|_| detail.get().to_owned())
        }
        Err(_) => text,
    }
}

#[derive(Debug, Serialize)]
struct Empty {}

#[derive(Deserialize)]
struct OAuthProblem {
    error: String,
    error_description: String,
}

#[derive(Debug, Serialize)]
struct CreateOutpostBody<'a> {
    name: &'a str,
}

#[derive(Debug, Serialize)]
struct ExchangeBody<'a> {
    reference: &'a str,
    instance_id: &'a str,
    workdir_id: &'a str,
    os_arch: String,
    cli_version: &'static str,
}

#[derive(Debug, Serialize)]
struct RegisterBody<'a> {
    workdir_id: &'a str,
    os_arch: String,
    cli_version: &'static str,
}

#[derive(Debug, Serialize)]
struct HeartbeatBody {
    status: &'static str,
}

#[derive(Debug, Serialize)]
struct LeaseBody<'a> {
    lease_token: &'a str,
    fence_token: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_id: Option<&'a str>,
}

#[derive(Debug, Serialize)]
struct ResultBody<'a> {
    status: &'a str,
    body: &'a OperationResult,
    lease_token: &'a str,
    fence_token: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_id: Option<&'a str>,
}

fn os_arch() -> String {
    format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// A token may travel only over TLS, or to this machine.
fn secure_url(base: &str) -> bool {
    let Some(rest) = base.strip_prefix("http://") else {
        return base.starts_with("https://");
    };
    let host = rest.split('/').next().unwrap_or_default();
    let host = host.rsplit_once(':').map_or(host, |(name, port)| {
        if port.bytes().all(|b| b.is_ascii_digit()) {
            name
        } else {
            host
        }
    });
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

impl Client {
    pub(crate) fn new(base: &str, token: Option<&str>) -> Result<Self, CliError> {
        if !secure_url(base) {
            return Err(CliError::new(
                "usage",
                format!("{base} is not https, so a token sent there could be read on the way"),
            )
            .next("use an https:// URL; plain http works only for localhost")
            .exit(EXIT_USAGE));
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            "X-Archee-CLI-Version",
            HeaderValue::from_static(CLI_VERSION),
        );
        if let Some(token) = token {
            let mut value =
                HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_invalid_header| {
                    CliError::new("usage", "the token has invalid characters")
                })?;
            value.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|e| {
                CliError::new("internal", format!("could not start the HTTP client: {e}"))
            })?;
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            http,
        })
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http.request(method, format!("{}{path}", self.base))
    }

    async fn send(&self, builder: RequestBuilder) -> Result<Response, ApiError> {
        let response = builder
            .send()
            .await
            .map_err(|e| ApiError::Network(e.without_url().to_string()))?;
        let status = response.status();
        if !status.is_client_error() && !status.is_server_error() {
            return Ok(response);
        }
        let text = response.text().await.unwrap_or_default();
        if let Ok(problem) = serde_json::from_str::<OAuthProblem>(&text) {
            return Err(ApiError::OAuth {
                code: problem.error,
                description: problem.error_description,
            });
        }
        let detail = extract_error_detail(text);
        Err(ApiError::Status {
            status: status.as_u16(),
            detail,
        })
    }

    async fn json<T: DeserializeOwned>(&self, builder: RequestBuilder) -> Result<T, ApiError> {
        let response = self.send(builder.timeout(REQUEST_TIMEOUT)).await?;
        let bytes = response
            .bytes()
            .await
            .map_err(|e| ApiError::Network(e.without_url().to_string()))?;
        serde_json::from_slice(&bytes).map_err(|e| ApiError::Decode(e.to_string()))
    }

    async fn post<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ApiError> {
        self.json(self.request(Method::POST, path).json(body)).await
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        self.json(self.request(Method::GET, path)).await
    }

    async fn post_no_reply<B: Serialize>(&self, path: &str, body: &B) -> Result<(), ApiError> {
        let builder = self
            .request(Method::POST, path)
            .json(body)
            .timeout(REQUEST_TIMEOUT);
        self.send(builder).await.map(|_| ())
    }

    pub(crate) async fn login_start(&self) -> Result<LoginStarted, ApiError> {
        let request = self
            .request(Method::POST, "/oauth/device")
            .form(&[("client_id", CLI_CLIENT_ID)]);
        self.json(request).await
    }

    pub(crate) async fn login_poll(&self, device_code: &str) -> Result<LoginTokens, ApiError> {
        let request = self.request(Method::POST, "/oauth/token").form(&[
            ("client_id", CLI_CLIENT_ID),
            ("grant_type", DEVICE_GRANT),
            ("device_code", device_code),
        ]);
        self.json(request).await
    }

    pub(crate) async fn refresh(&self, refresh_token: &str) -> Result<LoginTokens, ApiError> {
        let request = self.request(Method::POST, "/oauth/token").form(&[
            ("client_id", CLI_CLIENT_ID),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ]);
        self.json(request).await
    }

    pub(crate) async fn logout(&self, refresh_token: &str) -> Result<(), ApiError> {
        let request = self
            .request(Method::POST, "/oauth/revoke")
            .form(&[("client_id", CLI_CLIENT_ID), ("token", refresh_token)])
            .timeout(REQUEST_TIMEOUT);
        self.send(request).await.map(|_| ())
    }

    pub(crate) async fn me(&self) -> Result<User, ApiError> {
        self.get("/api/v1/me").await
    }

    pub(crate) async fn create_outpost(&self, name: &str) -> Result<OutpostView, ApiError> {
        self.post("/api/v1/outposts", &CreateOutpostBody { name })
            .await
    }

    pub(crate) async fn list_outposts(&self) -> Result<Vec<OutpostView>, ApiError> {
        self.get("/api/v1/outposts").await
    }

    pub(crate) async fn issue_registration(
        &self,
        id: &str,
    ) -> Result<RegistrationIssued, ApiError> {
        self.post(&format!("/api/v1/outposts/{id}/registrations"), &Empty {})
            .await
    }

    pub(crate) async fn exchange(
        &self,
        reference: &str,
        instance_id: &str,
        workdir_id: &str,
    ) -> Result<ExchangeResponse, ApiError> {
        let body = ExchangeBody {
            reference,
            instance_id,
            workdir_id,
            os_arch: os_arch(),
            cli_version: CLI_VERSION,
        };
        self.post("/api/v1/outpost-workers/exchange", &body).await
    }

    pub(crate) async fn register(&self, workdir_id: &str) -> Result<(), ApiError> {
        let body = RegisterBody {
            workdir_id,
            os_arch: os_arch(),
            cli_version: CLI_VERSION,
        };
        self.post_no_reply("/api/v1/outpost-workers/register", &body)
            .await
    }

    pub(crate) async fn heartbeat(&self) -> Result<(), ApiError> {
        self.post_no_reply(
            "/api/v1/outpost-workers/heartbeat",
            &HeartbeatBody { status: "online" },
        )
        .await
    }

    pub(crate) async fn assignments(&self) -> Result<Vec<AssignmentListing>, ApiError> {
        self.get("/api/v1/outpost-workers/assignments").await
    }

    pub(crate) async fn claim(&self, id: &str) -> Result<ClaimedAssignment, ApiError> {
        self.post(
            &format!("/api/v1/outpost-workers/assignments/{id}/claim"),
            &Empty {},
        )
        .await
    }

    pub(crate) async fn feed(
        &self,
        lease: &ClaimedAssignment,
        after: i64,
        wait: u32,
    ) -> Result<Vec<OperationEnvelope>, ApiError> {
        let builder = self
            .request(
                Method::GET,
                &format!(
                    "/api/v1/outpost-workers/assignments/{}/operations",
                    lease.assignment_id
                ),
            )
            .query(&[
                ("lease_token", lease.lease_token.as_str()),
                ("fence_token", &lease.fence_token.to_string()),
                ("after", &after.to_string()),
                ("wait", &wait.to_string()),
            ]);
        self.json(builder).await
    }

    pub(crate) async fn renew(&self, lease: &ClaimedAssignment) -> Result<(), ApiError> {
        let body = LeaseBody {
            lease_token: &lease.lease_token,
            fence_token: lease.fence_token,
            project_id: None,
        };
        self.post_no_reply(
            &format!(
                "/api/v1/outpost-workers/assignments/{}/renew",
                lease.assignment_id
            ),
            &body,
        )
        .await
    }

    pub(crate) async fn start(
        &self,
        lease: &ClaimedAssignment,
        operation_id: &str,
        project_id: Option<&str>,
    ) -> Result<(), ApiError> {
        let body = LeaseBody {
            lease_token: &lease.lease_token,
            fence_token: lease.fence_token,
            project_id,
        };
        let path = format!(
            "/api/v1/outpost-workers/assignments/{}/operations/{operation_id}/start",
            lease.assignment_id
        );
        self.post_no_reply(&path, &body).await
    }

    pub(crate) async fn result(
        &self,
        lease: &ClaimedAssignment,
        operation_id: &str,
        status: &str,
        result: &OperationResult,
        project_id: Option<&str>,
    ) -> Result<OperationAck, ApiError> {
        let body = ResultBody {
            status,
            body: result,
            lease_token: &lease.lease_token,
            fence_token: lease.fence_token,
            project_id,
        };
        let path = format!(
            "/api/v1/outpost-workers/assignments/{}/operations/{operation_id}/result",
            lease.assignment_id
        );
        self.post(&path, &body).await
    }

    pub(crate) async fn release(&self, lease: &ClaimedAssignment) -> Result<(), ApiError> {
        let path = format!(
            "/api/v1/outpost-workers/assignments/{}/release",
            lease.assignment_id
        );
        self.post_no_reply(&path, &Empty {}).await
    }
}

impl crate::worker::OutpostTransport for Client {
    async fn register(&self, workdir_id: &str) -> Result<(), ApiError> {
        Client::register(self, workdir_id).await
    }

    async fn heartbeat(&self) -> Result<(), ApiError> {
        Client::heartbeat(self).await
    }

    async fn assignments(&self) -> Result<Vec<AssignmentListing>, ApiError> {
        Client::assignments(self).await
    }

    async fn claim(&self, assignment_id: &str) -> Result<ClaimedAssignment, ApiError> {
        Client::claim(self, assignment_id).await
    }

    async fn feed(
        &self,
        lease: &ClaimedAssignment,
        after: i64,
        wait_seconds: u32,
    ) -> Result<Vec<OperationEnvelope>, ApiError> {
        Client::feed(self, lease, after, wait_seconds).await
    }

    async fn renew(&self, lease: &ClaimedAssignment) -> Result<(), ApiError> {
        Client::renew(self, lease).await
    }

    async fn start(
        &self,
        lease: &ClaimedAssignment,
        operation_id: &str,
        project_id: Option<&str>,
    ) -> Result<(), ApiError> {
        Client::start(self, lease, operation_id, project_id).await
    }

    async fn result(
        &self,
        lease: &ClaimedAssignment,
        operation_id: &str,
        status: &str,
        result: &OperationResult,
        project_id: Option<&str>,
    ) -> Result<OperationAck, ApiError> {
        Client::result(self, lease, operation_id, status, result, project_id).await
    }

    async fn release(&self, lease: &ClaimedAssignment) -> Result<(), ApiError> {
        Client::release(self, lease).await
    }
}
