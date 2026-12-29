//! The manager's HTTP API: the routes under `/v1`, and the document that
//! describes them.
//!
//! Every answer is JSON. A request that is refused is answered with the
//! status its kind of refusal has and an [`ApiError`] as its body, and
//! that includes a body that is not one and a path that is no route:
//! nothing is answered in `axum`'s own words.
//!
//! A call waits. `start` is answered when the guest is running or the
//! start has failed, and another client sees `starting` meanwhile.
//!
//! Two routes are not JSON and do not end by themselves: a console that
//! is followed, and the events. Each is fed by a task of its own through
//! a channel that holds a few pieces. A client that does not take what
//! it is sent, for as long as [`crate::vm::Limits::reader`], is dropped:
//! its task ends, and with it the connection. Nothing else waits for it.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::connect_info::Connected;
use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, Path, RawQuery, State};
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::serve::IncomingStream;
use axum::{Json, Router};
use hyper::body::Frame;
use naos_api::manager::{ApiError, CreateVm, ErrorCode, Host, Vm};
use tokio::fs::File;
use tokio::io::AsyncReadExt;
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use utoipa::OpenApi;

use crate::manager::Manager;
use crate::states::Action;

/// Who is on the other end of a connection.
#[derive(Debug, Clone, Copy)]
pub struct Peer {
    /// The user that connected, as the kernel says. `None` if it would
    /// not say.
    uid: Option<u32>,
}

impl Connected<IncomingStream<'_, UnixListener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, UnixListener>) -> Self {
        Self {
            uid: stream.io().peer_cred().ok().map(|peer| peer.uid()),
        }
    }
}

impl std::fmt::Display for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.uid {
            Some(uid) => write!(f, "uid {uid}"),
            None => f.write_str("uid unknown"),
        }
    }
}

/// A refusal, as an answer.
#[derive(Debug)]
struct Refused(ApiError);

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let status =
            StatusCode::from_u16(self.0.code.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self.0)).into_response()
    }
}

type Answered<T> = Result<Json<T>, Refused>;

/// Say on the manager's own output who changed what, and how it went.
fn log(peer: Peer, what: &str, name: &str, answer: &Result<Vm, ApiError>) {
    match answer {
        Ok(vm) => eprintln!(
            "naosd: {peer}: {what} {name}: {}",
            crate::states::name(vm.state)
        ),
        Err(error) => eprintln!("naosd: {peer}: {what} {name}: refused: {}", error.message),
    }
}

/// The routes, served from `manager`.
pub fn router(manager: Arc<Manager>) -> Router {
    Router::new()
        .route("/v1/host", get(host))
        .route("/v1/vms", get(list).post(create))
        .route("/v1/vms/{name}", get(show).delete(delete))
        .route("/v1/vms/{name}/start", post(start))
        .route("/v1/vms/{name}/stop", post(stop))
        .route("/v1/vms/{name}/reboot", post(reboot))
        .route("/v1/vms/{name}/pause", post(pause))
        .route("/v1/vms/{name}/resume", post(resume))
        .route("/v1/vms/{name}/console", get(console))
        .route("/v1/events", get(events))
        .fallback(no_route)
        .method_not_allowed_fallback(no_route)
        .with_state(manager)
}

async fn no_route() -> Refused {
    Refused(ApiError {
        code: ErrorCode::NotFound,
        message: "there is no such route".to_owned(),
    })
}

/// This host.
#[utoipa::path(
    get,
    path = "/v1/host",
    responses((status = 200, description = "The host", body = Host))
)]
async fn host(State(manager): State<Arc<Manager>>) -> Json<Host> {
    Json(manager.host())
}

/// Every VM, in the order of their names.
#[utoipa::path(
    get,
    path = "/v1/vms",
    responses((status = 200, description = "Every VM", body = [Vm]))
)]
async fn list(State(manager): State<Arc<Manager>>) -> Json<Vec<Vm>> {
    Json(manager.list())
}

