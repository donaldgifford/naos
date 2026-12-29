//! A client of the manager's API: HTTP over the manager's Unix socket.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use naos_api::manager::ApiError;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixStream;
use tokio::task::JoinHandle;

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

    /// Ask for something that is sent a piece at a time, and may never
    /// end: a console, or the events.
    ///
    /// # Errors
    ///
    /// The manager cannot be reached, or it refused the request: the
    /// error is then its reason, as it gave it.
    pub async fn follow(&self, path: &str) -> Result<Followed> {
        let shown = self.socket.display();
        let stream = UnixStream::connect(&self.socket)
            .await
            .with_context(|| format!("Failed to connect to naosd at {shown}"))?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .with_context(|| format!("Failed to speak to naosd at {shown}"))?;
        let driven = tokio::spawn(connection);
        let request = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header("host", "localhost")
            .body(Full::new(Bytes::new()))
            .context("Failed to make the request")?;
        let failed = || format!("No answer from naosd at {shown}");
        let response = sender.send_request(request).await.with_context(failed)?;
        let status = response.status().as_u16();
        if (200..300).contains(&status) {
            return Ok(Followed {
                body: response.into_body(),
                _driven: driven,
            });
        }
        let answer = response.into_body().collect().await.with_context(failed)?;
        Err(refusal(status, &answer.to_bytes()))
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
        Err(refusal(status, &answer))
    }
}

/// Why the manager refused a request: its reason, as it gave it.
fn refusal(status: u16, answer: &[u8]) -> anyhow::Error {
    match serde_json::from_slice::<ApiError>(answer) {
        Ok(refused) => anyhow!(refused.message),
        Err(_) => anyhow!(
            "naosd answered {status}: {}",
            String::from_utf8_lossy(answer).trim()
        ),
    }
}

/// An answer that comes a piece at a time. Dropping it ends the
/// connection, which is how the manager is told to stop sending.
#[derive(Debug)]
pub struct Followed {
    body: Incoming,
    /// What drives the connection. It ends when the body is dropped.
    _driven: JoinHandle<Result<(), hyper::Error>>,
}

impl Followed {
    /// The next piece, or `None` when the manager has sent the last.
    ///
    /// # Errors
    ///
    /// The connection failed before the answer was whole.
    pub async fn next(&mut self) -> Result<Option<Bytes>> {
        loop {
            match self.body.frame().await {
                None => return Ok(None),
                Some(Ok(frame)) => {
                    if let Ok(piece) = frame.into_data() {
                        return Ok(Some(piece));
                    }
                }
                Some(Err(error)) => {
                    return Err(error).context("The connection to naosd was lost");
                }
            }
        }
    }
}
