//! Optional account management on a separate, loopback-only listener.
use super::{account, State};
use anyhow::{ensure, Context, Result};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use std::{
    convert::Infallible,
    io::Read,
    net::{IpAddr, SocketAddr},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::net::{TcpListener, TcpStream};

const MAX_REQUEST: usize = 16 * 1024;
const CONTENT_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'";

pub(super) fn bind(address: SocketAddr) -> Result<TcpListener> {
    ensure!(
        address.ip().is_loopback() && address.port() != 0,
        "the admin web listener requires a loopback address and nonzero TCP port"
    );
    let socket = crate::listen_socket::tcp(address).context("cannot bind admin web listener")?;
    tracing::info!(%address, "local account administration listening");
    Ok(socket)
}

pub(super) async fn serve(
    stream: TcpStream,
    peer: IpAddr,
    access: Arc<account::Service>,
    state: State,
) {
    if !peer.is_loopback() {
        return;
    }
    let handler = service_fn(|req| {
        let access = access.clone();
        let state = state.clone();
        async move { Ok::<_, Infallible>(handle(req, access, state, peer).await) }
    });
    let mut http = http1::Builder::new();
    http.keep_alive(false).max_buf_size(MAX_REQUEST);
    let connection = http.serve_connection(TokioIo::new(stream), handler);
    let _ = tokio::time::timeout(Duration::from_secs(18), connection).await;
}

fn single_header<B>(request: &Request<B>, key: header::HeaderName) -> Option<&str> {
    let mut values = request.headers().get_all(key).iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

fn local_authority<B>(request: &Request<B>) -> Option<&str> {
    let value = single_header(request, header::HOST)?;
    if request.uri().authority().is_some() || request.uri().query().is_some() || value.contains('@')
    {
        return None;
    }
    let authority = value.parse::<hyper::http::uri::Authority>().ok()?;
    let host = authority.host();
    let local = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    (local && (value == host || authority.port_u16().is_some_and(|port| port != 0)))
        .then_some(value)
}

fn same_origin_json<B>(request: &Request<B>, authority: &str) -> bool {
    single_header(request, header::ORIGIN)
        .is_some_and(|value| value.strip_prefix("http://") == Some(authority))
        && single_header(request, header::CONTENT_TYPE) == Some("application/json")
}

fn response(
    status: StatusCode,
    mime: &'static str,
    body: impl Into<Bytes>,
) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_SECURITY_POLICY, CONTENT_POLICY)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header("cross-origin-resource-policy", "same-origin")
        .body(Full::new(body.into()))
        .expect("fixed HTTP response headers")
}

fn json(status: StatusCode, body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    response(status, "application/json; charset=utf-8", body)
}

fn error(status: StatusCode, code: String) -> Response<Full<Bytes>> {
    // Only public fixed error codes reach the loopback admin browser.
    json(
        status,
        serde_json::json!({"type":"error", "code":code}).to_string(),
    )
}

fn version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        let revision = (|| {
            let metadata = std::env::current_exe().ok()?.with_file_name("version.json");
            let mut bytes = Vec::new();
            std::fs::File::open(metadata)
                .ok()?
                .take(MAX_REQUEST as u64)
                .read_to_end(&mut bytes)
                .ok()?;
            let manifest: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
            let sha = manifest["source_commit"].as_str()?;
            (sha.len() == 40
                && sha
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)))
            .then(|| sha.to_owned())
        })();
        serde_json::json!({"version": env!("CARGO_PKG_VERSION"), "revision": revision}).to_string()
    })
}

async fn handle(
    request: Request<Incoming>,
    access: Arc<account::Service>,
    state: State,
    peer: IpAddr,
) -> Response<Full<Bytes>> {
    let Some(authority) = local_authority(&request) else {
        return error(StatusCode::FORBIDDEN, "invalid_admin_host".into());
    };
    match (request.method(), request.uri().path()) {
        (&Method::GET, "/") => response(
            StatusCode::OK,
            "text/html; charset=utf-8",
            include_str!("admin_web/index.html"),
        ),
        (&Method::GET, "/style.css") => response(
            StatusCode::OK,
            "text/css; charset=utf-8",
            include_str!("admin_web/style.css"),
        ),
        (&Method::GET, "/app.js") => response(
            StatusCode::OK,
            "text/javascript; charset=utf-8",
            include_str!("admin_web/app.js"),
        ),
        (&Method::GET, "/api/version") => json(StatusCode::OK, version()),
        (&Method::POST, "/api/manage") if same_origin_json(&request, authority) => {
            let Ok(body) = Limited::new(request.into_body(), MAX_REQUEST)
                .collect()
                .await
            else {
                return error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "account_request_too_large".into(),
                );
            };
            let Ok(control) = serde_json::from_slice(&body.to_bytes()) else {
                return error(StatusCode::BAD_REQUEST, "invalid_account_request".into());
            };
            match access.web_manage(control, peer, &state).await {
                Ok(result) => match serde_json::to_vec(&result) {
                    Ok(payload) => json(StatusCode::OK, payload),
                    Err(_) => error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "account_request_denied".into(),
                    ),
                },
                Err(err) => {
                    let code = account::public_error(&err);
                    let status = match code.as_str() {
                        "account_credentials_invalid" => StatusCode::UNAUTHORIZED,
                        "administrator_required" => StatusCode::FORBIDDEN,
                        "rate_limited" | "account_server_busy" => StatusCode::TOO_MANY_REQUESTS,
                        _ => StatusCode::BAD_REQUEST,
                    };
                    error(status, code)
                }
            }
        }
        (&Method::POST, "/api/manage") => {
            error(StatusCode::FORBIDDEN, "invalid_admin_origin".into())
        }
        _ => error(StatusCode::NOT_FOUND, "not_found".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_http_accepts_only_local_host_and_a_unique_matching_json_origin() {
        let mut request = Request::post("/api/manage")
            .header(header::HOST, "127.0.0.1:9460")
            .header(header::ORIGIN, "http://127.0.0.1:9460")
            .header(header::CONTENT_TYPE, "application/json")
            .body(())
            .unwrap();
        assert!(same_origin_json(
            &request,
            local_authority(&request).unwrap()
        ));
        request
            .headers_mut()
            .append(header::ORIGIN, "http://127.0.0.1:9460".parse().unwrap());
        assert!(!same_origin_json(
            &request,
            local_authority(&request).unwrap()
        ));
        for value in [
            "example.test:9460",
            "evil.test@127.0.0.1:9460",
            "127.0.0.1:0",
            "127.0.0.1:65536",
            "[::]:9460",
        ] {
            request
                .headers_mut()
                .insert(header::HOST, value.parse().unwrap());
            assert!(local_authority(&request).is_none());
        }
        request
            .headers_mut()
            .insert(header::HOST, "[::1]:9460".parse().unwrap());
        assert_eq!(local_authority(&request), Some("[::1]:9460"));
        request
            .headers_mut()
            .insert(header::HOST, "127.0.0.1".parse().unwrap());
        assert_eq!(local_authority(&request), Some("127.0.0.1"));
        *request.uri_mut() = "http://127.0.0.1:9460/api/manage".parse().unwrap();
        assert!(local_authority(&request).is_none());
    }

    #[test]
    fn admin_cannot_bind_a_nonlocal_address() {
        assert!(bind("0.0.0.0:9460".parse().unwrap()).is_err());
        assert!(bind("[::]:9460".parse().unwrap()).is_err());
    }
}
