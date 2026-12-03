//! HTTPS (owner, 2026-12-03): the settings, loading and swapping the certificate, and whole connections (handshake,
//! HTTP, the WebSocket upgrade and who may control) over in-memory pipes, so no test here opens a socket. The
//! certificates in tests/tls/ are throwaway self-signed ones for `aetherrv.test`.

use aetherrv_core::command::{BoxFuture, Reply};
use aetherrv_core::config::Cfg;
use aetherrv_gateway::auth::{Admin, RemoteAuth};
use aetherrv_gateway::flat::Flat;
use aetherrv_gateway::tls::{self, Certs, Refresh, TlsCfg};
use aetherrv_gateway::{App, Commands, Conn, router};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};

struct NoAdmin;
impl Admin for NoAdmin {
    fn call(&self, _verb: &str, _args: Value, _t: Duration) -> BoxFuture<Result<Value, String>> {
        Box::pin(async { Ok(json!({"ok": true, "known": false})) })
    }
}

struct NoCmds;
impl Commands for NoCmds {
    fn request(&self, _d: &str, _c: &str, _v: Value, _cl: &str, _t: Duration) -> BoxFuture<Reply> {
        Box::pin(async { Reply::ok("ok") })
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/tls").join(name)
}

fn der(name: &str) -> Vec<u8> {
    use rustls::pki_types::pem::PemObject;
    CertificateDer::from_pem_file(fixture(name)).unwrap().to_vec()
}

/// `dir/cert.pem` + `dir/key.pem` from pair `n` ("a" or "b"), each written to a new file and renamed into place,
/// key first, as aetherrv-tls-cert.sh does.
fn install(dir: &Path, n: &str) {
    for (from, to) in [(format!("{n}.key"), "key.pem"), (format!("{n}.crt"), "cert.pem")] {
        let tmp = dir.join(format!(".{to}.new"));
        std::fs::copy(fixture(&from), &tmp).unwrap();
        std::fs::rename(&tmp, dir.join(to)).unwrap();
    }
}

fn certs_in(dir: &Path) -> Arc<Certs> {
    Arc::new(Certs::new(dir.join("cert.pem"), dir.join("key.pem"), tls::provider()))
}

fn served(c: &Certs) -> Option<Vec<u8>> {
    c.current().map(|k| k.cert[0].to_vec())
}

#[test]
fn https_is_on_only_with_a_port() {
    let web = |s: &str| Cfg::parse(s).unwrap();
    assert_eq!(TlsCfg::from_web(&web("host = \"127.0.0.1\"\nport = 8080")).unwrap(), None);
    assert_eq!(TlsCfg::from_web(&web("https_port = 0")).unwrap(), None);
    assert_eq!(
        TlsCfg::from_web(&web("https_port = 443")).unwrap(),
        Some(TlsCfg { addr: "0.0.0.0:443".parse().unwrap(), cert: tls::DEFAULT_CERT.into(), key: tls::DEFAULT_KEY.into() })
    );
    let t = TlsCfg::from_web(&web("https_port = 8443\nhttps_host = \"::\"\ntls_cert = \"/c.pem\"\ntls_key = \"/k.pem\"")).unwrap().unwrap();
    assert_eq!((t.addr, t.cert, t.key), ("[::]:8443".parse().unwrap(), "/c.pem".into(), "/k.pem".into()));
    assert!(TlsCfg::from_web(&web("https_port = 70000")).is_err());
    assert!(TlsCfg::from_web(&web("https_port = 443\nhttps_host = \"not an address\"")).is_err());
}

#[test]
fn a_pair_loads_only_when_the_key_is_the_certificates() {
    let p = tls::provider();
    assert!(tls::load(&fixture("a.crt"), &fixture("a.key"), &p).is_ok());
    let e = tls::load(&fixture("a.crt"), &fixture("b.key"), &p).unwrap_err();
    assert!(e.contains("a.crt with") && e.contains("b.key"), "{e}");
    assert!(tls::load(&fixture("nope.crt"), &fixture("a.key"), &p).unwrap_err().contains("nope.crt"));
    assert!(tls::load(&fixture("a.key"), &fixture("a.key"), &p).unwrap_err().contains("no certificate"));
}

#[test]
fn the_certificate_is_swapped_when_its_files_change_and_kept_when_they_go_bad() {
    let d = tempfile::tempdir().unwrap();
    let c = certs_in(d.path());
    // nothing yet: nothing served (handshakes fail), and no change is no news
    assert!(matches!(c.refresh(true), Refresh::Failed(_)));
    assert_eq!(c.refresh(false), Refresh::Unchanged);
    assert!(served(&c).is_none());

    install(d.path(), "a");
    assert_eq!(c.refresh(false), Refresh::Loaded);
    assert_eq!(served(&c), Some(der("a.crt")));
    assert_eq!(c.refresh(false), Refresh::Unchanged);

    // the renewal job renames the key, then the certificate: a look in between keeps the old pair
    std::fs::copy(fixture("b.key"), d.path().join("key.pem")).unwrap();
    assert!(matches!(c.refresh(false), Refresh::Failed(_)));
    assert_eq!(served(&c), Some(der("a.crt")));
    install(d.path(), "b");
    assert_eq!(c.refresh(false), Refresh::Loaded);
    assert_eq!(served(&c), Some(der("b.crt")));

    // a broken or missing file keeps what is served
    std::fs::write(d.path().join("cert.pem"), "not a certificate").unwrap();
    assert!(matches!(c.refresh(false), Refresh::Failed(_)));
    std::fs::remove_file(d.path().join("key.pem")).unwrap();
    assert!(matches!(c.refresh(false), Refresh::Failed(_)));
    assert_eq!(served(&c), Some(der("b.crt")));
    // SIGHUP reads them again even when unchanged
    assert!(matches!(c.refresh(true), Refresh::Failed(_)));
    install(d.path(), "a");
    assert_eq!(c.refresh(true), Refresh::Loaded);
    assert_eq!(served(&c), Some(der("a.crt")));
}

/// Takes any certificate: the tests compare what was presented themselves.
#[derive(Debug)]
struct AnyCert(Arc<rustls::crypto::CryptoProvider>);
impl rustls::client::danger::ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self, m: &[u8], c: &CertificateDer<'_>, d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self, m: &[u8], c: &CertificateDer<'_>, d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// A browser-like client: the post-quantum hybrid first, then X25519 (`groups` overrides).
fn client(groups: Option<Vec<&'static dyn rustls::crypto::SupportedKxGroup>>) -> tokio_rustls::TlsConnector {
    use rustls::crypto::aws_lc_rs::kx_group;
    let mut p = rustls::crypto::aws_lc_rs::default_provider();
    p.kx_groups = groups.unwrap_or_else(|| vec![kx_group::X25519MLKEM768, kx_group::X25519]);
    let p = Arc::new(p);
    let mut c = rustls::ClientConfig::builder_with_provider(p.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCert(p)))
        .with_no_client_auth();
    c.alpn_protocols = vec![b"http/1.1".to_vec()];
    tokio_rustls::TlsConnector::from(Arc::new(c))
}

