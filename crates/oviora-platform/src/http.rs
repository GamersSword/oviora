//! The server API client (`OvioraServer::post` / `postSecret` / `answer` / `pin`) on reqwest + rustls.
//!
//! The server has no domain and a self-signed certificate: like `OvioraServer::pin`, exactly the
//! certificate whose SHA-256 (DER) is the pinned fingerprint is trusted, nothing else; the handshake
//! signatures are still checked. Without a pin the system's verifier applies (as Qt's default would).

use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use rustls::DigitallySignedStruct;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use serde_json::{Map, Value};
use zeroize::Zeroizing;

use crate::server::{ParsedAnswer, build_request_body, matches_pinned_cert, parse_server_answer, splice_secret_into_request};

/// `QNetworkRequest::setTransferTimeout(30000)` for API calls.
pub const API_TRANSFER_TIMEOUT: Duration = Duration::from_secs(30);
/// One try to open a connection (name lookup, TCP, TLS). A lost packet on the way can keep a try waiting for good
/// while the next one goes through at once, so a short try is made again instead of one long one.
pub const API_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The pauses before the second and the third try
const API_CONNECT_PAUSES: [Duration; 2] = [Duration::from_millis(300), Duration::from_secs(1)];
/// What Qt's network stack sends when no User-Agent is set (the server has always seen this).
pub const API_USER_AGENT: &str = "Mozilla/5.0";
/// GitHub requests (`githubCheckUpdate`, `zipRange`).
pub const GITHUB_USER_AGENT: &str = "Oviora";
pub const GITHUB_API_TIMEOUT: Duration = Duration::from_secs(30);
pub const GITHUB_RANGE_TIMEOUT: Duration = Duration::from_secs(60);

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Trusts exactly the certificate with the pinned SHA-256 (`OvioraServer::pin`).
#[derive(Debug)]
pub struct PinnedCertVerifier {
    fingerprint: String,
    algorithms: WebPkiSupportedAlgorithms,
}

impl PinnedCertVerifier {
    pub fn new(fingerprint: &str) -> Self {
        Self {
            fingerprint: fingerprint.trim().to_lowercase(),
            algorithms: provider().signature_verification_algorithms,
        }
    }
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if matches_pinned_cert(&self.fingerprint, end_entity.as_ref()) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// A rustls client config that trusts only the pinned certificate.
pub fn pinned_tls_config(fingerprint: &str) -> Result<rustls::ClientConfig, String> {
    let config = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCertVerifier::new(fingerprint)))
        .with_no_client_auth();
    Ok(config)
}

/// The answer of one API call (`OvioraServer::answer`'s callback arguments).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ApiReply {
    /// The reply object; carries `http_status` when the server sent an `error`.
    pub json: Map<String, Value>,
    /// Turkish text for the user: the server's `error`, or `Sunucuya ulaşılamadı (...)`.
    pub error: Option<String>,
    pub http_status: i32,
    /// The server said the login is gone (`relogin`) while a token was sent.
    pub relogin: bool,
    pub update_required: bool,
}

impl ApiReply {
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }

    /// Nothing answered, or only the web server in front of a program that does not run (5xx).
    pub fn unreachable(&self) -> bool {
        self.error.is_some() && (self.http_status == 0 || self.http_status >= 500)
    }

    pub fn value(&self) -> Value {
        Value::Object(self.json.clone())
    }

    fn from_parsed(p: ParsedAnswer, http_status: i32) -> Self {
        Self {
            json: p.json,
            error: p.error,
            http_status,
            relogin: p.relogin,
            update_required: p.update_required,
        }
    }
}

/// Posts actions to `api.php` with the C++ app's envelope, headers and timeout.
#[derive(Clone)]
pub struct ApiClient {
    http: reqwest::Client,
    server_url: String,
}

impl std::fmt::Debug for ApiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiClient").field("server_url", &self.server_url).finish()
    }
}

impl ApiClient {
    /// `server_url` must be https (the token travels there); `cert_fp` pins its certificate.
    pub fn new(server_url: &str, cert_fp: &str) -> Result<Self, String> {
        if !server_url.starts_with("https://") {
            return Err("only https servers are allowed".to_string());
        }
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let mut builder = reqwest::Client::builder()
            .default_headers(headers)
            .user_agent(API_USER_AGENT)
            .connect_timeout(API_CONNECT_TIMEOUT)
            .read_timeout(API_TRANSFER_TIMEOUT)
            .dns_resolver(Arc::new(crate::names::Names))
            .redirect(reqwest::redirect::Policy::none());
        if !cert_fp.is_empty() {
            builder = builder.tls_backend_preconfigured(pinned_tls_config(cert_fp)?);
        }
        let http = builder.build().map_err(|e| e.to_string())?;
        Ok(Self {
            http,
            server_url: server_url.to_string(),
        })
    }

    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    /// `OvioraServer::post`: `a`, `client: "win:<version>"` and the token are added to `body`.
    pub async fn post(&self, action: &str, body: Map<String, Value>, version: &str, token: &str) -> ApiReply {
        let bytes = Zeroizing::new(build_request_body(action, body, version, Some(token)));
        self.send(bytes.to_vec().into(), !token.is_empty()).await
    }

    /// `OvioraServer::postSecret`: `secret` is spliced into the JSON text (never a JSON value) and the
    /// request buffer is wiped when the call is over.
    pub async fn post_secret(
        &self,
        action: &str,
        body: Map<String, Value>,
        version: &str,
        token: &str,
        key: &str,
        secret: &[u8],
    ) -> ApiReply {
        let base = Zeroizing::new(build_request_body(action, body, version, Some(token)));
        let Some(payload) = splice_secret_into_request(&base, key, secret) else {
            return ApiReply {
                error: Some("Sunucuya ulaşılamadı (invalid request)".to_string()),
                ..ApiReply::default()
            };
        };
        // reqwest takes the body by value: it gets its own copy, the spliced one is wiped on drop here
        let reply = self.send(payload.to_vec().into(), !token.is_empty()).await;
        drop(payload);
        reply
    }

