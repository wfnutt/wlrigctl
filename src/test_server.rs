//! An HTTP server for tests, standing in for FLRig or Wavelog.

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::convert::Infallible;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

pub struct ReceivedRequest {
    pub path: String,
    pub body: String,
}

pub struct TestServer {
    pub port: u16,
    pub requests: Arc<Mutex<Vec<ReceivedRequest>>>,
}

/// Given the body of a request, choose the status and body of the reply.
type ReplyFn = fn(&str) -> (StatusCode, String);

impl TestServer {
    /// Listen on a free loopback port and record every request received.
    pub async fn start(reply: ReplyFn) -> TestServer {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));

        let recorder = requests.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let recorder = recorder.clone();
                tokio::spawn(http1::Builder::new().serve_connection(
                    TokioIo::new(stream),
                    service_fn(move |req| handle(req, recorder.clone(), reply)),
                ));
            }
        });

        TestServer { port, requests }
    }
}

async fn handle(
    req: Request<Incoming>,
    recorder: Arc<Mutex<Vec<ReceivedRequest>>>,
    reply: ReplyFn,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let path = req.uri().path().to_string();
    let bytes = req.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    let (status, text) = reply(&body);
    recorder
        .lock()
        .unwrap()
        .push(ReceivedRequest { path, body });

    let mut response = Response::new(Full::new(Bytes::from(text)));
    *response.status_mut() = status;
    Ok(response)
}