fn app(subnets: &[String]) -> Arc<App> {
    Arc::new(App {
        flat: Arc::new(Flat::new(json!({}))),
        auth: RemoteAuth::new(Box::new(NoAdmin), subnets, "owner"),
        admin: Arc::new(NoAdmin),
        cmds: Arc::new(NoCmds),
        static_dir: "/nonexistent".into(),
        history_db: "/nonexistent/h.sqlite3".into(),
        weather_sock: "/nonexistent/weather.sock".into(),
        coalesce: Duration::from_millis(33),
        https_port: Some(443),
    })
}

/// One connection from `from` through the gateway's TLS handshake and HTTP over an in-memory pipe.
async fn connect(
    certs: Arc<Certs>, from: &str, groups: Option<Vec<&'static dyn rustls::crypto::SupportedKxGroup>>,
) -> std::io::Result<tokio_rustls::client::TlsStream<tokio::io::DuplexStream>> {
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls::server_config(certs).unwrap()));
    let (cli, srv) = tokio::io::duplex(64 * 1024);
    let conn = Conn { remote: format!("{from}:50000").parse().unwrap(), local: Some("192.0.2.1:443".parse().unwrap()) };
    let routes = router(app(&["192.0.2.0/24".into()]));
    tokio::spawn(async move {
        if let Some(t) = tls::handshake(&acceptor, srv).await {
            tls::serve_http(t, conn, routes).await;
        }
    });
    client(groups).connect(ServerName::try_from("aetherrv.test").unwrap(), cli).await
}

async fn read_until(s: &mut (impl AsyncReadExt + Unpin), done: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while !done(&buf) {
        let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut chunk)).await.expect("reply in time").unwrap();
        assert!(n > 0, "closed after {:?}", String::from_utf8_lossy(&buf));
        buf.extend_from_slice(&chunk[..n]);
    }
    buf
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

