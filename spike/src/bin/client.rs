//! Spike: a Rust client over a Unix socket, with hyper and no more.

use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::Request;
use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let socket = args.next().expect("socket");
    let path = args.next().expect("path");
    let frames: usize = args.next().map_or(usize::MAX, |n| n.parse().expect("count"));

    let stream = UnixStream::connect(&socket).await?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(conn);

    let req = Request::get(&path).header("host", "localhost").body(Empty::<Bytes>::new())?;
    let res = sender.send_request(req).await?;
    eprintln!("status {} content-type {:?}", res.status(), res.headers().get("content-type"));
    let mut body = res.into_body();
    let mut seen = 0;
    let started = std::time::Instant::now();
    while seen < frames {
        let Some(frame) = tokio::time::timeout(Duration::from_secs(5), body.frame()).await? else { break };
        if let Some(data) = frame?.data_ref() {
            seen += 1;
            print!("[{:>5} ms] {}", started.elapsed().as_millis(), String::from_utf8_lossy(data));
        }
    }
    Ok(())
}
