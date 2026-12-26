use crate::wavelog::RadioData;
use futures_util::{SinkExt, StreamExt};
use log::{debug, info, warn};
use rcgen::generate_simple_self_signed;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use serde::Deserialize;
use serde_json::json;
use std::fs;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

/// Configuration for the WebSocket server.
///
/// The entire `[websocket]` section is optional in `config.toml`.  When absent,
/// all fields take their defaults and the server starts automatically on
/// `127.0.0.1:54323` using a persistent self-signed TLS certificate.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct WsSettings {
    /// Interface to bind on.  Defaults to `127.0.0.1`.
    pub host: Option<String>,
    /// TCP port to listen on.  Defaults to `54323` — the port Wavelog's
    /// `cat.js` connects to (`wss://127.0.0.1:54323/`).
    pub port: Option<u16>,
    /// Path to a PEM-encoded TLS certificate.  Must be set together with
    /// `tls_key`.  When both are absent a self-signed certificate is
    /// generated and saved in the wlrigctl config directory so it survives
    /// restarts.  Use `mkcert` to generate a browser-trusted cert — see
    /// `example.toml` for instructions.
    pub tls_cert: Option<String>,
    /// Path to a PEM-encoded private key (PKCS#8 or RSA).
    pub tls_key: Option<String>,
}

impl WsSettings {
    pub fn bind_addr(&self) -> SocketAddr {
        let host = self.host.as_deref().unwrap_or("127.0.0.1");
        let port = self.port.unwrap_or(54323);
        format!("{host}:{port}")
            .parse()
            .unwrap_or_else(|_| "127.0.0.1:54323".parse().unwrap())
    }
}

// ── TLS helpers ──────────────────────────────────────────────────────────────

/// Build a [`TlsAcceptor`] that presents `cert_chain` and signs with `key`.
///
/// The crypto provider is named explicitly rather than taken from rustls's
/// process-wide default; it is the same one `rcgen` and `reqwest` use.
fn build_tls_acceptor(
    cert_chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> io::Result<TlsAcceptor> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(cert_chain, key)
        .map_err(io::Error::other)?;

    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Build a [`TlsAcceptor`] from PEM files provided by the user.
fn load_tls_acceptor(cert_path: &str, key_path: &str) -> io::Result<TlsAcceptor> {
    let cert_chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .map_err(io::Error::other)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;

    let key = PrivateKeyDer::from_pem_file(key_path).map_err(io::Error::other)?;

    build_tls_acceptor(cert_chain, key)
}

/// Build a [`TlsAcceptor`] directly from DER-encoded cert and key bytes.
fn tls_acceptor_from_der(cert_der: Vec<u8>, key_der: Vec<u8>) -> io::Result<TlsAcceptor> {
    build_tls_acceptor(
        vec![CertificateDer::from(cert_der)],
        PrivatePkcs8KeyDer::from(key_der).into(),
    )
}

/// Permission bits for the private key file: owner read/write, nobody else.
const PRIVATE_KEY_MODE: u32 = 0o600;

/// Write `key_pem` to `path`, readable only by the owner.
///
/// `mode()` applies only when the file is created, so there is no moment at
/// which a new key is readable by others.  A file that already exists keeps
/// its old permissions, so they are tightened before the key is written.
fn write_private_key(path: &Path, key_pem: &str) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(PRIVATE_KEY_MODE)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(PRIVATE_KEY_MODE))?;
    file.write_all(key_pem.as_bytes())
}