/// Record a VM, from a name and a spec. It is `created`, and not started.
#[utoipa::path(
    post,
    path = "/v1/vms",
    request_body = CreateVm,
    responses(
        (status = 201, description = "The VM, created", body = Vm),
        (status = 400, description = "The body, the name or the spec is not valid", body = ApiError),
        (status = 409, description = "A VM has the name", body = ApiError),
    )
)]
async fn create(
    State(manager): State<Arc<Manager>>,
    ConnectInfo(peer): ConnectInfo<Peer>,
    body: Result<Json<CreateVm>, JsonRejection>,
) -> Result<(StatusCode, Json<Vm>), Refused> {
    let Json(new) = body.map_err(|rejection| {
        Refused(ApiError {
            code: ErrorCode::Invalid,
            message: rejection.body_text(),
        })
    })?;
    let name = new.name.clone();
    let answer = manager.create(new).await;
    log(peer, "create", &name, &answer);
    answer
        .map(|vm| (StatusCode::CREATED, Json(vm)))
        .map_err(Refused)
}

/// The VM called `name`.
#[utoipa::path(
    get,
    path = "/v1/vms/{name}",
    params(("name" = String, Path, description = "The VM's name")),
    responses(
        (status = 200, description = "The VM", body = Vm),
        (status = 404, description = "There is no such VM", body = ApiError),
    )
)]
async fn show(State(manager): State<Arc<Manager>>, Path(name): Path<String>) -> Answered<Vm> {
    manager.get(&name).map(Json).map_err(Refused)
}

/// Ask `action` of the VM called `name`, and answer when it is done.
async fn act(
    manager: &Manager,
    peer: Peer,
    name: &str,
    action: Action,
    what: &str,
) -> Answered<Vm> {
    let answer = manager.act(name, action).await;
    log(peer, what, name, &answer);
    answer.map(Json).map_err(Refused)
}

/// Forget a VM that is `created` or `stopped`. The answer is the VM,
/// `deleted`.
#[utoipa::path(
    delete,
    path = "/v1/vms/{name}",
    params(("name" = String, Path, description = "The VM's name")),
    responses(
        (status = 200, description = "The VM, deleted", body = Vm),
        (status = 404, description = "There is no such VM", body = ApiError),
        (status = 409, description = "The VM's state does not allow it", body = ApiError),
    )
)]
async fn delete(
    State(manager): State<Arc<Manager>>,
    ConnectInfo(peer): ConnectInfo<Peer>,
    Path(name): Path<String>,
) -> Answered<Vm> {
    act(&manager, peer, &name, Action::Delete, "delete").await
}

/// The handler of one of the requests that are a `POST` to a VM and take
/// no body.
macro_rules! action {
    ($(#[$doc:meta])* $handler:ident, $action:expr, $path:literal, $done:literal) => {
        $(#[$doc])*
        #[utoipa::path(
            post,
            path = $path,
            params(("name" = String, Path, description = "The VM's name")),
            responses(
                (status = 200, description = $done, body = Vm),
                (status = 404, description = "There is no such VM", body = ApiError),
                (status = 409, description = "The VM's state does not allow it", body = ApiError),
                (status = 500, description = "It was tried, and failed", body = ApiError),
            )
        )]
        async fn $handler(
            State(manager): State<Arc<Manager>>,
            ConnectInfo(peer): ConnectInfo<Peer>,
            Path(name): Path<String>,
        ) -> Answered<Vm> {
            act(&manager, peer, &name, $action, stringify!($handler)).await
        }
    };
}

action!(
    /// Start a VMM for a VM that is `created` or `stopped`. Answered when
    /// the guest is running, or the start has failed.
    start,
    Action::Start,
    "/v1/vms/{name}/start",
    "The VM, running"
);
action!(
    /// End the VMM of a VM that is `running` or `paused`.
    stop,
    Action::Stop,
    "/v1/vms/{name}/stop",
    "The VM, stopped"
);
action!(
    /// Stop the guest and start it again, in the same VMM.
    reboot,
    Action::Reboot,
    "/v1/vms/{name}/reboot",
    "The VM, running again"
);
action!(
    /// Stop the guest of a `running` VM where it is.
    pause,
    Action::Pause,
    "/v1/vms/{name}/pause",
    "The VM, paused"
);
action!(
    /// Let the guest of a `paused` VM go on.
    resume,
    Action::Resume,
    "/v1/vms/{name}/resume",
    "The VM, running"
);

/// The most of a console that is sent at a time.
const PIECE: usize = 64 * 1024;

/// How many pieces wait for a client to take them before the task that
/// feeds it waits too.
const WAITING: usize = 8;