    /// paket: one file of a server-hosted release (`downloadNext`: `GET ?a=file&h=<sha256>` with the login
    /// token in `X-Yakamoz-Token`, 60 s transfer timeout). The caller checks size and hash.
    pub async fn get_file(&self, sha256: &str, token: &str) -> Result<Vec<u8>, String> {
        self.get_kept("file", sha256, token).await
    }

    /// A profile picture (`GET ?a=avatar&h=<name>`): the user's own, a friend's, or one of a common group
    pub async fn get_avatar(&self, name: &str, token: &str) -> Result<Vec<u8>, String> {
        self.get_kept("avatar", name, token).await
    }

    async fn get_kept(&self, what: &str, name: &str, token: &str) -> Result<Vec<u8>, String> {
        let mut url = url::Url::parse(&self.server_url).map_err(|e| e.to_string())?;
        url.query_pairs_mut().clear().append_pair("a", what).append_pair("h", name);
        let response = self
            .http
            .get(url.as_str())
            .header("X-Yakamoz-Token", token)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| transport_error(&e))?;
        if !response.status().is_success() {
            return Err(format!("server replied: {}", response.status().as_u16()));
        }
        response.bytes().await.map(|b| b.to_vec()).map_err(|e| transport_error(&e))
    }

    /// One content-addressed file into `path` (large: straight to the disk), `progress` told what each piece adds.
    /// It fails when nothing comes for a minute, however long the whole takes.
    pub async fn get_file_to(&self, sha256: &str, token: &str, path: &std::path::Path, progress: &(dyn Fn(u64) + Send + Sync)) -> Result<(), String> {
        use std::io::Write as _;
        const QUIET: Duration = Duration::from_secs(60);
        let mut url = url::Url::parse(&self.server_url).map_err(|e| e.to_string())?;
        url.query_pairs_mut().clear().append_pair("a", "file").append_pair("h", sha256);
        let request = self.http.get(url.as_str()).header("X-Yakamoz-Token", token).timeout(Duration::from_secs(4 * 3600)).send();
        let mut response = tokio::time::timeout(QUIET, request).await.map_err(|_| "timeout".to_string())?.map_err(|e| transport_error(&e))?;
        if !response.status().is_success() {
            return Err(format!("server replied: {}", response.status().as_u16()));
        }
        let mut file = std::fs::File::create(path).map_err(|e| e.to_string())?;
        loop {
            let piece = tokio::time::timeout(QUIET, response.chunk()).await.map_err(|_| "timeout".to_string())?.map_err(|e| transport_error(&e))?;
            let Some(piece) = piece else { break };
            file.write_all(&piece).map_err(|e| e.to_string())?;
            progress(piece.len() as u64);
        }
        file.sync_all().map_err(|e| e.to_string())
    }

    /// Sends a request, again when no connection to the server came about: nothing was sent then, so nothing
    /// happens twice. A request that was on its way is never repeated.
    async fn reach(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response, reqwest::Error> {
        let mut request = request.build()?;
        for pause in API_CONNECT_PAUSES {
            let Some(again) = request.try_clone() else { break };
            match self.http.execute(request).await {
                Err(e) if e.is_connect() && transport_error(&e) != TLS_REFUSED => {
                    tokio::time::sleep(pause).await;
                    request = again;
                }
                answer => return answer,
            }
        }
        self.http.execute(request).await
    }

    async fn send(&self, body: reqwest::Body, has_token: bool) -> ApiReply {
        let response = match self.reach(self.http.post(&self.server_url).body(body)).await {
            Ok(r) => r,
            Err(e) => return ApiReply::from_parsed(parse_server_answer(b"", 0, Some(&transport_error(&e)), has_token), 0),
        };
        let status = response.status();
        let reason = status.canonical_reason().unwrap_or("").to_string();
        match response.bytes().await {
            Ok(bytes) => {
                // Qt reports an HTTP error status as a transport error unless the body names the error
                let transport = (!status.is_success()).then(|| format!("server replied: {} {reason}", status.as_u16()));
                let parsed = parse_server_answer(&bytes, i32::from(status.as_u16()), transport.as_deref(), has_token);
                ApiReply::from_parsed(parsed, i32::from(status.as_u16()))
            }
            Err(e) => ApiReply::from_parsed(
                parse_server_answer(b"", i32::from(status.as_u16()), Some(&transport_error(&e)), has_token),
                i32::from(status.as_u16()),
            ),
        }
    }
}

/// Not the server we trust: trying again changes nothing
const TLS_REFUSED: &str = "SSL handshake failed";

/// A short English reason like Qt's `errorString()` (shown inside the Turkish message).
pub fn transport_error(e: &reqwest::Error) -> String {
    let mut root: &dyn std::error::Error = e;
    while let Some(next) = root.source() {
        root = next;
    }
    if e.is_timeout() {
        "Operation timed out".to_string()
    } else if e.is_connect() {
        let text = root.to_string();
        if text.contains("certificate") || text.contains("Certificate") {
            TLS_REFUSED.to_string()
        } else {
            format!("Connection failed: {text}")
        }
    } else {
        root.to_string()
    }
}

/// The client for GitHub (release API and zip ranges): system certificate verification.
pub fn github_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(GITHUB_USER_AGENT)
        .connect_timeout(GITHUB_API_TIMEOUT)
        .read_timeout(GITHUB_RANGE_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())
}
