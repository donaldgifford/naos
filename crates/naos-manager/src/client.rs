//! A client of the manager's API: HTTP over the manager's Unix socket.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use naos_api::manager::ApiError;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixStream;

/// The manager at the other end of a socket.
#[derive(Debug, Clone)]
pub struct Client {
    socket: PathBuf,
}

impl Client {
    /// A client of the manager whose API is on `socket`. Nothing is
    /// connected until something is asked.
    #[must_use]
    pub fn new(socket: &Path) -> Self {
        Self {
            socket: socket.to_owned(),
        }
    }

    /// Send one request and return the status and the body of the answer,
    /// whatever they are.
    ///
    /// # Errors
    ///
    /// The socket cannot be reached, or what answers does not speak HTTP.
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<(u16, Vec<u8>)> {
        let shown = self.socket.display();
        let stream = UnixStream::connect(&self.socket)
            .await
            .with_context(|| format!("Failed to connect to naosd at {shown}"))?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .with_context(|| format!("Failed to speak to naosd at {shown}"))?;
        // The connection is driven until the answer is whole, and ends
        // with this client's end of it.
        let driven = tokio::spawn(connection);
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            // A socket has no host. The header has to be there.
            .header("host", "localhost");
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        let request = request
            .body(Full::new(Bytes::from(body.unwrap_or_default())))
            .context("Failed to make the request")?;
        let failed = || format!("No answer from naosd at {shown}");
        let response = sender.send_request(request).await.with_context(failed)?;
        let status = response.status().as_u16();
        let body = response.into_body().collect().await.with_context(failed)?;
        drop(sender);
        let _ = driven.await;
        Ok((status, body.to_bytes().to_vec()))
    }

    /// Send one request and read the answer as a `T`.
    ///
    /// # Errors
    ///
    /// The manager cannot be reached, or it refused the request: the
    /// error is then its reason, as it gave it.
    pub async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&(impl Serialize + Sync)>,
    ) -> Result<T> {
        let body = body
            .map(serde_json::to_vec)
            .transpose()
            .context("Failed to write the request")?;
        let (status, answer) = self.send(method, path, body).await?;
        if (200..300).contains(&status) {
            return serde_json::from_slice(&answer)
                .context("naosd's answer is not what this naos expects");
        }
        match serde_json::from_slice::<ApiError>(&answer) {
            Ok(refused) => Err(anyhow!(refused.message)),
            Err(_) => Err(anyhow!(
                "naosd answered {status}: {}",
                String::from_utf8_lossy(&answer).trim()
            )),
        }
    }
}
