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

use std::sync::Arc;

use axum::extract::connect_info::Connected;
use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::serve::IncomingStream;
use axum::{Json, Router};
use naos_api::manager::{ApiError, CreateVm, ErrorCode, Host, Vm};
use tokio::net::UnixListener;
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

/// The API, for the `OpenAPI` document.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "naosd",
        description = "The manager of a host's naos VMs. Every route is under /v1, every body is JSON, and every refusal has the body ApiError."
    ),
    paths(host, list, create, show, delete, start, stop, reboot, pause, resume)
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
                "/v1/host",
                "/v1/vms",
                "/v1/vms/{name}",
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