/// Return a [`TlsAcceptor`] backed by a self-signed certificate that is
/// **saved to `config_dir`** so it persists across daemon restarts.
///
/// On first run the cert is generated and written to
/// `config_dir/ws-cert.pem` + `config_dir/ws-key.pem`.  On subsequent
/// runs the saved files are loaded.  If the saved files are corrupt they
/// are regenerated.
///
/// Because the certificate is stable across restarts, the browser only
/// needs to accept the one-time security exception once.  Users who want
/// to avoid the exception entirely should use `mkcert` (see `example.toml`).
fn persistent_self_signed_acceptor(config_dir: &Path, addr: SocketAddr) -> io::Result<TlsAcceptor> {
    let cert_path = config_dir.join("ws-cert.pem");
    let key_path = config_dir.join("ws-key.pem");

    if cert_path.exists() && key_path.exists() {
        // Earlier versions saved the key with the umask's default permissions.
        if let Err(e) = fs::set_permissions(&key_path, fs::Permissions::from_mode(PRIVATE_KEY_MODE))
        {
            warn!(
                "WebSocket TLS: could not restrict permissions on {}: {e}",
                key_path.display()
            );
        }

        let cert_str = cert_path.to_str().unwrap_or("");
        let key_str = key_path.to_str().unwrap_or("");
        match load_tls_acceptor(cert_str, key_str) {
            Ok(a) => {
                info!(
                    "WebSocket TLS: loaded saved certificate from {}",
                    cert_path.display()
                );
                return Ok(a);
            }
            Err(e) => warn!("WebSocket TLS: saved cert/key invalid ({e}), regenerating"),
        }
    }

    let sans = vec!["127.0.0.1".to_string(), "localhost".to_string()];
    let certified = generate_simple_self_signed(sans).map_err(io::Error::other)?;

    let cert_der = certified.cert.der().to_vec();
    let key_der = certified.signing_key.serialize_der();
    let cert_pem = certified.cert.pem();
    let key_pem = certified.signing_key.serialize_pem();

    fs::create_dir_all(config_dir)?;
    fs::write(&cert_path, cert_pem)?;
    write_private_key(&key_path, &key_pem)?;
    info!(
        "WebSocket TLS: generated self-signed certificate, saved to {}",
        cert_path.display()
    );
    // eprintln! bypasses the logging system so this is always visible,
    // even when RUST_LOG is unset (the normal case for a systemd service).
    eprintln!(
        "\nwlrigctl: WebSocket TLS certificate generated for the first time.\n\
         \n\
         To allow Wavelog to connect, open this URL in your browser ONCE\n\
         and click  Advanced → Proceed:\n\
         \n\
             https://{addr}/\n\
         \n\
         You will not be asked again (certificate is saved to\n\
         {}).\n",
        cert_path.display()
    );

    tls_acceptor_from_der(cert_der, key_der)
}

// ── Per-client handler ────────────────────────────────────────────────────────

fn radio_status_msg(data: &RadioData) -> Message {
    let msg = json!({
        "type":      "radio_status",
        "frequency": data.frequency.parse::<u64>().unwrap_or(0),
        "mode":      data.mode,
        "power":     data.power.parse::<f32>().unwrap_or(0.0),
        "radio":     data.radio,
        "timestamp": std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0),
    });
    Message::Text(msg.to_string().into())
}

async fn handle_client(
    stream: TcpStream,
    peer: SocketAddr,
    mut rx: watch::Receiver<Option<Arc<RadioData>>>,
    token: CancellationToken,
    acceptor: TlsAcceptor,
) {
    let tls_stream = match acceptor.accept(stream).await {
        Ok(s) => s,
        Err(e) => {
            warn!("TLS handshake failed for {peer}: {e}");
            return;
        }
    };

    let ws_stream = match tokio_tungstenite::accept_async(tls_stream).await {
        Ok(ws) => ws,
        Err(e) => {
            warn!("WebSocket handshake failed for {peer}: {e}");
            return;
        }
    };
    info!("WebSocket client connected: {peer}");

    let (mut sink, mut source) = ws_stream.split();

    // Push current rig state immediately on connect so the client does not
    // have to wait for the next poll cycle to see anything.
    let initial = rx.borrow_and_update().clone();
    if let Some(ref data) = initial {
        if sink.send(radio_status_msg(data)).await.is_err() {
            info!("WebSocket client disconnected: {peer}");
            return;
        }
    }

    loop {
        tokio::select! {
            _ = token.cancelled() => {
                debug!("WebSocket handler for {peer}: shutdown");
                break;
            }
            frame = source.next() => {
                match frame {
                    None | Some(Err(_)) => {
                        debug!("WebSocket client {peer} disconnected");
                        break;
                    }
                    Some(Ok(_)) => {}
                }
            }
            result = rx.changed() => {
                if result.is_err() {
                    break; // sender dropped (daemon shutting down)
                }
                let data = match rx.borrow_and_update().clone() {
                    Some(d) => d,
                    None => continue,
                };
                if sink.send(radio_status_msg(&data)).await.is_err() {
                    debug!("WebSocket send to {peer} failed; closing");
                    break;
                }
            }
        }
    }

    info!("WebSocket client disconnected: {peer}");
}

