use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_rustls::server::TlsStream;
use tokio_tungstenite::{
    tungstenite::{
        handshake::server::{create_response, write_response, Request},
        protocol::{Role, WebSocketConfig},
    },
    WebSocketStream,
};

type Tls = TlsStream<TcpStream>;
const LIMIT: usize = 8192;

async fn request(tls: &mut Tls) -> Result<Request> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = tls.read(&mut chunk).await?;
        ensure!(
            n > 0 && buf.len() + n <= LIMIT,
            "invalid preview HTTP header"
        );
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 48];
    let mut parsed = httparse::Request::new(&mut headers);
    let httparse::Status::Complete(size) = parsed.parse(&buf)? else {
        anyhow::bail!("incomplete HTTP header")
    };
    ensure!(
        size == buf.len() && parsed.version == Some(1) && parsed.method == Some("GET"),
        "invalid preview HTTP request"
    );
    let path = parsed.path.context("missing request target")?;
    ensure!(
        path.starts_with('/') && !path.starts_with("//"),
        "invalid request target"
    );
    let mut req = Request::builder().method("GET").uri(path).body(())?;
    for h in parsed.headers.iter() {
        let name = tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(h.name.as_bytes())?;
        ensure!(
            !req.headers().contains_key(&name),
            "duplicate preview request header"
        );
        req.headers_mut().insert(name, h.value.try_into()?);
    }
    ensure!(
        !req.headers().contains_key("transfer-encoding")
            && req.headers().get("content-length").is_none_or(|v| v == "0"),
        "preview GET cannot contain a body"
    );
    Ok(req)
}
async fn reply(tls: &mut Tls, status: &str, mime: &str, body: &[u8], state: &State) -> Result<()> {
    let ws = state.origin.replacen("https://", "wss://", 1);
    let head=format!("HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self' {ws}; media-src 'self' blob:; img-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'\r\nPermissions-Policy: camera=(), microphone=(), display-capture=(), geolocation=()\r\nConnection: close\r\n\r\n",body.len());
    timeout(Duration::from_secs(4), async {
        tls.write_all(head.as_bytes()).await?;
        tls.write_all(body).await?;
        tls.shutdown().await
    })
    .await??;
    Ok(())
}
pub(super) async fn handle(
    mut tls: Tls,
    local: SocketAddr,
    peer: SocketAddr,
    state: Arc<State>,
    stop: watch::Receiver<bool>,
) -> Result<bool> {
    let request = match timeout(Duration::from_secs(5), request(&mut tls)).await {
        Ok(Ok(request)) => request,
        _ => {
            reply(
                &mut tls,
                "400 Bad Request",
                "text/plain",
                b"Bad request",
                &state,
            )
            .await?;
            return Ok(false);
        }
    };
    let headers = request.headers();
    let origin = headers.get("origin").and_then(|v| v.to_str().ok());
    if !headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|h| h.eq_ignore_ascii_case(&state.authority))
        || headers.contains_key("origin") && origin != Some(&state.origin)
    {
        reply(
            &mut tls,
            "403 Forbidden",
            "text/plain",
            b"Forbidden",
            &state,
        )
        .await?;
        return Ok(false);
    }
    match request.uri().path_and_query().map(|p| p.as_str()) {
        Some("/v1/browser") => {
            if origin != Some(&state.origin) {
                reply(
                    &mut tls,
                    "403 Forbidden",
                    "text/plain",
                    b"Forbidden",
                    &state,
                )
                .await?;
                return Ok(false);
            }
            let response = create_response(&request)?;
            ensure!(
                headers
                    .get("sec-websocket-key")
                    .and_then(|v| STANDARD.decode(v.as_bytes()).ok())
                    .is_some_and(|v| v.len() == 16),
                "invalid websocket key"
            );
            let mut hdr = Vec::new();
            write_response(&mut hdr, &response)?;
            timeout(Duration::from_secs(4), tls.write_all(&hdr)).await??;
            let config = WebSocketConfig {
                max_frame_size: Some(72 * 1024),
                max_message_size: Some(72 * 1024),
                ..Default::default()
            };
            let ws = WebSocketStream::from_raw_socket(tls, Role::Server, Some(config)).await;
            session::run(ws, local.ip(), peer.ip(), state, stop).await
        }
        other => {
            let (status, mime, body): (_, _, &[u8]) = match other {
                Some("/") => (
                    "200 OK",
                    "text/html; charset=utf-8",
                    include_bytes!("../../web_client/index.html"),
                ),
                Some("/app.js") => (
                    "200 OK",
                    "text/javascript; charset=utf-8",
                    include_bytes!("../../web_client/app.js"),
                ),
                Some("/style.css") => (
                    "200 OK",
                    "text/css; charset=utf-8",
                    include_bytes!("../../web_client/style.css"),
                ),
                _ => ("404 Not Found", "text/plain", b"Not found"),
            };
            reply(&mut tls, status, mime, body, &state).await?;
            Ok(false)
        }
    }
}
