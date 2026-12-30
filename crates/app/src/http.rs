//! Loopback-only HTTP server for the generated report.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tiny_http::{Header, Method, Response, Server, StatusCode};

use crate::report::{csp_for_assets, Artifact};
use crate::state::ReportShared;
use crate::util::hex;

pub struct HttpHandle {
    pub thread: JoinHandle<()>,
    #[allow(dead_code)]
    pub port: u16,
    #[allow(dead_code)]
    pub token: String,
    pub url: String,
    pub error: Option<String>,
}

const BUILDING_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><meta http-equiv=\"refresh\" content=\"1\"><title>Net Quality — building report</title></head><body style=\"background:#0b1018;color:#e6edf7;font-family:Segoe UI,sans-serif;padding:40px\"><h1>Net Quality</h1><p>The first report is being generated. This page refreshes automatically.</p></body></html>";

pub fn start_http(
    artifact: Arc<Mutex<Option<Arc<Artifact>>>>,
    shared: Arc<Mutex<ReportShared>>,
    stop: Arc<AtomicBool>,
) -> HttpHandle {
    // Bind explicitly on IPv4 loopback; there is deliberately no option to bind 0.0.0.0 or ::.
    let server = match Server::http(("127.0.0.1", 0)) {
        Ok(s) => s,
        Err(e) => {
            return HttpHandle {
                thread: thread::Builder::new()
                    .name("nq-http".into())
                    .spawn(|| {})
                    .expect("spawn empty http thread"),
                port: 0,
                token: String::new(),
                url: String::new(),
                error: Some(format!("loopback HTTP bind failed: {e}")),
            };
        }
    };
    let addr = match server.server_addr().to_ip() {
        Some(a) if a.ip().is_loopback() => a,
        _ => {
            return HttpHandle {
                thread: thread::Builder::new()
                    .name("nq-http".into())
                    .spawn(|| {})
                    .expect("spawn http thread"),
                port: 0,
                token: String::new(),
                url: String::new(),
                error: Some("loopback HTTP bound to a non-loopback address; refusing".into()),
            };
        }
    };
    let port = addr.port();
    let mut raw = [0u8; 16];
    let _ = getrandom::getrandom(&mut raw);
    let token = hex(&raw);
    let url = format!("http://127.0.0.1:{port}/r/{token}/");
    if let Ok(mut g) = shared.lock() {
        g.token = Some(token.clone());
        g.port = Some(port);
        g.url = Some(url.clone());
    }
    let token_thread = token.clone();
    let shared_thread = shared.clone();
    let stop_thread = stop.clone();
    let thread = thread::Builder::new()
        .name("nq-http".into())
        .spawn(move || {
            http_loop(
                server,
                port,
                token_thread,
                artifact,
                shared_thread,
                stop_thread,
            );
        })
        .expect("spawn http server");
    HttpHandle {
        thread,
        port,
        token,
        url,
        error: None,
    }
}

fn http_loop(
    server: Server,
    port: u16,
    token: String,
    artifact: Arc<Mutex<Option<Arc<Artifact>>>>,
    shared: Arc<Mutex<ReportShared>>,
    stop: Arc<AtomicBool>,
) {
    let prefix = format!("/r/{token}");
    let root = format!("{prefix}/");
    let version = format!("{prefix}/api/version");
    let expected_host = format!("127.0.0.1:{port}");
    while !stop.load(Ordering::Relaxed) {
        let request = match server.recv_timeout(Duration::from_millis(200)) {
            Ok(Some(r)) => r,
            Ok(None) => continue,
            Err(_) => break,
        };
        let method = request.method().clone();
        let target = request.url().to_string();
        let path = target.split('?').next().unwrap_or("").to_string();
        let host_ok = request
            .headers()
            .iter()
            .find(|h| h.field.equiv("Host"))
            .map(|h| h.value.as_str() == expected_host)
            .unwrap_or(false);
        let method_ok = method == Method::Get || method == Method::Head;
        if !host_ok || !method_ok {
            respond_plain(request, 404, "not found");
            continue;
        }

        if path == root || path == format!("{prefix}/index.html") {
            let art = artifact.lock().ok().and_then(|g| g.clone());
            match art {
                Some(a) => {
                    let mut resp =
                        Response::from_data(a.html.clone()).with_status_code(StatusCode(200));
                    add_security_headers(&mut resp, Some(&a.etag), true);
                    resp.add_header(header("Content-Type", "text/html; charset=utf-8"));
                    let _ = request.respond(resp);
                }
                None => {
                    let mut resp =
                        Response::from_string(BUILDING_PAGE).with_status_code(StatusCode(200));
                    add_security_headers(&mut resp, None, false);
                    resp.add_header(header("Content-Type", "text/html; charset=utf-8"));
                    let _ = request.respond(resp);
                }
            }
        } else if path == version {
            let (generation, built) = shared
                .lock()
                .map(|g| (g.generation, g.built_at_utc_ms))
                .unwrap_or((0, None));
            let body = format!(
                "{{\"generation\":{},\"builtAt\":{}}}",
                generation,
                built
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "null".into())
            );
            let mut resp = Response::from_string(body).with_status_code(StatusCode(200));
            add_security_headers(&mut resp, None, false);
            resp.add_header(header("Content-Type", "application/json; charset=utf-8"));
            let _ = request.respond(resp);
        } else {
            respond_plain(request, 404, "not found");
        }
    }
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("static header")
}

fn csp_header() -> Header {
    header("Content-Security-Policy", &csp_for_assets())
}

fn add_security_headers<R: std::io::Read>(resp: &mut Response<R>, etag: Option<&str>, _html: bool) {
    resp.add_header(header("Cache-Control", "no-store"));
    resp.add_header(header("X-Content-Type-Options", "nosniff"));
    resp.add_header(header("Referrer-Policy", "no-referrer"));
    resp.add_header(header("X-Frame-Options", "DENY"));
    resp.add_header(header("Cross-Origin-Resource-Policy", "same-origin"));
    resp.add_header(header("Cross-Origin-Opener-Policy", "same-origin"));
    resp.add_header(csp_header());
    if let Some(e) = etag {
        resp.add_header(header("ETag", &format!("\"sha256-{e}\"")));
    }
}

fn respond_plain(request: tiny_http::Request, code: u16, msg: &'static str) {
    let mut resp = Response::from_string(msg).with_status_code(StatusCode(code));
    resp.add_header(header("Content-Type", "text/plain; charset=utf-8"));
    resp.add_header(header("Cache-Control", "no-store"));
    let _ = request.respond(resp);
}
