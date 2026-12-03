//! HTTPS for every browser but the touchscreen's (owner, 2026-12-03). The gateway terminates TLS itself, so
//! `RemoteAuth` still sees each browser's own address: behind a proxy on this box every browser would arrive from
//! loopback and be taken for the touchscreen.
//!
//! The certificate is this console's own Tailscale one (`tailscale cert`), which the root job
//! `aetherrv-tls-cert.timer` copies to `[web] tls_cert` / `tls_key`. The files are re-read when they change (looked
//! at every minute) or on SIGHUP (`systemctl reload aetherrv-gateway`), never needing a restart. TLS 1.3 only,
//! HTTP/1.1 (the WebSocket upgrades over it), and rustls's default key exchange groups, which include the
//! X25519MLKEM768 hybrid; rustls takes the client's order, and browsers offer the hybrid first.
//!
//! Nothing here can stop the plain listener the touchscreen uses: no certificate yet, a bad one or a failed bind is
//! logged and retried while the rest of the gateway carries on.

use crate::Conn;
use aetherrv_core::config::Cfg;
use axum::Router;
use axum::extract::ConnectInfo;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::rustls;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;
use tokio_rustls::{TlsAcceptor, server::TlsStream};

/// A client must finish its handshake within this.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the certificate files are looked at.
pub const POLL: Duration = Duration::from_secs(60);
/// Handshakes in progress at once; connections beyond these are dropped until one finishes.
const MAX_HANDSHAKES: usize = 64;

pub const DEFAULT_CERT: &str = "/etc/aetherrv/tls/cert.pem";
pub const DEFAULT_KEY: &str = "/etc/aetherrv/tls/key.pem";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsCfg {
    pub addr: SocketAddr,
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl TlsCfg {
    /// From `[web]`: `https_port` turns HTTPS on (absent or 0: off); `https_host` (default 0.0.0.0), `tls_cert`,
    /// `tls_key`.
    pub fn from_web(web: &Cfg) -> anyhow::Result<Option<TlsCfg>> {
        let port = web.i64("https_port", 0);
        if port == 0 {
            return Ok(None);
        }
        let port = u16::try_from(port).map_err(|_| anyhow::anyhow!("[web] https_port {port} is not a port"))?;
        let host = web.str("https_host", "0.0.0.0");
        let ip: std::net::IpAddr =
            host.trim_matches(['[', ']']).parse().map_err(|_| anyhow::anyhow!("[web] https_host {host:?} is not an address"))?;
        let addr = SocketAddr::new(ip, port);
        Ok(Some(TlsCfg { addr, cert: web.str("tls_cert", DEFAULT_CERT).into(), key: web.str("tls_key", DEFAULT_KEY).into() }))
    }
}

/// What a file looked like: modified, length, inode (`None`: missing or unreadable).
type Stamp = Option<(SystemTime, u64, u64)>;

fn stamp(p: &Path) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(p).ok()?;
    Some((m.modified().ok()?, m.len(), m.ino()))
}

/// The certificate and key from PEM files; refused unless the key is the certificate's.
pub fn load(cert: &Path, key: &Path, provider: &CryptoProvider) -> Result<CertifiedKey, String> {
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .and_then(|it| it.collect::<Result<_, _>>())
        .map_err(|e| format!("{}: {e}", cert.display()))?;
    if chain.is_empty() {
        return Err(format!("{}: no certificate in it", cert.display()));
    }
    let k = PrivateKeyDer::from_pem_file(key).map_err(|e| format!("{}: {e}", key.display()))?;
    CertifiedKey::from_der(chain, k, provider).map_err(|e| format!("{} with {}: {e}", cert.display(), key.display()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refresh {
    /// The files are as they were last looked at.
    Unchanged,
    Loaded,
    /// Not loaded; whatever was served before still is.
    Failed(String),
}

/// The certificate the HTTPS listener serves, swapped in place when its files change.
#[derive(Debug)]
pub struct Certs {
    cert: PathBuf,
    key: PathBuf,
    provider: Arc<CryptoProvider>,
    current: RwLock<Option<Arc<CertifiedKey>>>,
    seen: Mutex<Option<(Stamp, Stamp)>>,
}

impl Certs {
    pub fn new(cert: PathBuf, key: PathBuf, provider: Arc<CryptoProvider>) -> Certs {
        Certs { cert, key, provider, current: RwLock::new(None), seen: Mutex::new(None) }
    }

    pub fn current(&self) -> Option<Arc<CertifiedKey>> {
        self.current.read().unwrap().clone()
    }

    /// Re-read the files if they changed since the last look, or always when `force`. A missing, unreadable or
    /// mismatched pair keeps what is served now (the job renames the key, then the certificate: a look between the
    /// two sees a mismatch, and the next look the pair).
    pub fn refresh(&self, force: bool) -> Refresh {
        let now = (stamp(&self.cert), stamp(&self.key));
        {
            let mut seen = self.seen.lock().unwrap();
            if !force && seen.as_ref() == Some(&now) {
                return Refresh::Unchanged;
            }
            *seen = Some(now);
        }
        match load(&self.cert, &self.key, &self.provider) {
            Ok(ck) => {
                *self.current.write().unwrap() = Some(Arc::new(ck));
                Refresh::Loaded
            }
            Err(e) => Refresh::Failed(e),
        }
    }
}

impl ResolvesServerCert for Certs {
    /// The one certificate, whatever name the client asked for; none yet fails the handshake.
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.current()
    }
}

/// aws-lc-rs with rustls's default groups (X25519MLKEM768, X25519, P-256, P-384).
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

pub fn server_config(certs: Arc<Certs>) -> Result<rustls::ServerConfig, rustls::Error> {
    let provider = certs.provider.clone();
    let mut c = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(certs);
    // HTTP/1.1 only: the WebSocket upgrades over it, and the UI needs nothing from HTTP/2
    c.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(c)
}

/// The TLS handshake, bounded by `HANDSHAKE_TIMEOUT`.
pub async fn handshake<IO>(acceptor: &TlsAcceptor, io: IO) -> Option<TlsStream<IO>>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(io)).await.ok()?.ok()
}

