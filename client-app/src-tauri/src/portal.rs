//! Talking to the portal: sign-in, the app list, and what Remote Desktop needs.
//!
//! HTTPS and the WebSocket tunnel share one TLS setup. A portal on its public
//! link has a normal certificate and is checked the normal way. A portal
//! reached by a local-network or Tailscale address serves its own self-signed
//! certificate (as browsers see too); there the app trusts the certificate it
//! sees the first time and refuses any other one after that ("pinning").

use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::Digest as _;

/// A connection to one portal, signed in or not yet.
#[derive(Clone)]
pub struct Portal {
    /// `https://host[:port]`, no trailing slash.
    pub base: String,
    pub tls: Arc<ClientConfig>,
    http: reqwest::Client,
    /// The self-signed certificate seen on a local address (to pin it).
    pub seen: Arc<Mutex<Option<[u8; 32]>>>,
    pub token: Option<String>,
}

/// Turn what the user typed ("portal.example.com", "https://x/login") into
/// `https://host[:port]` and the host.
pub fn normalize(address: &str) -> Result<(String, String), String> {
    let mut a = address.trim().to_string();
    if a.is_empty() {
        return Err("Enter the portal's address.".into());
    }
    if let Some(rest) = a.strip_prefix("http://") {
        a = rest.to_string();
    } else if let Some(rest) = a.strip_prefix("https://") {
        a = rest.to_string();
    }
    let authority = a.split(['/', '?', '#']).next().unwrap_or("").to_string();
    if authority.is_empty() || authority.contains(char::is_whitespace) || authority.contains('@') {
        return Err("That address doesn't look right.".into());
    }
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or("").to_string()
    } else {
        authority.rsplit_once(':').filter(|(_, p)| p.parse::<u16>().is_ok()).map_or(authority.as_str(), |(h, _)| h).to_string()
    };
    Ok((format!("https://{}", authority.to_lowercase()), host.to_lowercase()))
}

/// The portal's address in the name of the downloaded program, "Access Portal
/// (portal.example.com).exe". A port follows `_`, and a browser adds " (1)" to a
/// second download.
pub fn address_in_name(file: &str) -> Option<String> {
    let found = file.split_once('(')?.1.rsplit('(').filter_map(|part| part.split_once(')').map(|(inside, _)| inside));
    found
        .filter(|a| a.contains(|c: char| !c.is_ascii_digit()))
        .find(|a| a.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
        .map(|a| a.replacen('_', ":", 1))
}

/// Addresses whose portal uses its own certificate: local network, Tailscale,
/// this PC, and plain computer names.
fn local_address(host: &str) -> bool {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            ip.is_private() || ip.is_loopback() || ip.is_link_local() || (a == 100 && (64..128).contains(&b))
        }
        Ok(IpAddr::V6(ip)) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00 || (ip.segments()[0] & 0xffc0) == 0xfe80,
        Err(_) => !host.contains('.') || host.ends_with(".local"),
    }
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

