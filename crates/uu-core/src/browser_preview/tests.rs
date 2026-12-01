use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_rustls::{client::TlsStream, TlsConnector};
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, Message},
    WebSocketStream,
};

struct Fixture {
    _root: tempfile::TempDir,
    address: SocketAddr,
    origin: String,
    client: TlsConnector,
    code: Zeroizing<String>,
    stop: watch::Sender<bool>,
    running: tokio::task::JoinHandle<Result<()>>,
}
impl Fixture {
    async fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let certificate = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
        let pem = root.path().join("cert.pem");
        let key = root.path().join("key.pem");
        std::fs::write(&pem, certificate.cert.pem())?;
        std::fs::write(&key, certificate.key_pair.serialize_pem())?;
        let (server, code) = Preview::bind(Config {
            source: Source::Synthetic,
            bind: "127.0.0.1:0".parse()?,
            origin: None,
            certificate: pem,
            private_key: key,
            code_lifetime: Duration::from_secs(20),
            session_limit: Duration::from_secs(10),
        })
        .await?;
        let address = server.listener.local_addr()?;
        let origin = server.origin().to_owned();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate.cert.der().clone())?;
        let client = TlsConnector::from(Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        ));
        let (stop, rx) = watch::channel(false);
        let running = tokio::spawn(server.serve(rx));
        Ok(Self {
            _root: root,
            address,
            origin,
            client,
            code,
            stop,
            running,
        })
    }
    async fn tls(&self) -> Result<TlsStream<TcpStream>> {
        Ok(self
            .client
            .connect(
                self.address.ip().into(),
                TcpStream::connect(self.address).await?,
            )
            .await?)
    }
    async fn ws(&self, origin: Option<&str>) -> Result<WebSocketStream<TlsStream<TcpStream>>> {
        let mut request = format!("wss://{}/v1/browser", self.address).into_client_request()?;
        if let Some(value) = origin {
            request.headers_mut().insert("Origin", value.parse()?);
        }
        Ok(tokio_tungstenite::client_async(request, self.tls().await?)
            .await?
            .0)
    }
    async fn http(&self, path: &str, headers: &str) -> Result<String> {
        let mut tls = self.tls().await?;
        tls.write_all(format!("GET {path} HTTP/1.1\r\n{headers}\r\n\r\n").as_bytes())
            .await?;
        let mut result = Vec::new();
        tls.read_to_end(&mut result).await?;
        Ok(String::from_utf8(result)?)
    }
}
async fn exchange(
    ws: &mut WebSocketStream<TlsStream<TcpStream>>,
    value: serde_json::Value,
) -> Result<serde_json::Value> {
    ws.send(Message::Text(value.to_string().into())).await?;
    Ok(serde_json::from_str(
        timeout(Duration::from_secs(3), ws.next())
            .await?
            .context("closed")??
            .to_text()?,
    )?)
}
#[tokio::test]
async fn https_serves_only_its_assets_and_rejects_foreign_or_ambiguous_authorities() -> Result<()> {
    let f = Fixture::new().await?;
    let host = format!("Host: {}", f.address);
    for path in ["/", "/app.js", "/style.css"] {
        let response = f.http(path, &host).await?;
        ensure!(
            response.starts_with("HTTP/1.1 200") && response.contains("Cache-Control: no-store")
        );
        ensure!(!response.contains(f.code.as_str()));
    }
    assert!(f
        .http("/?target=other", &host)
        .await?
        .starts_with("HTTP/1.1 404"));
    assert!(f
        .http("/", "Host: wrong.test")
        .await?
        .starts_with("HTTP/1.1 403"));
    assert!(f
        .http("/", &format!("{host}\r\n{host}"))
        .await?
        .starts_with("HTTP/1.1 400"));
    assert!(f.ws(None).await.is_err());
    assert!(f.ws(Some("https://other.invalid")).await.is_err());
    f.stop.send_replace(true);
    f.running.await??;
    Ok(())
}
#[tokio::test]
async fn preauth_offer_cannot_start_media_and_only_one_claimant_can_proceed() -> Result<()> {
    let f = Fixture::new().await?;
    let mut before = f.ws(Some(&f.origin)).await?;
    let response = exchange(
        &mut before,
        serde_json::json!({"v":1,"type":"offer","sdp":{"type":"offer","sdp":"x"}}),
    )
    .await?;
    assert_eq!(response["code"], "unauthorized");
    let mut left = f.ws(Some(&f.origin)).await?;
    let mut right = f.ws(Some(&f.origin)).await?;
    let claim = serde_json::json!({"v":1,"type":"authenticate","code":f.code.as_str()});
    let (a, b) = tokio::try_join!(
        exchange(&mut left, claim.clone()),
        exchange(&mut right, claim)
    )?;
    let winner = if a["type"] == "ready" {
        assert_eq!(a["source"], "synthetic");
        assert_eq!(b["code"], "unauthorized");
        &mut left
    } else {
        assert_eq!(a["code"], "unauthorized");
        assert_eq!(b["type"], "ready");
        assert_eq!(b["source"], "synthetic");
        &mut right
    };
    assert_eq!(
        exchange(
            winner,
            serde_json::json!({"type":"offer","v":1,"sdp":{"type":"offer","sdp":"not SDP"}})
        )
        .await?["code"],
        "invalid_offer"
    );
    timeout(Duration::from_secs(4), f.running).await???;
    Ok(())
}
#[test]
fn expired_grant_never_authenticates() {
    let code = "ab".repeat(32);
    let grant = Grant {
        digest: Mutex::new(Some(Sha256::digest(code.as_bytes()).into())),
        until: Instant::now(),
    };
    assert!(!grant.consume(&code));
}