/// The first WebSocket text frame after the 101 (server frames are unmasked).
async fn ws_hello(s: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin)) -> Value {
    s.write_all(
        b"GET /ws HTTP/1.1\r\nHost: aetherrv.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
          Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
    )
    .await
    .unwrap();
    let frame_done = |b: &[u8]| {
        let Some(h) = find(b, b"\r\n\r\n") else { return false };
        let f = &b[h + 4..];
        f.len() >= 2 && f.len() >= 2 + (f[1] & 0x7f) as usize + if f[1] & 0x7f == 126 { 2 } else { 0 }
    };
    let buf = read_until(s, frame_done).await;
    let h = find(&buf, b"\r\n\r\n").unwrap();
    assert!(buf.starts_with(b"HTTP/1.1 101"), "{}", String::from_utf8_lossy(&buf[..h]));
    let f = &buf[h + 4..];
    assert_eq!(f[0], 0x81, "a final text frame");
    let (len, at) = match f[1] & 0x7f {
        126 => (u16::from_be_bytes([f[2], f[3]]) as usize, 4),
        n => (n as usize, 2),
    };
    let mut body = f[at..].to_vec();
    if body.len() < len {
        body.extend(read_until(s, |b| b.len() >= len - body.len()).await);
    }
    serde_json::from_slice(&body[..len]).unwrap()
}

#[tokio::test]
async fn a_browser_gets_tls13_with_the_post_quantum_hybrid_and_the_ui() {
    let d = tempfile::tempdir().unwrap();
    install(d.path(), "a");
    let c = certs_in(d.path());
    assert_eq!(c.refresh(false), Refresh::Loaded);
    let mut s = connect(c, "192.0.2.50", None).await.unwrap();
    let (_, st) = s.get_ref();
    assert_eq!(st.protocol_version(), Some(rustls::ProtocolVersion::TLSv1_3));
    assert_eq!(st.negotiated_key_exchange_group().map(|g| g.name()), Some(rustls::NamedGroup::X25519MLKEM768));
    assert_eq!(st.alpn_protocol(), Some(&b"http/1.1"[..]));
    assert_eq!(st.peer_certificates().map(|c| c[0].to_vec()), Some(der("a.crt")));

    s.write_all(b"GET /api/state HTTP/1.1\r\nHost: aetherrv.test\r\n\r\n").await.unwrap();
    let r = read_until(&mut s, |b| b.ends_with(b"}")).await;
    assert!(r.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&r));
}

#[tokio::test]
async fn a_client_without_the_hybrid_still_gets_x25519() {
    let d = tempfile::tempdir().unwrap();
    install(d.path(), "a");
    let c = certs_in(d.path());
    c.refresh(false);
    let s = connect(c, "192.0.2.50", Some(vec![rustls::crypto::aws_lc_rs::kx_group::X25519])).await.unwrap();
    assert_eq!(s.get_ref().1.negotiated_key_exchange_group().map(|g| g.name()), Some(rustls::NamedGroup::X25519));
}

#[tokio::test]
async fn the_websocket_upgrades_over_tls_and_control_follows_the_browsers_own_address() {
    let d = tempfile::tempdir().unwrap();
    install(d.path(), "a");
    let c = certs_in(d.path());
    c.refresh(false);
    // a control subnet: control, named by its address (not the touchscreen, as it would be behind a local proxy)
    let mut s = connect(c.clone(), "192.0.2.50", None).await.unwrap();
    assert_eq!(ws_hello(&mut s).await, json!({"type": "hello", "control": true, "who": "lan:192.0.2.50"}));
    // anywhere else: view only
    let mut s = connect(c.clone(), "198.51.100.7", None).await.unwrap();
    assert_eq!(ws_hello(&mut s).await, json!({"type": "hello", "control": false, "who": "viewer"}));
    // loopback is still the touchscreen
    let mut s = connect(c, "127.0.0.1", None).await.unwrap();
    assert_eq!(ws_hello(&mut s).await, json!({"type": "hello", "control": true, "who": "touchscreen"}));
}

#[tokio::test]
async fn no_certificate_yet_fails_the_handshake_and_a_renewal_is_served_without_a_restart() {
    let d = tempfile::tempdir().unwrap();
    let c = certs_in(d.path());
    c.refresh(true);
    assert!(connect(c.clone(), "192.0.2.50", None).await.is_err());

    install(d.path(), "a");
    c.refresh(false);
    let s = connect(c.clone(), "192.0.2.50", None).await.unwrap();
    assert_eq!(s.get_ref().1.peer_certificates().map(|x| x[0].to_vec()), Some(der("a.crt")));
    install(d.path(), "b");
    c.refresh(false);
    let s = connect(c, "192.0.2.50", None).await.unwrap();
    assert_eq!(s.get_ref().1.peer_certificates().map(|x| x[0].to_vec()), Some(der("b.crt")));
}