#[derive(Debug)]
struct Verifier {
    normal: Arc<WebPkiServerVerifier>,
    provider: Arc<CryptoProvider>,
    /// Pinning applies (a local address).
    local: bool,
    pin: Option<[u8; 32]>,
    seen: Arc<Mutex<Option<[u8; 32]>>>,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self.normal.verify_server_cert(end_entity, intermediates, server_name, ocsp, now) {
            Ok(ok) => Ok(ok),
            Err(e) if !self.local => Err(e),
            Err(_) => {
                let fingerprint: [u8; 32] = sha2::Sha256::digest(end_entity.as_ref()).into();
                match self.pin {
                    Some(pin) if pin == fingerprint => Ok(ServerCertVerified::assertion()),
                    Some(_) => Err(rustls::Error::General(CERT_CHANGED.into())),
                    None => {
                        *self.seen.lock().unwrap() = Some(fingerprint);
                        Ok(ServerCertVerified::assertion())
                    }
                }
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

const CERT_CHANGED: &str = "The portal's certificate has changed since you last signed in.";

impl Portal {
    /// `pin`: the certificate trusted earlier for this local address, if any.
    pub fn new(address: &str, pin: Option<[u8; 32]>) -> Result<Self, String> {
        let (base, host) = normalize(address)?;
        let provider = provider();
        let roots = Arc::new(rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() });
        let normal = WebPkiServerVerifier::builder_with_provider(roots, provider.clone())
            .build()
            .map_err(|e| format!("TLS setup: {e}"))?;
        let seen = Arc::new(Mutex::new(None));
        let verifier = Verifier { normal, provider: provider.clone(), local: local_address(&host), pin, seen: seen.clone() };
        let tls = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS setup: {e}"))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured(tls.clone())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("AccessPortalClient/", env!("CARGO_PKG_VERSION"), " (Windows)"))
            .build()
            .map_err(|e| format!("HTTP setup: {e}"))?;
        Ok(Self { base, tls: Arc::new(tls), http, seen, token: None })
    }

    /// `wss://…` for the tunnel to app `key`.
    pub fn tunnel_url(&self, key: &str) -> String {
        format!("wss://{}/client/tunnel/{}", self.base.trim_start_matches("https://"), encode(key))
    }

    pub async fn post<T: DeserializeOwned>(&self, path: &str, body: Option<Value>) -> Result<T, String> {
        let mut request = self.http.post(format!("{}{path}", self.base));
        if let Some(body) = body {
            request = request.json(&body);
        }
        self.send(request).await
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, String> {
        self.send(self.http.get(format!("{}{path}", self.base))).await
    }

    async fn send<T: DeserializeOwned>(&self, mut request: reqwest::RequestBuilder) -> Result<T, String> {
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.map_err(|e| reach_error(&e))?;
        let status = response.status();
        let text = response.text().await.map_err(|e| reach_error(&e))?;
        if status.is_success() {
            return serde_json::from_str(&text).map_err(|_| NOT_A_PORTAL.to_string());
        }
        match serde_json::from_str::<Value>(&text).ok().and_then(|v| v["error"].as_str().map(str::to_string)) {
            Some(message) => Err(message),
            None if status == reqwest::StatusCode::NOT_FOUND => Err(NOT_A_PORTAL.to_string()),
            None => Err(format!("The portal answered with an error ({status}).")),
        }
    }
}

const NOT_A_PORTAL: &str = "That address is not an Access Portal, or the portal needs updating.";

/// A short reason for a failed request, in the user's words.
fn reach_error(e: &reqwest::Error) -> String {
    let mut source: Option<&dyn std::error::Error> = Some(e);
    while let Some(s) = source {
        if s.to_string().contains(CERT_CHANGED) {
            return format!("{CERT_CHANGED} Ask your administrator before signing in.");
        }
        source = s.source();
    }
    if e.is_timeout() {
        "The portal did not answer in time. Try again.".into()
    } else {
        "Could not reach the portal. Check the address and your internet connection.".into()
    }
}

/// Percent-encode a path segment (app keys are simple, but be safe).
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        assert_eq!(normalize("Portal.Example.com").unwrap(), ("https://portal.example.com".into(), "portal.example.com".into()));
        assert_eq!(normalize("https://p.example.com/login?x").unwrap().0, "https://p.example.com");
        assert_eq!(normalize("http://192.168.1.5:8443/").unwrap(), ("https://192.168.1.5:8443".into(), "192.168.1.5".into()));
        assert!(normalize("  ").is_err());
        assert_eq!(address_in_name("Access Portal (p.example.com).exe").as_deref(), Some("p.example.com"));
        assert_eq!(address_in_name("Access Portal (p.example.com) (2).exe").as_deref(), Some("p.example.com"));
        assert_eq!(address_in_name("Access Portal (192.168.1.5_8443).exe").as_deref(), Some("192.168.1.5:8443"));
        assert_eq!(address_in_name("Access Portal (office-pc) - Copy.exe").as_deref(), Some("office-pc"));
        for plain in ["Access Portal.exe", "Access Portal (1).exe", "Access Portal ().exe", "Access Portal (a b).exe", "a)b(c.exe"] {
            assert_eq!(address_in_name(plain), None, "{plain}");
        }
        assert!(local_address("192.168.1.5"));
        assert!(local_address("100.82.214.46"));
        assert!(local_address("office-pc"));
        assert!(!local_address("portal.example.com"));
        assert!(!local_address("8.8.8.8"));
    }
}