/// How often a console that is followed is looked at for more.
const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// The body of an answer that is fed through a channel, a piece at a
/// time, and ends when the feeding does.
struct Fed(mpsc::Receiver<Bytes>);

impl hyper::body::Body for Fed {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0
            .poll_recv(context)
            .map(|piece| piece.map(|piece| Ok(Frame::data(piece))))
    }
}

/// Send a piece to a client. `false` if the client has gone, or did not
/// take it within `limit`: it is then not sent anything more.
async fn feed(to: &mpsc::Sender<Bytes>, piece: Bytes, limit: Duration) -> bool {
    to.send_timeout(piece, limit).await.is_ok()
}

/// What a guest has printed on its console, in every run: the file, as
/// it is. With `?follow=true` the answer does not end there: what is
/// added to the file is sent as it is added, until the client goes away,
/// the VM is deleted or `naosd` ends. A VM that was never started has an
/// empty console, and following it waits for its first start.
#[utoipa::path(
    get,
    path = "/v1/vms/{name}/console",
    params(
        ("name" = String, Path, description = "The VM's name"),
        ("follow" = Option<bool>, Query, description = "Go on sending what is added to the console"),
    ),
    responses(
        (status = 200, description = "The console, as the guest printed it", body = String, content_type = "text/plain"),
        (status = 400, description = "The query is not one", body = ApiError),
        (status = 404, description = "There is no such VM", body = ApiError),
        (status = 500, description = "The console cannot be read", body = ApiError),
    )
)]
async fn console(
    State(manager): State<Arc<Manager>>,
    Path(name): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, Refused> {
    let vm = manager.get(&name).map_err(Refused)?;
    let follow = match query.as_deref() {
        None | Some("" | "follow=false") => false,
        Some("follow=true") => true,
        Some(other) => {
            return Err(Refused(ApiError {
                code: ErrorCode::Invalid,
                message: format!("the query {other:?} is not follow=true or follow=false"),
            }));
        }
    };
    let path = manager.console_path(&name);
    let file = match File::open(&path).await {
        Ok(file) => Some(file),
        // No guest of this VM has run yet.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(Refused(ApiError {
                code: ErrorCode::Failed,
                message: format!("Failed to open {}: {error}", path.display()),
            }));
        }
    };
    let (to, body) = mpsc::channel(WAITING);
    tokio::spawn(send_console(manager, vm, file, follow, to));
    let kind = [(CONTENT_TYPE, "text/plain; charset=utf-8")];
    Ok((kind, Body::new(Fed(body))).into_response())
}

/// Feed a client the console of `vm`: what `file` holds, and with
/// `follow` what is added to it after.
async fn send_console(
    manager: Arc<Manager>,
    vm: Vm,
    mut file: Option<File>,
    follow: bool,
    to: mpsc::Sender<Bytes>,
) {
    let limit = manager.limits().reader;
    let mut ending = manager.ending();
    let path = manager.console_path(&vm.name);
    // Without `follow`, what the file held when it was asked for and no
    // more: a guest that prints without end would make an answer that
    // has none.
    let mut left = match (&file, follow) {
        (_, true) => u64::MAX,
        (Some(file), false) => file.metadata().await.map_or(0, |file| file.len()),
        (None, false) => 0,
    };
    let mut piece = vec![0; PIECE];
    loop {
        if file.is_none() {
            file = File::open(&path).await.ok();
        }
        let most = usize::try_from(left).map_or(PIECE, |left| left.min(PIECE));
        let read = match &mut file {
            Some(file) if most > 0 => match file.read(&mut piece[..most]).await {
                Ok(read) => read,
                Err(_) => return,
            },
            _ => 0,
        };
        if read > 0 {
            left = left.saturating_sub(read as u64);
            if !feed(&to, Bytes::copy_from_slice(&piece[..read]), limit).await {
                return;
            }
            continue;
        }
        if !follow {
            return;
        }
        // Nothing more for now. A VM that was deleted has printed its
        // last, and one of the same name that was made since is another.
        if manager.get(&vm.name).map_or(true, |now| now.id != vm.id) {
            return;
        }
        tokio::select! {
            () = to.closed() => return,
            _ = ending.wait_for(|ending| *ending) => return,
            () = tokio::time::sleep(LOOK_AGAIN) => {}
        }
    }
}

