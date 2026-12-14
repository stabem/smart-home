//! The real HTTPS transport: TLS only, eight seconds per request.

use std::time::Duration;

use super::{Http, HttpRequest, HttpResponse};
use crate::tuya::lan::BoxFuture;

const TIMEOUT: Duration = Duration::from_secs(8);

pub struct HttpsClient(reqwest::Client);

impl HttpsClient {
    pub fn new() -> Result<Self, String> {
        reqwest::Client::builder()
            .timeout(TIMEOUT)
            .https_only(true)
            .build()
            .map(Self)
            .map_err(|_| "HTTPS client unavailable".to_string())
    }
}

impl Http for HttpsClient {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, String>> {
        Box::pin(async move {
            let method = if request.method == "POST" {
                reqwest::Method::POST
            } else {
                reqwest::Method::GET
            };
            let mut builder = self.0.request(method, &request.url);
            for (name, value) in &request.headers {
                builder = builder.header(name, value);
            }
            if let Some(body) = request.body {
                builder = builder.body(body);
            }
            // The error text is reduced to its kind: a URL may carry a token.
            let kind = |error: reqwest::Error| if error.is_timeout() { "timeout" } else { "network" }.to_string();
            let response = builder.send().await.map_err(kind)?;
            let status = response.status().as_u16();
            let body = response.text().await.map_err(kind)?;
            Ok(HttpResponse { status, body })
        })
    }
}