// ── Public entry point ────────────────────────────────────────────────────────

/// Spawn the WSS server.
///
/// `config_dir` is the application's XDG config directory
/// (`~/.config/wlrigctl`).  The auto-generated self-signed certificate is
/// stored there so it persists across restarts.
pub fn ws_thread(
    settings: WsSettings,
    config_dir: PathBuf,
    ws_rx: watch::Receiver<Option<Arc<RadioData>>>,
    token: CancellationToken,
) {
    let addr = settings.bind_addr();

    let acceptor = match (settings.tls_cert.as_deref(), settings.tls_key.as_deref()) {
        (Some(cert), Some(key)) => match load_tls_acceptor(cert, key) {
            Ok(a) => {
                info!("WebSocket TLS: loaded cert from {cert}");
                a
            }
            Err(e) => {
                warn!("WebSocket TLS: failed to load cert/key: {e}; WebSocket server disabled");
                return;
            }
        },
        (None, None) => match persistent_self_signed_acceptor(&config_dir, addr) {
            Ok(a) => a,
            Err(e) => {
                warn!("WebSocket TLS: cert setup failed: {e}; WebSocket server disabled");
                return;
            }
        },
        _ => {
            warn!("WebSocket config: tls_cert and tls_key must both be set or both absent; WebSocket server disabled");
            return;
        }
    };

    tokio::task::spawn(async move {
        let listener = match TcpListener::bind(addr).await {
            Ok(l) => {
                info!("WebSocket server listening on wss://{addr}");
                l
            }
            Err(e) => {
                warn!("WebSocket server could not bind to {addr}: {e}");
                return;
            }
        };

        loop {
            tokio::select! {
                _ = token.cancelled() => {
                    info!("WebSocket server shutting down");
                    return;
                }
                result = listener.accept() => {
                    match result {
                        Err(e) => { warn!("WebSocket accept error: {e}"); }
                        Ok((stream, peer)) => {
                            let rx = ws_rx.clone();
                            tokio::task::spawn(handle_client(
                                stream,
                                peer,
                                rx,
                                token.clone(),
                                acceptor.clone(),
                            ));
                        }
                    }
                }
            }
        }
    });
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn default_settings_give_expected_addr() {
        let s = WsSettings::default();
        let addr = s.bind_addr();
        assert_eq!(addr.ip().to_string(), "127.0.0.1");
        assert_eq!(addr.port(), 54323);
    }

    #[test]
    fn bind_addr_explicit() {
        let s = WsSettings {
            host: Some("0.0.0.0".to_string()),
            port: Some(9000),
            tls_cert: None,
            tls_key: None,
        };
        let addr = s.bind_addr();
        assert_eq!(addr.ip().to_string(), "0.0.0.0");
        assert_eq!(addr.port(), 9000);
    }

    #[test]
    fn bind_addr_invalid_host_falls_back_to_loopback() {
        let s = WsSettings {
            host: Some("not-an-ip".to_string()),
            port: Some(54323),
            tls_cert: None,
            tls_key: None,
        };
        let addr = s.bind_addr();
        assert_eq!(addr.ip().to_string(), "127.0.0.1");
        assert_eq!(addr.port(), 54323);
    }

    fn test_addr() -> SocketAddr {
        "127.0.0.1:54323".parse().unwrap()
    }

    #[test]
    fn cert_is_saved_and_reloaded_from_disk() {
        let dir = std::env::temp_dir().join("wlrigctl-ws-test");
        // Clean up any previous run so we exercise the generate path.
        let _ = std::fs::remove_dir_all(&dir);

        // First call: should generate and save.
        let a1 = persistent_self_signed_acceptor(&dir, test_addr());
        assert!(a1.is_ok(), "cert generation failed: {:?}", a1.err());
        assert!(dir.join("ws-cert.pem").exists());
        assert!(dir.join("ws-key.pem").exists());

        // Second call: should load from disk (same cert, no regeneration).
        let a2 = persistent_self_signed_acceptor(&dir, test_addr());
        assert!(a2.is_ok(), "cert reload failed: {:?}", a2.err());
    }

    #[test]
    fn corrupt_saved_cert_triggers_regeneration() {
        let dir = std::env::temp_dir().join("wlrigctl-ws-test-corrupt");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Write garbage files.
        std::fs::write(dir.join("ws-cert.pem"), b"not a cert").unwrap();
        std::fs::write(dir.join("ws-key.pem"), b"not a key").unwrap();

        // Should regenerate rather than fail.
        let result = persistent_self_signed_acceptor(&dir, test_addr());
        assert!(
            result.is_ok(),
            "regeneration after corrupt files failed: {:?}",
            result.err()
        );
    }

    /// Return an empty directory for one test to keep its certificate files in.
    fn fresh_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// Return the permission bits of `path`, without the file-type bits.
    fn permission_bits(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn set_permission_bits(path: &Path, bits: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits)).unwrap();
    }

    #[test]
    fn generated_key_is_owner_only() {
        let dir = fresh_test_dir("wlrigctl-ws-test-key-new");
        persistent_self_signed_acceptor(&dir, test_addr()).unwrap();
        assert_eq!(permission_bits(&dir.join("ws-key.pem")), 0o600);
    }

    #[test]
    fn existing_loose_key_is_tightened_without_regeneration() {
        let dir = fresh_test_dir("wlrigctl-ws-test-key-existing");
        let cert_path = dir.join("ws-cert.pem");
        let key_path = dir.join("ws-key.pem");
        persistent_self_signed_acceptor(&dir, test_addr()).unwrap();
        set_permission_bits(&key_path, 0o644);
        let cert_before = std::fs::read(&cert_path).unwrap();
        let key_before = std::fs::read(&key_path).unwrap();

        persistent_self_signed_acceptor(&dir, test_addr()).unwrap();

        assert_eq!(permission_bits(&key_path), 0o600);
        // A changed certificate would invalidate the browser's exception.
        assert_eq!(std::fs::read(&cert_path).unwrap(), cert_before);
        assert_eq!(std::fs::read(&key_path).unwrap(), key_before);
    }

    #[test]
    fn key_regenerated_over_loose_corrupt_file_is_owner_only() {
        let dir = fresh_test_dir("wlrigctl-ws-test-key-corrupt");
        let key_path = dir.join("ws-key.pem");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ws-cert.pem"), b"not a cert").unwrap();
        std::fs::write(&key_path, b"not a key").unwrap();
        set_permission_bits(&key_path, 0o644);

        persistent_self_signed_acceptor(&dir, test_addr()).unwrap();

        assert_eq!(permission_bits(&key_path), 0o600);
        assert!(PrivateKeyDer::from_pem_file(&key_path).is_ok());
    }

    /// With no certificate file, the load path is skipped entirely, so the
    /// write path alone must tighten a key file that already exists.
    #[test]
    fn key_written_over_loose_file_without_cert_is_owner_only() {
        let dir = fresh_test_dir("wlrigctl-ws-test-key-no-cert");
        let key_path = dir.join("ws-key.pem");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&key_path, b"not a key").unwrap();
        set_permission_bits(&key_path, 0o644);

        persistent_self_signed_acceptor(&dir, test_addr()).unwrap();

        assert_eq!(permission_bits(&key_path), 0o600);
        assert!(PrivateKeyDer::from_pem_file(&key_path).is_ok());
    }

    /// Connect to `addr` over TLS with a client that trusts only `cert`.
    async fn connect_tls_client(
        addr: SocketAddr,
        cert: CertificateDer<'static>,
    ) -> tokio_rustls::client::TlsStream<TcpStream> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));

        let tcp = TcpStream::connect(addr).await.unwrap();
        // Wavelog connects by IP address, so verify the cert against that.
        let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
        connector
            .connect(name, tcp)
            .await
            .expect("client handshake")
    }

    /// Connect to `acceptor` over loopback with a client that trusts only the
    /// certificate saved in `dir`, and check that data crosses the connection.
    async fn assert_handshake_succeeds(acceptor: TlsAcceptor, dir: &Path) {
        let cert = CertificateDer::from_pem_file(dir.join("ws-cert.pem")).unwrap();

        // Port 0 asks the OS for any free port, so tests can run in parallel.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.expect("server handshake");
            tls.write_all(b"73").await.unwrap();
            tls.shutdown().await.unwrap();
        };
        let client = async {
            let mut tls = connect_tls_client(addr, cert.clone()).await;
            let served = tls.get_ref().1.peer_certificates().unwrap().to_vec();
            let mut received = Vec::new();
            tls.read_to_end(&mut received).await.unwrap();
            (served, received)
        };

        let both = async { tokio::join!(server, client) };
        let (_, (served, received)) = tokio::time::timeout(Duration::from_secs(10), both)
            .await
            .expect("TLS handshake timed out");
        assert_eq!(served, vec![cert], "served cert differs from the saved one");
        assert_eq!(received, b"73");
    }

    #[tokio::test]
    async fn tls_handshake_with_generated_and_reloaded_cert() {
        let dir = fresh_test_dir("wlrigctl-ws-test-handshake");

        let generated = persistent_self_signed_acceptor(&dir, test_addr()).unwrap();
        assert_handshake_succeeds(generated, &dir).await;

        let cert_before = std::fs::read(dir.join("ws-cert.pem")).unwrap();
        let reloaded = persistent_self_signed_acceptor(&dir, test_addr()).unwrap();
        let cert_after = std::fs::read(dir.join("ws-cert.pem")).unwrap();
        assert_eq!(
            cert_before, cert_after,
            "cert was regenerated, not reloaded"
        );
        assert_handshake_succeeds(reloaded, &dir).await;
    }

    #[test]
    fn mismatched_cert_and_key_are_rejected() {
        let dir_a = fresh_test_dir("wlrigctl-ws-test-mismatch-a");
        let dir_b = fresh_test_dir("wlrigctl-ws-test-mismatch-b");
        persistent_self_signed_acceptor(&dir_a, test_addr()).unwrap();
        persistent_self_signed_acceptor(&dir_b, test_addr()).unwrap();

        let cert = dir_a.join("ws-cert.pem");
        let key = dir_b.join("ws-key.pem");
        let result = load_tls_acceptor(cert.to_str().unwrap(), key.to_str().unwrap());
        assert!(result.is_err(), "cert paired with another cert's key");
    }

    fn rig_state(frequency: &str) -> Option<Arc<RadioData>> {
        Some(Arc::new(RadioData {
            key: "k".to_string(),
            radio: "IC-703".to_string(),
            frequency: frequency.to_string(),
            mode: "USB".to_string(),
            power: "10".to_string(),
            cat_url: None,
        }))
    }

    /// Run `handle_client` against a real WebSocket client over TLS.
    ///
    /// The rig state starts as `initial` and changes to each of `updates` in
    /// turn, once the client has received everything sent before it.  Checks
    /// that the client sees exactly those frequencies, in order, and that the
    /// handler then stops when the daemon shuts down.
    async fn assert_client_receives(
        dir_name: &str,
        initial: Option<Arc<RadioData>>,
        updates: &[&str],
    ) {
        let dir = fresh_test_dir(dir_name);
        let acceptor = persistent_self_signed_acceptor(&dir, test_addr()).unwrap();
        let cert = CertificateDer::from_pem_file(dir.join("ws-cert.pem")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = watch::channel(initial.clone());
        let token = CancellationToken::new();

        let server = async {
            let (tcp, peer) = listener.accept().await.unwrap();
            handle_client(tcp, peer, rx, token.clone(), acceptor).await;
        };
        let client = async {
            let tls = connect_tls_client(addr, cert).await;
            let (mut ws, _) = tokio_tungstenite::client_async(format!("wss://{addr}/"), tls)
                .await
                .expect("WebSocket handshake");

            if let Some(data) = initial {
                assert_eq!(next_frequency(&mut ws).await, data.frequency);
            }
            for frequency in updates {
                tx.send(rig_state(frequency)).unwrap();
                assert_eq!(next_frequency(&mut ws).await, *frequency);
            }

            token.cancel();
            // The handler drops the connection, so no further message arrives.
            assert!(!matches!(ws.next().await, Some(Ok(_))));
        };

        let both = async { tokio::join!(server, client) };
        tokio::time::timeout(Duration::from_secs(10), both)
            .await
            .expect("WebSocket exchange timed out");
    }

    /// Return the frequency in the next `radio_status` message from `ws`.
    async fn next_frequency<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>) -> String
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let msg = ws.next().await.expect("connection closed").unwrap();
        let json: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert_eq!(json["type"], "radio_status");
        json["frequency"].to_string()
    }

    #[tokio::test]
    async fn client_receives_current_state_then_updates() {
        assert_client_receives(
            "wlrigctl-ws-test-client-state",
            rig_state("14074000"),
            &["7074000", "3575000"],
        )
        .await;
    }

    #[tokio::test]
    async fn client_connecting_before_first_poll_receives_first_update() {
        assert_client_receives("wlrigctl-ws-test-client-no-state", None, &["7074000"]).await;
    }

    #[test]
    fn radio_status_message_shape() {
        let data = RadioData {
            key: "k".to_string(),
            radio: "IC-703".to_string(),
            frequency: "14074000".to_string(),
            mode: "USB".to_string(),
            power: "10".to_string(),
            cat_url: None,
        };
        let msg = radio_status_msg(&data);
        let json: serde_json::Value = match msg {
            Message::Text(s) => serde_json::from_str(&s).unwrap(),
            _ => panic!("expected Text message"),
        };
        assert_eq!(json["type"], "radio_status");
        assert_eq!(json["frequency"], 14074000u64);
        assert_eq!(json["mode"], "USB");
        assert_eq!(json["power"], 10.0f64);
        assert_eq!(json["radio"], "IC-703");
        assert!(json["timestamp"].as_u64().is_some());
    }

    #[test]
    fn radio_status_bad_numeric_fields_produce_zero() {
        let data = RadioData {
            key: "k".to_string(),
            radio: "test".to_string(),
            frequency: "not-a-number".to_string(),
            mode: "USB".to_string(),
            power: "??".to_string(),
            cat_url: None,
        };
        let msg = radio_status_msg(&data);
        let json: serde_json::Value = match msg {
            Message::Text(s) => serde_json::from_str(&s).unwrap(),
            _ => panic!("expected Text message"),
        };
        assert_eq!(json["frequency"], 0u64);
        assert_eq!(json["power"], 0.0f64);
    }

    #[test]
    fn watch_channel_initial_value_available_before_change() {
        // Verify that a newly subscribed watch::Receiver can read the current
        // value immediately via borrow_and_update() without waiting for changed().
        let data = Arc::new(RadioData {
            key: "k".to_string(),
            radio: "IC-703".to_string(),
            frequency: "14074000".to_string(),
            mode: "USB".to_string(),
            power: "5".to_string(),
            cat_url: None,
        });
        let (tx, mut rx) = watch::channel::<Option<Arc<RadioData>>>(Some(data.clone()));
        let initial = rx.borrow_and_update().clone();
        assert!(initial.is_some());
        assert_eq!(initial.unwrap().frequency, "14074000");
        drop(tx);
    }

    #[test]
    fn watch_channel_none_initial_value_when_no_rig_data_yet() {
        let (_tx, mut rx) = watch::channel::<Option<Arc<RadioData>>>(None);
        let initial = rx.borrow_and_update().clone();
        assert!(
            initial.is_none(),
            "initial value should be None before first rig poll"
        );
    }
}