/// HTTP/1.1 (with upgrades, for `/ws`) over an established TLS stream, the TCP connection's addresses handed to the
/// handlers as they are on the plain listener.
pub async fn serve_http<IO>(tls: TlsStream<IO>, conn: Conn, app: Router)
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let svc = hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
        req.extensions_mut().insert(ConnectInfo(conn));
        tower::ServiceExt::oneshot(app.clone(), req)
    });
    let r = hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(Duration::from_secs(30))
        .serve_connection(hyper_util::rt::TokioIo::new(tls), svc)
        .with_upgrades()
        .await;
    if let Err(e) = r {
        tracing::debug!("https {}: {e}", conn.remote);
    }
}

/// Accept, handshake (each in its own task, so a stalled client holds up no one) and serve.
pub async fn serve(l: tokio::net::TcpListener, acceptor: TlsAcceptor, app: Router) {
    let gate = Arc::new(tokio::sync::Semaphore::new(MAX_HANDSHAKES));
    loop {
        let (tcp, remote) = match l.accept().await {
            Ok(x) => x,
            Err(e) => {
                tracing::debug!("https accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(permit) = gate.clone().try_acquire_owned() else { continue };
        let conn = Conn { remote, local: tcp.local_addr().ok() };
        let (acceptor, app) = (acceptor.clone(), app.clone());
        tokio::spawn(async move {
            let tls = handshake(&acceptor, tcp).await;
            drop(permit);
            if let Some(tls) = tls {
                serve_http(tls, conn, app).await;
            }
        });
    }
}

fn report(r: &Refresh, cfg: &TlsCfg, had: bool) {
    match r {
        Refresh::Unchanged => {}
        Refresh::Loaded => tracing::info!("https: certificate loaded from {}", cfg.cert.display()),
        Refresh::Failed(e) if had => tracing::warn!("https: {e}; still serving the certificate loaded before"),
        Refresh::Failed(e) => tracing::warn!("https: no certificate yet ({e}): HTTPS handshakes fail until aetherrv-tls-cert writes one"),
    }
}

/// Keep the certificate current: every `POLL`, and at once on SIGHUP.
async fn watch(certs: Arc<Certs>, cfg: TlsCfg) {
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .inspect_err(|e| tracing::warn!("https: no SIGHUP reload ({e}); the files are still looked at every minute"))
        .ok();
    let mut tick = tokio::time::interval(POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    loop {
        let force = tokio::select! {
            _ = tick.tick() => false,
            Some(()) = async { match hup.as_mut() { Some(h) => h.recv().await, None => std::future::pending().await } } => true,
        };
        let had = certs.current().is_some();
        report(&certs.refresh(force), &cfg, had);
    }
}

/// Bind `cfg.addr`, retrying every 30 s (warning once), then serve.
async fn listen(acceptor: TlsAcceptor, cfg: TlsCfg, app: Router) {
    let mut warned = false;
    let l = loop {
        match tokio::net::TcpListener::bind(cfg.addr).await {
            Ok(l) => break l,
            Err(e) => {
                if !warned {
                    tracing::warn!("https: can't listen on {}: {e}; trying again every 30 s", cfg.addr);
                    warned = true;
                }
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    };
    tracing::info!("https on {}", cfg.addr);
    serve(l, acceptor, app).await
}

/// HTTPS beside the plain listener: load the certificate, keep it current, bind and serve, all in the background.
pub fn spawn(cfg: TlsCfg, app: Router) -> anyhow::Result<Arc<Certs>> {
    let certs = Arc::new(Certs::new(cfg.cert.clone(), cfg.key.clone(), provider()));
    report(&certs.refresh(true), &cfg, false);
    let acceptor = TlsAcceptor::from(Arc::new(server_config(certs.clone())?));
    tokio::spawn(watch(certs.clone(), cfg.clone()));
    tokio::spawn(listen(acceptor, cfg, app));
    Ok(certs)
}
