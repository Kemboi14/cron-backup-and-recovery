//! Encrypted connections to other computers. A certificate that the system trusts needs nothing
//! from here. For one that cbr made itself, the person compares its fingerprint once; from then on
//! only that certificate counts, and the window reaches the computer through a door on this one.

use ring::digest::{digest, SHA256};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::client::WebPkiServerVerifier;
use tokio_rustls::rustls::crypto::{ring as provider, verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{CertificateError, ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
use tokio_rustls::TlsConnector;

const PATIENCE: Duration = Duration::from_secs(6);

static RUNTIME: LazyLock<Runtime> =
    LazyLock::new(|| tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("threads can be started"));
#[allow(deprecated)] // the other providers need a C compiler
static CRYPTO: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| Arc::new(provider::default_provider()));
/// Open doors: computer and fingerprint, and where the door is.
static DOORS: LazyLock<Mutex<HashMap<(String, String), SocketAddr>>> = LazyLock::new(Default::default);

/// SHA-256 in groups that people can compare, as `cbr https` prints it.
fn fingerprint(certificate: &[u8]) -> String {
    let hex: String = digest(&SHA256, certificate).as_ref().iter().map(|b| format!("{b:02X}")).collect();
    hex.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c)).collect::<Vec<_>>().join(" ")
}

/// Accepts one certificate, or notes which one was shown and refuses it.
#[derive(Debug)]
struct Only {
    expected: Option<String>,
    shown: Mutex<Option<String>>,
}

impl ServerCertVerifier for Only {
    fn verify_server_cert(&self, certificate: &CertificateDer, _: &[CertificateDer], _: &ServerName, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, Error> {
        let shown = fingerprint(certificate);
        let right = self.expected.as_ref() == Some(&shown);
        *self.shown.lock().unwrap() = Some(shown);
        // The name and the dates do not matter: this is the certificate that a person approved.
        if right { Ok(ServerCertVerified::assertion()) } else { Err(Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)) }
    }

    // That it also has the key of the certificate is always checked.
    fn verify_tls12_signature(&self, message: &[u8], certificate: &CertificateDer, signed: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, certificate, signed, &CRYPTO.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], certificate: &CertificateDer, signed: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, certificate, signed, &CRYPTO.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        CRYPTO.signature_verification_algorithms.supported_schemes()
    }
}

