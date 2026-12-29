//! Spike: one router on a Unix socket and a TCP port, the peer's uid, an
//! OpenAPI document from the definition types, and two streamed responses.

mod types;

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::connect_info::{ConnectInfo, Connected};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::routing::get;
use axum::serve::IncomingStream;
use axum::{Json, Router};
use tokio::net::{TcpListener, UnixListener};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::IntervalStream;
use types::{ApiError, Vm, VmConfig};
use utoipa::OpenApi;

/// Who is on the other end of a connection.
#[derive(Clone, Debug)]
enum Peer {
    /// A Unix socket: the peer's uid and pid.
    Unix { uid: u32, pid: Option<i32> },
    /// TCP.
    Tcp(std::net::SocketAddr),
}

impl Connected<IncomingStream<'_, UnixListener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, UnixListener>) -> Self {
        let cred = stream.io().peer_cred().expect("peer_cred");
        Peer::Unix { uid: cred.uid(), pid: cred.pid() }
    }
}
impl Connected<IncomingStream<'_, TcpListener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        Peer::Tcp(*stream.remote_addr())
    }
}

type Vms = Arc<Mutex<Vec<Vm>>>;

#[derive(OpenApi)]
#[openapi(
    info(title = "naosd (spike)", version = "0.0.0"),
    paths(list_vms, get_vm, create_vm, whoami),
    components(schemas(Vm, VmConfig, ApiError))
)]
struct ApiDoc;

/// Every VM.
#[utoipa::path(get, path = "/v1/vms", responses((status = 200, body = [Vm])))]
async fn list_vms(State(vms): State<Vms>) -> Json<Vec<Vm>> {
    Json(vms.lock().unwrap().clone())
}

/// One VM.
#[utoipa::path(get, path = "/v1/vms/{name}",
    params(("name" = String, Path, description = "The VM's name")),
    responses((status = 200, body = Vm), (status = 404, body = ApiError)))]
async fn get_vm(State(vms): State<Vms>, Path(name): Path<String>) -> Result<Json<Vm>, (StatusCode, Json<ApiError>)> {
    vms.lock().unwrap().iter().find(|v| v.name == name).cloned().map(Json).ok_or((
        StatusCode::NOT_FOUND,
        Json(ApiError { code: "not_found".into(), message: format!("no VM named {name}") }),
    ))
}

/// Record a VM.
#[utoipa::path(post, path = "/v1/vms/{name}",
    params(("name" = String, Path, description = "The VM's name")),
    request_body = VmConfig,
    responses((status = 200, body = Vm), (status = 409, body = ApiError)))]
async fn create_vm(
    State(vms): State<Vms>,
    Path(name): Path<String>,
    Json(config): Json<VmConfig>,
) -> Result<Json<Vm>, (StatusCode, Json<ApiError>)> {
    let mut vms = vms.lock().unwrap();
    if vms.iter().any(|v| v.name == name) {
        return Err((StatusCode::CONFLICT, Json(ApiError { code: "exists".into(), message: "taken".into() })));
    }
    let vm = Vm { name, state: "created".into(), config };
    vms.push(vm.clone());
    Ok(Json(vm))
}

/// Who the server thinks is calling.
#[utoipa::path(get, path = "/v1/whoami", responses((status = 200, body = String)))]
async fn whoami(ConnectInfo(peer): ConnectInfo<Peer>) -> String {
    format!("{peer:?}\n")
}

/// Server-sent events: a counter, four times a second.
async fn events() -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let mut n = 0u64;
    let stream = IntervalStream::new(tokio::time::interval(Duration::from_millis(250))).map(move |_| {
        n += 1;
        Ok(Event::default().event("tick").data(format!("{{\"n\":{n}}}")))
    });
    Sse::new(stream)
}

/// A body that grows: a line every 250 ms, as a console followed would be.
async fn console() -> axum::body::Body {
    let mut n = 0u64;
    let stream = IntervalStream::new(tokio::time::interval(Duration::from_millis(250))).map(move |_| {
        n += 1;
        Ok::<_, Infallible>(bytes::Bytes::from(format!("console line {n}\n")))
    });
    axum::body::Body::from_stream(stream)
}

fn router() -> Router {
    let vms: Vms = Arc::default();
    Router::new()
        .route("/v1/vms", get(list_vms))
        .route("/v1/vms/{name}", get(get_vm).post(create_vm))
        .route("/v1/whoami", get(whoami))
        .route("/v1/events", get(events))
        .route("/v1/console", get(console))
        .with_state(vms)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("openapi") => {
            println!("{}", ApiDoc::openapi().to_pretty_json()?);
        }
        Some("serve") => {
            let socket = args.next().expect("socket path");
            let port = args.next().expect("tcp address");
            let _ = std::fs::remove_file(&socket);
            let unix = UnixListener::bind(&socket)?;
            let tcp = TcpListener::bind(&port).await?;
            let app = router();
            let on_unix = axum::serve(unix, app.clone().into_make_service_with_connect_info::<Peer>());
            let on_tcp = axum::serve(tcp, app.into_make_service_with_connect_info::<Peer>());
            eprintln!("serving on {socket} and {port}");
            tokio::select! {
                r = on_unix => r?,
                r = on_tcp => r?,
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        _ => anyhow::bail!("usage: naos-spike serve <socket> <addr:port> | openapi"),
    }
    Ok(())
}
