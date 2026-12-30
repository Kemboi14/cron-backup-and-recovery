//! HTTPS for the dashboard, for use from other computers. Without a certificate of its own, cbr
//! makes one. The desktop app shows its fingerprint once and then accepts no other.

use crate::config::Config;
use crate::setup::private_file;
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{crypto, ServerConfig};
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;

/// The usual address when HTTPS is switched on.
pub const USUAL: &str = "0.0.0.0:8485";
/// Connections that have not finished the handshake.
const WAITING: usize = 64;
const PATIENCE: Duration = Duration::from_secs(10);

/// The certificate that this computer shows.
pub struct Identity {
    tls: Arc<ServerConfig>,
    pub fingerprint: String,
}

/// Where other computers find the dashboard, if they can.
pub fn address(config: &Config) -> Option<String> {
    let port = config.web.https_listen.as_deref()?.rsplit(':').next()?;
    Some(format!("https://{}:{port}/", crate::repo::hostname()))
}

/// SHA-256 in groups that people can compare.
pub fn fingerprint(certificate: &[u8]) -> String {
    let hex = hex::encode_upper(Sha256::digest(certificate));
    hex.as_bytes().chunks(4).map(|c| std::str::from_utf8(c).expect("hex")).collect::<Vec<_>>().join(" ")
}

/// Certificate and key: the ones from the settings, or our own, made the first time.
fn files(config: &Config) -> Result<(PathBuf, PathBuf)> {
    match (&config.web.certificate, &config.web.certificate_key) {
        (Some(c), Some(k)) => return Ok((c.clone(), k.clone())),
        (None, None) => {}
        _ => bail!("[web] needs both `certificate` and `certificate_key`, or neither"),
    }
    let dir = config.general.state_dir.join("https");
    // One file, so that they always belong together.
    let own = dir.join("own.pem");
    if !own.exists() {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).context("making a certificate")?;
        let host = crate::repo::hostname();
        params.distinguished_name.push(rcgen::DnType::CommonName, format!("cbr on {host}"));
        if let Ok(name) = host.try_into() {
            params.subject_alt_names.push(rcgen::SanType::DnsName(name));
        }
        let key = rcgen::KeyPair::generate().context("making a key")?;
        let certificate = params.self_signed(&key).context("making a certificate")?;
        let new = dir.join(format!("own-{}.tmp", std::process::id()));
        let _ = std::fs::remove_file(&new);
        private_file(&new, format!("{}{}", certificate.pem(), key.serialize_pem()).as_bytes())?;
        // Fails if the daemon or a command was faster; then that one counts.
        let linked = std::fs::hard_link(&new, &own);
        let _ = std::fs::remove_file(&new);
        match linked {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e).with_context(|| format!("saving {}", own.display())),
            _ => {}
        }
    }
    Ok((own.clone(), own))
}

pub fn identity(config: &Config) -> Result<Identity> {
    let (certificate, key) = files(config)?;
    let chain = CertificateDer::pem_file_iter(&certificate)
        .and_then(|all| all.collect::<Result<Vec<_>, _>>())
        .with_context(|| format!("reading the certificate {}", certificate.display()))?;
    let first = chain.first().with_context(|| format!("{} has no certificate", certificate.display()))?;
    let fingerprint = fingerprint(first);
    let key = PrivateKeyDer::from_pem_file(&key).with_context(|| format!("reading the key {}", key.display()))?;
    #[allow(deprecated)] // the other providers need a C compiler
    let provider = Arc::new(crypto::ring::default_provider());
    let tls = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .context("the certificate and its key do not work")?;
    Ok(Identity { tls: Arc::new(tls), fingerprint })
}

/// Accepts connections and gives them on once they are encrypted. Slow or silent ones hold
/// nobody up.
pub(crate) struct Encrypted {
    ready: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    address: SocketAddr,
    accepting: tokio::task::JoinHandle<()>,
}

impl Encrypted {
    pub fn new(listener: TcpListener, identity: &Identity) -> io::Result<Encrypted> {
        let address = listener.local_addr()?;
        let acceptor = TlsAcceptor::from(identity.tls.clone());
        let (send, ready) = mpsc::channel(WAITING);
        let places = Arc::new(Semaphore::new(WAITING));
        let accepting = tokio::spawn(async move {
            loop {
                let Ok(place) = places.clone().acquire_owned().await else { return };
                let (tcp, from) = match listener.accept().await {
                    Ok(c) => c,
                    Err(_) => {
                        // Such as too many open files.
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                };
                let (acceptor, send) = (acceptor.clone(), send.clone());
                tokio::spawn(async move {
                    if let Ok(Ok(tls)) = tokio::time::timeout(PATIENCE, acceptor.accept(tcp)).await {
                        let _ = send.send((tls, from)).await;
                    }
                    drop(place);
                });
            }
        });
        Ok(Encrypted { ready, address, accepting })
    }
}

impl Drop for Encrypted {
    fn drop(&mut self) {
        self.accepting.abort();
    }
}

impl axum::serve::Listener for Encrypted {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.ready.recv().await {
            Some(c) => c,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.address)
    }
}

/// Who is at the other end.
#[derive(Clone, Copy)]
pub(crate) struct Peer(pub SocketAddr);

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, Encrypted>> for Peer {
    fn connect_info(stream: axum::serve::IncomingStream<'_, Encrypted>) -> Peer {
        Peer(*stream.remote_addr())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_one_certificate_and_keeps_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = Config::default();
        c.general.state_dir = tmp.path().join("state");
        let first = identity(&c).unwrap().fingerprint;
        assert_eq!(first.len(), 79);
        assert_eq!(identity(&c).unwrap().fingerprint, first);
        let own = c.general.state_dir.join("https/own.pem");
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&own).unwrap().permissions()) & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(own.parent().unwrap()).unwrap().count(), 1, "no leftovers");

        c.web.certificate = Some(own.clone());
        assert!(identity(&c).is_err(), "the key is missing");
        c.web.certificate_key = Some(own.clone());
        assert_eq!(identity(&c).unwrap().fingerprint, first);
        std::fs::write(&own, "nonsense").unwrap();
        assert!(identity(&c).is_err());
    }
}