/// Host for the certificate, and host with port to connect to.
fn target(address: &str) -> Option<(ServerName<'static>, String)> {
    let host = address.strip_prefix("https://")?;
    let port = host.rsplit_once(':').filter(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    let name = port.map_or(host, |(h, _)| h).trim_start_matches('[').trim_end_matches(']');
    let to = if port.is_some() { host.to_string() } else { format!("{host}:443") };
    Some((ServerName::try_from(name.to_string()).ok()?, to))
}

async fn connect(address: &str, verifier: Arc<dyn ServerCertVerifier>) -> Result<TlsStream<TcpStream>, String> {
    let (name, to) = target(address).ok_or("That address is not right.")?;
    let config = ClientConfig::builder_with_provider(CRYPTO.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    let work = async {
        let tcp = TcpStream::connect(&to)
            .await
            .map_err(|_| format!("Nothing answers at {address}. Is that computer on, was HTTPS switched on there with `cbr https --on`, and does its firewall allow it?"))?;
        TlsConnector::from(Arc::new(config)).connect(name, tcp).await.map_err(|e| format!("No encrypted connection to {address}: {e}"))
    };
    tokio::time::timeout(PATIENCE, work).await.map_err(|_| format!("{address} does not answer."))?
}

/// Whether the system trusts the certificate, as a browser would.
async fn trusted(address: &str) -> bool {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    match WebPkiServerVerifier::builder_with_provider(roots.into(), CRYPTO.clone()).build() {
        Ok(v) => connect(address, v).await.is_ok(),
        Err(_) => false,
    }
}

pub enum Found {
    /// Open the address itself.
    Trusted,
    /// Open this one instead; the certificate is the approved one.
    Door(String),
    /// Nobody has approved this certificate yet.
    New(String),
    /// Another certificate than the approved one.
    Changed,
}

pub fn find(address: &str, approved: Option<&str>) -> Result<Found, String> {
    RUNTIME.block_on(async {
        let only = Arc::new(Only { expected: approved.map(Into::into), shown: Default::default() });
        let result = connect(address, only.clone()).await;
        let shown = only.shown.lock().unwrap().clone();
        match (result, shown, approved) {
            (Ok(_), _, Some(approved)) => Ok(Found::Door(format!("http://{}/", door(address, approved).await?))),
            (_, Some(_), _) if trusted(address).await => Ok(Found::Trusted),
            (_, Some(shown), None) => Ok(Found::New(shown)),
            (_, Some(shown), Some(approved)) if shown != approved => Ok(Found::Changed),
            (Err(e), ..) => Err(e),
            (Ok(_), ..) => Err("The connection failed.".into()),
        }
    })
}

/// The dashboard keeps the sign-in by address. So each computer gets one that no other ever has,
/// and that stays the same.
fn place(address: &str, approved: &str) -> SocketAddr {
    let d = digest(&SHA256, format!("{address} {approved}").as_bytes());
    let d = d.as_ref();
    // A Mac has only the one address for itself: there, the port alone tells them apart.
    let ip = if cfg!(target_os = "macos") { Ipv4Addr::LOCALHOST } else { Ipv4Addr::new(127, d[0] | 1, d[1], d[2] | 1) };
    (ip, 20000 + u16::from_be_bytes([d[3], d[4]]) % 29000).into()
}

async fn door(address: &str, approved: &str) -> Result<SocketAddr, String> {
    let key = (address.to_string(), approved.to_string());
    if let Some(at) = DOORS.lock().unwrap().get(&key) {
        return Ok(*at);
    }
    let at = place(address, approved);
    // Not on another port: whoever has this one may be another program that waits for sign-ins,
    // or a second window of this app, which works just as well.
    let listener = TcpListener::bind(at).await.map_err(|e| format!("The connection could not be prepared at {at}: {e}. Is it open in another window?"))?;
    DOORS.lock().unwrap().insert(key, at);
    let (address, approved) = (address.to_string(), approved.to_string());
    RUNTIME.spawn(async move {
        loop {
            let Ok((mut near, _)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            let only = Arc::new(Only { expected: Some(approved.clone()), shown: Default::default() });
            let address = address.clone();
            RUNTIME.spawn(async move {
                if let Ok(mut far) = connect(&address, only).await {
                    let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
                }
            });
        }
    });
    Ok(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets() {
        let to = |a| target(a).map(|t| t.1);
        assert_eq!(to("https://a.example").as_deref(), Some("a.example:443"));
        assert_eq!(to("https://10.0.0.2:8485").as_deref(), Some("10.0.0.2:8485"));
        assert_eq!(to("https://[::1]:8485").as_deref(), Some("[::1]:8485"));
        assert_eq!(to("https://[::1]").as_deref(), Some("[::1]:443"));
        assert_eq!(to("http://a.example"), None);
    }

    #[test]
    fn each_computer_has_its_own_place() {
        let a = place("https://a:1", "AA");
        assert_eq!(a, place("https://a:1", "AA"));
        assert_ne!(a, place("https://a:1", "AB"));
        assert_ne!(a, place("https://b:1", "AA"));
        // A Mac has only this one address for itself, so the port tells the computers apart.
        assert!(a.ip().is_loopback() && (a.ip() != Ipv4Addr::LOCALHOST || cfg!(target_os = "macos")));
    }

    /// With the real program, if `CBR_TEST_PROGRAM` says where it is.
    #[test]
    fn only_the_approved_certificate() {
        use std::io::{Read, Write};
        let Some(program) = std::env::var_os("CBR_TEST_PROGRAM") else { return };
        let dir = std::env::temp_dir().join(format!("cbr-tunnel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("cbr.toml");
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        std::fs::write(&config, format!("[general]\nstate_dir = '{}'\n[web]\nhttps_listen = \"127.0.0.1:{port}\"\ntoken = \"0123456789abcdef0123\"\n", dir.join("state").display())).unwrap();
        let mut daemon = std::process::Command::new(&program).arg("-c").arg(&config).arg("daemon").spawn().unwrap();
        let address = format!("https://127.0.0.1:{port}");
        let shown = (0..50)
            .find_map(|_| {
                std::thread::sleep(Duration::from_millis(200));
                match find(&address, None) {
                    Ok(Found::New(f)) => Some(f),
                    _ => None,
                }
            })
            .expect("the daemon answers");
        let told = std::process::Command::new(&program).arg("-c").arg(&config).arg("https").output().unwrap();
        let told = String::from_utf8_lossy(&told.stdout).split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(told.contains(&shown), "{told} / {shown}");
        assert!(matches!(find(&address, Some("AAAA")), Ok(Found::Changed)));

        let Ok(Found::Door(url)) = find(&address, Some(&shown)) else { panic!("no door") };
        let mut s = std::net::TcpStream::connect(url.trim_start_matches("http://").trim_end_matches('/')).unwrap();
        write!(s, "GET /api/overview HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer 0123456789abcdef0123\r\nConnection: close\r\n\r\n").unwrap();
        let mut answer = String::new();
        s.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        daemon.kill().unwrap();
        daemon.wait().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