/// Each change of a VM's state or status, from now on, as server-sent
/// events. An event is named `vm`, and its data is the VM as it then is,
/// as `GET /v1/vms/{name}` would give it. A client that connects is told
/// of nothing that happened before: what every VM is now is asked for
/// with `GET /v1/vms`. It does not end until the client goes away or
/// `naosd` ends. A client that falls too far behind is dropped, and so
/// knows that it missed something.
#[utoipa::path(
    get,
    path = "/v1/events",
    responses(
        (status = 200, description = "The events: `event: vm`, and `data:` a Vm as JSON", body = String, content_type = "text/event-stream"),
    )
)]
async fn events(State(manager): State<Arc<Manager>>) -> Response {
    // Before the answer begins: what changes after the client has the
    // answer's first line is not missed.
    let mut changes = manager.events();
    let limit = manager.limits().reader;
    let mut ending = manager.ending();
    let (to, body) = mpsc::channel(WAITING);
    tokio::spawn(async move {
        loop {
            let change = tokio::select! {
                () = to.closed() => return,
                _ = ending.wait_for(|ending| *ending) => return,
                change = changes.recv() => change,
            };
            // An error is a client that is too far behind.
            let Ok(vm) = change else { return };
            let Ok(data) = serde_json::to_string(&vm) else {
                return;
            };
            let event = format!("event: vm\ndata: {data}\n\n");
            if !feed(&to, Bytes::from(event), limit).await {
                return;
            }
        }
    });
    let kind = [
        (CONTENT_TYPE, "text/event-stream"),
        (CACHE_CONTROL, "no-cache"),
    ];
    (kind, Body::new(Fed(body))).into_response()
}

/// The API, for the `OpenAPI` document.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "naosd",
        description = "The manager of a host's naos VMs. Every route is under /v1, and every refusal has the body ApiError. Every other body is JSON, but a console, which is text, and the events, which are server-sent events."
    ),
    paths(
        host, list, create, show, delete, start, stop, reboot, pause, resume, console, events
    )
)]
struct ApiDoc;

/// The `OpenAPI` document of the API, as the text of `openapi/naosd.json`.
///
/// # Errors
///
/// The document cannot be written as JSON, which does not happen.
pub fn openapi() -> anyhow::Result<String> {
    let mut document = ApiDoc::openapi().to_pretty_json()?;
    document.push('\n');
    Ok(document)
}

#[cfg(test)]
mod tests {
    use super::openapi;

    /// The document that is committed.
    const COMMITTED: &str = include_str!("../../../openapi/naosd.json");

    // The committed document is the one the code makes. A change to a
    // route or to a type of the API that is not also made there fails
    // here: run `just openapi` and commit what it writes.
    #[test]
    fn the_committed_document_is_the_one_the_code_makes() {
        let made = openapi().unwrap();
        assert!(
            made == COMMITTED,
            "openapi/naosd.json is not what the code makes: run `just openapi`"
        );
    }

    #[test]
    fn the_document_names_every_route_and_type() {
        let document: serde_json::Value = serde_json::from_str(&openapi().unwrap()).unwrap();
        assert_eq!(document["openapi"], "3.1.0");
        let paths: Vec<&String> = document["paths"].as_object().unwrap().keys().collect();
        assert_eq!(
            paths,
            [
                "/v1/events",
                "/v1/host",
                "/v1/vms",
                "/v1/vms/{name}",
                "/v1/vms/{name}/console",
                "/v1/vms/{name}/pause",
                "/v1/vms/{name}/reboot",
                "/v1/vms/{name}/resume",
                "/v1/vms/{name}/start",
                "/v1/vms/{name}/stop",
            ]
        );
        let schemas = document["components"]["schemas"].as_object().unwrap();
        for name in [
            "ApiError",
            "CacheMode",
            "CreateVm",
            "DriveConfig",
            "EngineKind",
            "ErrorCode",
            "Host",
            "NetworkSpec",
            "State",
            "Status",
            "Vm",
            "VmSpec",
        ] {
            assert!(schemas.contains_key(name), "{name} is not in the document");
        }
        // What only a VMM is told is not part of this API.
        assert!(!schemas.contains_key("VmConfig") && !schemas.contains_key("NetConfig"));
        // It is the same every time it is made.
        assert_eq!(openapi().unwrap(), openapi().unwrap());
    }
}