const SDP: &str = concat!(
    "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n",
    "m=video 9 UDP/TLS/RTP/SAVPF 104 103\r\nc=IN IP4 0.0.0.0\r\n",
    "a=rtpmap:104 VP8/90000\r\na=rtpmap:103 H264/90000\r\n",
    "a=fmtp:103 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n",
    "a=recvonly\r\na=rtcp-mux\r\n",
    "a=candidate:one 1 udp 200 fixture.local 39111 typ host\r\n",
    "a=candidate:two 1 tcp 100 192.0.2.2 9 typ host tcptype active\r\n",
);
#[test]
fn browser_mapped_names_are_pinned_to_the_tls_peer_and_codecs_narrowed() {
    let peer = "192.0.2.7".parse().unwrap();
    let accepted = offer::normalize(SDP.into(), peer).unwrap();
    assert!(accepted.sdp.contains("UDP/TLS/RTP/SAVPF 103\r\n"));
    assert!(accepted
        .sdp
        .contains("a=candidate:one 1 udp 200 192.0.2.7 39111 typ host"));
    for unsupported in ["VP8", ".local", "192.0.2.2"] {
        assert!(!accepted.sdp.contains(unsupported));
    }
    let third_party = SDP.replace("fixture.local", "203.0.113.5");
    let approved = offer::normalize(third_party, peer).unwrap();
    assert!(!approved.sdp.contains("203.0.113.5"));
}
#[test]
fn unsupported_media_and_native_extensions_are_rejected_before_capture() {
    let peer = "127.0.0.1".parse().unwrap();
    for input in [
        SDP.replace("recvonly", "sendrecv"),
        SDP.replace("42001f", "64001f"),
        SDP.replace("mode=1", "mode=0"),
        SDP.replace("mode=1", "mode=1;packetization-mode=0"),
        SDP.replace("fixture.local", "remote.example"),
        SDP.replace("one 1 udp", "one 1 tcp"),
        format!("{SDP}m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n"),
        format!("{SDP}a=x-eclipse-clipboard:png1-8m\r\n"),
        format!("{SDP}a=sendonly\r\n"),
    ] {
        assert!(offer::normalize(input, peer).is_err());
    }
}
