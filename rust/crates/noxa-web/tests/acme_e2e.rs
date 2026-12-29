//! End-to-end integration tests for built-in RFC 8555 ACME v2 + RFC 8737
//! `tls-alpn-01` automatic TLS in `noxa-web`, using an in-process loopback
//! mock ACME v2 CA over real HTTPS and TLS 1.3.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http::header::{CONTENT_TYPE, HOST, LOCATION};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1 as client_http1;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use noxa_config::WebConfig;
use noxa_web::{ACME_TLS_ALPN, AcmeOptions, BoxFuture, ControlServer, Info, Server, WsConn};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
    SanType,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{
    CertificateDer, CertificateSigningRequestDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName,
    UnixTime,
};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig, SignatureScheme};
use serde::Deserialize;
use time::OffsetDateTime;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use x509_parser::certification_request::X509CertificationRequest;
use x509_parser::prelude::{FromDer as _, GeneralName, X509Certificate};

struct StubControl;

impl ControlServer for StubControl {
    fn serve_external_conn(
        &self,
        mut conn: WsConn,
        _shutdown: watch::Receiver<bool>,
    ) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(async move {
            let _ = conn.close().await;
            Ok(())
        })
    }
}

/// Custom TLS client cert verifier used by the mock ACME CA when dialing back
/// with ALPN `acme-tls/1` to capture the ephemeral self-signed validation cert.
#[derive(Debug)]
struct CaptureChallengeCertVerifier {
    captured: Mutex<Option<Vec<u8>>>,
}

impl CaptureChallengeCertVerifier {
    fn new() -> Self {
        Self {
            captured: Mutex::new(None),
        }
    }

    fn take_leaf_der(&self) -> Option<Vec<u8>> {
        self.captured.lock().unwrap().take()
    }
}

impl ServerCertVerifier for CaptureChallengeCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        *self.captured.lock().unwrap() = Some(end_entity.as_ref().to_vec());
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        noxa_tlscert::provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug, Deserialize)]
struct JwsEnvelope {
    protected: String,
    payload: String,
    signature: String,
}

#[derive(Debug, Deserialize)]
struct EcJwk {
    crv: String,
    kty: String,
    x: String,
    y: String,
}

#[derive(Debug, Deserialize)]
struct JwsProtected {
    alg: String,
    nonce: String,
    url: String,
    jwk: Option<EcJwk>,
    kid: Option<String>,
}

struct MockOrder {
    host: String,
    token: String,
    authz_status: String,
    chall_status: String,
    order_status: String,
    cert_pem: Option<String>,
}

struct MockCaState {
    base_url: String,
    target_web_addr: Mutex<Option<SocketAddr>>,
    ca_cert_pem: String,
    ca_cert_der: CertificateDer<'static>,
    issuer: Issuer<'static, KeyPair>,
    nonce_seq: AtomicU64,
    active_nonces: Mutex<HashSet<String>>,
    inject_bad_nonce_once: Mutex<bool>,
    bad_nonce_injected: AtomicUsize,
    account_pubkey: Mutex<Option<Vec<u8>>>,
    account_thumbprint: Mutex<Option<String>>,
    account_contact: Mutex<Vec<String>>,
    order_seq: AtomicUsize,
    orders: Mutex<HashMap<usize, MockOrder>>,
    tls_alpn_validations: AtomicUsize,
    fail_orders: AtomicBool,
    leaf_validity_days: i64,
}

struct VerifiedJws {
    payload: Vec<u8>,
    new_key: Option<(Vec<u8>, String)>,
}

impl MockCaState {
    fn issue_nonce(&self) -> String {
        let n = self.nonce_seq.fetch_add(1, Ordering::Relaxed);
        let nonce = format!("mock-nonce-{n:08x}");
        self.active_nonces.lock().unwrap().insert(nonce.clone());
        nonce
    }

    fn consume_nonce(&self, nonce: &str) -> bool {
        self.active_nonces.lock().unwrap().remove(nonce)
    }

    fn verify_jws(
        &self,
        expected_url: &str,
        body: &[u8],
        expect_jwk: bool,
    ) -> Result<VerifiedJws, Response<Full<Bytes>>> {
        let env: JwsEnvelope = serde_json::from_slice(body)
            .map_err(|e| self.problem(StatusCode::BAD_REQUEST, "malformed", &e.to_string()))?;
        let protected_bytes = URL_SAFE_NO_PAD
            .decode(&env.protected)
            .map_err(|e| self.problem(StatusCode::BAD_REQUEST, "malformed", &e.to_string()))?;
        let protected: JwsProtected = serde_json::from_slice(&protected_bytes)
            .map_err(|e| self.problem(StatusCode::BAD_REQUEST, "malformed", &e.to_string()))?;

        if protected.alg != "ES256" {
            return Err(self.problem(
                StatusCode::BAD_REQUEST,
                "badSignatureAlgorithm",
                "want ES256",
            ));
        }
        if protected.url != expected_url {
            return Err(self.problem(
                StatusCode::BAD_REQUEST,
                "unauthorized",
                &format!("url mismatch: got {}, want {expected_url}", protected.url),
            ));
        }

        let mut inject = self.inject_bad_nonce_once.lock().unwrap();
        if *inject {
            *inject = false;
            drop(inject);
            // Consume the valid nonce and return badNonce with a fresh Replay-Nonce.
            let _ = self.consume_nonce(&protected.nonce);
            self.bad_nonce_injected.fetch_add(1, Ordering::Relaxed);
            return Err(self.problem(
                StatusCode::BAD_REQUEST,
                "badNonce",
                "simulated stale nonce for retry verification",
            ));
        }
        drop(inject);

        if !self.consume_nonce(&protected.nonce) {
            return Err(self.problem(
                StatusCode::BAD_REQUEST,
                "badNonce",
                "unknown or reused nonce",
            ));
        }

        let (pubkey_bytes, new_key_info) = if expect_jwk {
            let jwk = protected
                .jwk
                .as_ref()
                .ok_or_else(|| self.problem(StatusCode::BAD_REQUEST, "malformed", "missing jwk"))?;
            if jwk.kty != "EC" || jwk.crv != "P-256" {
                return Err(self.problem(StatusCode::BAD_REQUEST, "badPublicKey", "need P-256"));
            }
            let x = URL_SAFE_NO_PAD
                .decode(&jwk.x)
                .map_err(|_| self.problem(StatusCode::BAD_REQUEST, "badPublicKey", "bad x"))?;
            let y = URL_SAFE_NO_PAD
                .decode(&jwk.y)
                .map_err(|_| self.problem(StatusCode::BAD_REQUEST, "badPublicKey", "bad y"))?;
            if x.len() != 32 || y.len() != 32 {
                return Err(self.problem(StatusCode::BAD_REQUEST, "badPublicKey", "bad coord len"));
            }
            let mut uncompressed = Vec::with_capacity(65);
            uncompressed.push(0x04);
            uncompressed.extend_from_slice(&x);
            uncompressed.extend_from_slice(&y);
            let canonical = format!(
                r#"{{"crv":"P-256","kty":"EC","x":"{}","y":"{}"}}"#,
                jwk.x, jwk.y
            );
            let thumbprint = URL_SAFE_NO_PAD.encode(digest(&SHA256, canonical.as_bytes()).as_ref());
            (uncompressed.clone(), Some((uncompressed, thumbprint)))
        } else {
            let expected_kid = format!("{}/acct/1", self.base_url);
            if protected.kid.as_deref() != Some(expected_kid.as_str()) {
                return Err(self.problem(
                    StatusCode::UNAUTHORIZED,
                    "accountDoesNotExist",
                    "unexpected kid",
                ));
            }
            let pk =
                self.account_pubkey.lock().unwrap().clone().ok_or_else(|| {
                    self.problem(StatusCode::UNAUTHORIZED, "accountDoesNotExist", "")
                })?;
            (pk, None)
        };

        let sig_bytes = URL_SAFE_NO_PAD
            .decode(&env.signature)
            .map_err(|_| self.problem(StatusCode::BAD_REQUEST, "malformed", "bad signature b64"))?;
        let signing_input = format!("{}.{}", env.protected, env.payload);
        let verifier = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &pubkey_bytes);
        verifier
            .verify(signing_input.as_bytes(), &sig_bytes)
            .map_err(|_| {
                self.problem(StatusCode::FORBIDDEN, "unauthorized", "invalid ES256 sig")
            })?;

        let payload_bytes = if env.payload.is_empty() {
            Vec::new()
        } else {
            URL_SAFE_NO_PAD.decode(&env.payload).map_err(|_| {
                self.problem(StatusCode::BAD_REQUEST, "malformed", "bad payload b64")
            })?
        };
        Ok(VerifiedJws {
            payload: payload_bytes,
            new_key: new_key_info,
        })
    }

    fn problem(&self, status: StatusCode, kind: &str, detail: &str) -> Response<Full<Bytes>> {
        let body = serde_json::json!({
            "type": format!("urn:ietf:params:acme:error:{kind}"),
            "detail": detail,
        })
        .to_string();
        let mut resp = Response::new(Full::new(Bytes::from(body)));
        *resp.status_mut() = status;
        resp.headers_mut().insert(
            CONTENT_TYPE,
            http::HeaderValue::from_static("application/problem+json"),
        );
        resp.headers_mut().insert(
            "replay-nonce",
            http::HeaderValue::from_str(&self.issue_nonce()).unwrap(),
        );
        resp
    }

    fn json_response(
        &self,
        status: StatusCode,
        value: &serde_json::Value,
        location: Option<String>,
    ) -> Response<Full<Bytes>> {
        let mut resp = Response::new(Full::new(Bytes::from(value.to_string())));
        *resp.status_mut() = status;
        resp.headers_mut().insert(
            CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        resp.headers_mut().insert(
            "replay-nonce",
            http::HeaderValue::from_str(&self.issue_nonce()).unwrap(),
        );
        if let Some(loc) = location {
            resp.headers_mut()
                .insert(LOCATION, http::HeaderValue::from_str(&loc).unwrap());
        }
        resp
    }
}

async fn handle_mock_ca(req: Request<Incoming>, state: Arc<MockCaState>) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let full_url = format!("{}{path}", state.base_url);
    let body = req
        .into_body()
        .collect()
        .await
        .map(|c| c.to_bytes().to_vec())
        .unwrap_or_default();

    match (method, path.as_str()) {
        (Method::GET, "/directory") => state.json_response(
            StatusCode::OK,
            &serde_json::json!({
                "newNonce": format!("{}/new-nonce", state.base_url),
                "newAccount": format!("{}/new-acct", state.base_url),
                "newOrder": format!("{}/new-order", state.base_url),
            }),
            None,
        ),
        (Method::HEAD | Method::GET, "/new-nonce") => {
            let mut resp = Response::new(Full::new(Bytes::new()));
            *resp.status_mut() = StatusCode::OK;
            resp.headers_mut().insert(
                "replay-nonce",
                http::HeaderValue::from_str(&state.issue_nonce()).unwrap(),
            );
            resp
        }
        (Method::POST, "/new-acct") => {
            let verified = match state.verify_jws(&full_url, &body, true) {
                Ok(v) => v,
                Err(r) => return r,
            };
            #[derive(Deserialize)]
            struct AcctBody {
                #[serde(rename = "termsOfServiceAgreed")]
                tos: bool,
                #[serde(default)]
                contact: Vec<String>,
            }
            let acct: AcctBody = match serde_json::from_slice(&verified.payload) {
                Ok(v) => v,
                Err(e) => {
                    return state.problem(StatusCode::BAD_REQUEST, "malformed", &e.to_string());
                }
            };
            if !acct.tos {
                return state.problem(
                    StatusCode::FORBIDDEN,
                    "userActionRequired",
                    "must agree to TOS",
                );
            }
            if let Some((pk, tp)) = verified.new_key {
                *state.account_pubkey.lock().unwrap() = Some(pk);
                *state.account_thumbprint.lock().unwrap() = Some(tp);
            }
            *state.account_contact.lock().unwrap() = acct.contact;
            state.json_response(
                StatusCode::CREATED,
                &serde_json::json!({ "status": "valid" }),
                Some(format!("{}/acct/1", state.base_url)),
            )
        }
        (Method::POST, "/new-order") => {
            let VerifiedJws { payload, .. } = match state.verify_jws(&full_url, &body, false) {
                Ok(v) => v,
                Err(r) => return r,
            };
            #[derive(Deserialize)]
            struct Ident {
                #[serde(rename = "type")]
                kind: String,
                value: String,
            }
            #[derive(Deserialize)]
            struct OrderReq {
                identifiers: Vec<Ident>,
            }
            let req_order: OrderReq = match serde_json::from_slice(&payload) {
                Ok(v) => v,
                Err(e) => {
                    return state.problem(StatusCode::BAD_REQUEST, "malformed", &e.to_string());
                }
            };
            let Some(ident) = req_order.identifiers.first() else {
                return state.problem(StatusCode::BAD_REQUEST, "malformed", "no identifiers");
            };
            if ident.kind != "dns" {
                return state.problem(StatusCode::BAD_REQUEST, "unsupportedIdentifier", "need dns");
            }
            let id = state.order_seq.fetch_add(1, Ordering::Relaxed) + 1;
            if state.fail_orders.load(Ordering::Relaxed) {
                return state.problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "serverInternal",
                    "simulated CA failure for backoff test",
                );
            }
            let token = format!("tok-alpn-{id:04}-ABCDEF_012345");
            state.orders.lock().unwrap().insert(
                id,
                MockOrder {
                    host: ident.value.clone(),
                    token,
                    authz_status: "pending".to_owned(),
                    chall_status: "pending".to_owned(),
                    order_status: "pending".to_owned(),
                    cert_pem: None,
                },
            );
            state.json_response(
                StatusCode::CREATED,
                &serde_json::json!({
                    "status": "pending",
                    "identifiers": [{ "type": "dns", "value": ident.value }],
                    "authorizations": [format!("{}/authz/{id}", state.base_url)],
                    "finalize": format!("{}/finalize/{id}", state.base_url),
                }),
                Some(format!("{}/order/{id}", state.base_url)),
            )
        }
        (Method::POST, p) if p.starts_with("/authz/") => {
            let VerifiedJws { payload, .. } = match state.verify_jws(&full_url, &body, false) {
                Ok(v) => v,
                Err(r) => return r,
            };
            if !payload.is_empty() {
                return state.problem(
                    StatusCode::BAD_REQUEST,
                    "malformed",
                    "POST-as-GET requires empty payload",
                );
            }
            let id: usize = p.trim_start_matches("/authz/").parse().unwrap_or(0);
            let orders = state.orders.lock().unwrap();
            let Some(order) = orders.get(&id) else {
                return state.problem(StatusCode::NOT_FOUND, "malformed", "unknown authz");
            };
            state.json_response(
                StatusCode::OK,
                &serde_json::json!({
                    "status": order.authz_status,
                    "identifier": { "type": "dns", "value": order.host },
                    "challenges": [{
                        "type": "tls-alpn-01",
                        "url": format!("{}/chall/{id}", state.base_url),
                        "token": order.token,
                        "status": order.chall_status,
                    }],
                }),
                None,
            )
        }
        (Method::POST, p) if p.starts_with("/chall/") => {
            let VerifiedJws { payload, .. } = match state.verify_jws(&full_url, &body, false) {
                Ok(v) => v,
                Err(r) => return r,
            };
            if payload != b"{}" {
                return state.problem(
                    StatusCode::BAD_REQUEST,
                    "malformed",
                    "challenge trigger payload must be {}",
                );
            }
            let id: usize = p.trim_start_matches("/chall/").parse().unwrap_or(0);
            let (host, token) = {
                let orders = state.orders.lock().unwrap();
                let Some(order) = orders.get(&id) else {
                    return state.problem(StatusCode::NOT_FOUND, "malformed", "unknown chall");
                };
                (order.host.clone(), order.token.clone())
            };
            let thumbprint = state.account_thumbprint.lock().unwrap().clone().unwrap();
            let web_addr = state
                .target_web_addr
                .lock()
                .unwrap()
                .expect("target_web_addr must be set");

            // Actively dial back over TLS 1.3 with ALPN `acme-tls/1` + SNI `host`
            // and verify RFC 8737 critical `id-pe-acmeIdentifier` extension!
            if let Err(err) = validate_tls_alpn_01(web_addr, &host, &token, &thumbprint).await {
                let mut orders = state.orders.lock().unwrap();
                if let Some(o) = orders.get_mut(&id) {
                    o.authz_status = "invalid".to_owned();
                    o.chall_status = "invalid".to_owned();
                    o.order_status = "invalid".to_owned();
                }
                return state.problem(StatusCode::BAD_REQUEST, "incorrectResponse", &err);
            }

            state.tls_alpn_validations.fetch_add(1, Ordering::Relaxed);
            {
                let mut orders = state.orders.lock().unwrap();
                if let Some(o) = orders.get_mut(&id) {
                    o.authz_status = "valid".to_owned();
                    o.chall_status = "valid".to_owned();
                    o.order_status = "ready".to_owned();
                }
            }
            state.json_response(
                StatusCode::OK,
                &serde_json::json!({
                    "type": "tls-alpn-01",
                    "url": format!("{}/chall/{id}", state.base_url),
                    "token": token,
                    "status": "valid",
                }),
                None,
            )
        }
        (Method::POST, p) if p.starts_with("/order/") => {
            let VerifiedJws { payload, .. } = match state.verify_jws(&full_url, &body, false) {
                Ok(v) => v,
                Err(r) => return r,
            };
            if !payload.is_empty() {
                return state.problem(
                    StatusCode::BAD_REQUEST,
                    "malformed",
                    "POST-as-GET requires empty payload",
                );
            }
            let id: usize = p.trim_start_matches("/order/").parse().unwrap_or(0);
            let orders = state.orders.lock().unwrap();
            let Some(order) = orders.get(&id) else {
                return state.problem(StatusCode::NOT_FOUND, "malformed", "unknown order");
            };
            let mut obj = serde_json::json!({
                "status": order.order_status,
                "identifiers": [{ "type": "dns", "value": order.host }],
                "authorizations": [format!("{}/authz/{id}", state.base_url)],
                "finalize": format!("{}/finalize/{id}", state.base_url),
            });
            if order.cert_pem.is_some() {
                obj["certificate"] = serde_json::json!(format!("{}/cert/{id}", state.base_url));
            }
            state.json_response(StatusCode::OK, &obj, None)
        }
        (Method::POST, p) if p.starts_with("/finalize/") => {
            let VerifiedJws { payload, .. } = match state.verify_jws(&full_url, &body, false) {
                Ok(v) => v,
                Err(r) => return r,
            };
            #[derive(Deserialize)]
            struct FinReq {
                csr: String,
            }
            let fin: FinReq = match serde_json::from_slice(&payload) {
                Ok(v) => v,
                Err(e) => {
                    return state.problem(StatusCode::BAD_REQUEST, "malformed", &e.to_string());
                }
            };
            let csr_der = match URL_SAFE_NO_PAD.decode(&fin.csr) {
                Ok(v) => v,
                Err(e) => return state.problem(StatusCode::BAD_REQUEST, "badCSR", &e.to_string()),
            };
            let id: usize = p.trim_start_matches("/finalize/").parse().unwrap_or(0);
            let expected_host = {
                let orders = state.orders.lock().unwrap();
                let Some(o) = orders.get(&id) else {
                    return state.problem(StatusCode::NOT_FOUND, "malformed", "unknown order");
                };
                if o.order_status != "ready" {
                    return state.problem(
                        StatusCode::FORBIDDEN,
                        "orderNotReady",
                        "order not ready",
                    );
                }
                o.host.clone()
            };

            let (_, parsed_csr) = match X509CertificationRequest::from_der(&csr_der) {
                Ok(v) => v,
                Err(e) => return state.problem(StatusCode::BAD_REQUEST, "badCSR", &e.to_string()),
            };
            for cn in parsed_csr
                .certification_request_info
                .subject
                .iter_common_name()
            {
                let Ok(cn_str) = cn.as_str() else {
                    return state.problem(
                        StatusCode::BAD_REQUEST,
                        "badCSR",
                        "CSR CommonName is not valid UTF-8",
                    );
                };
                if !cn_str.eq_ignore_ascii_case(&expected_host) {
                    return state.problem(
                        StatusCode::BAD_REQUEST,
                        "badCSR",
                        &format!("CSR CommonName {cn_str:?} does not match {expected_host:?}"),
                    );
                }
            }

            let csr_der_ref = CertificateSigningRequestDer::from(csr_der.as_slice());
            let mut csr_params = match CertificateSigningRequestParams::from_der(&csr_der_ref) {
                Ok(v) => v,
                Err(e) => return state.problem(StatusCode::BAD_REQUEST, "badCSR", &e.to_string()),
            };
            let has_san = csr_params.params.subject_alt_names.iter().any(|san| {
                matches!(san, SanType::DnsName(name) if name.as_str().eq_ignore_ascii_case(&expected_host))
            });
            if !has_san {
                return state.problem(
                    StatusCode::BAD_REQUEST,
                    "badCSR",
                    "CSR missing expected DNS SAN",
                );
            }
            let now = OffsetDateTime::now_utc();
            csr_params.params.not_before = now - time::Duration::hours(1);
            csr_params.params.not_after = now + time::Duration::days(state.leaf_validity_days);
            csr_params.params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
            csr_params.params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];

            let leaf_cert = match csr_params.signed_by(&state.issuer) {
                Ok(c) => c,
                Err(e) => {
                    return state.problem(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "serverInternal",
                        &e.to_string(),
                    );
                }
            };
            let leaf_pem = pem::encode(&pem::Pem::new(
                "CERTIFICATE",
                leaf_cert.der().as_ref().to_vec(),
            ));
            let full_chain = format!("{leaf_pem}{}", state.ca_cert_pem);

            {
                let mut orders = state.orders.lock().unwrap();
                if let Some(o) = orders.get_mut(&id) {
                    o.order_status = "valid".to_owned();
                    o.cert_pem = Some(full_chain);
                }
            }

            state.json_response(
                StatusCode::OK,
                &serde_json::json!({
                    "status": "valid",
                    "identifiers": [{ "type": "dns", "value": expected_host }],
                    "authorizations": [format!("{}/authz/{id}", state.base_url)],
                    "finalize": format!("{}/finalize/{id}", state.base_url),
                    "certificate": format!("{}/cert/{id}", state.base_url),
                }),
                None,
            )
        }
        (Method::POST, p) if p.starts_with("/cert/") => {
            let VerifiedJws { payload, .. } = match state.verify_jws(&full_url, &body, false) {
                Ok(v) => v,
                Err(r) => return r,
            };
            if !payload.is_empty() {
                return state.problem(
                    StatusCode::BAD_REQUEST,
                    "malformed",
                    "POST-as-GET requires empty payload",
                );
            }
            let id: usize = p.trim_start_matches("/cert/").parse().unwrap_or(0);
            let orders = state.orders.lock().unwrap();
            let Some(chain) = orders.get(&id).and_then(|o| o.cert_pem.clone()) else {
                return state.problem(StatusCode::NOT_FOUND, "malformed", "cert not ready");
            };
            let mut resp = Response::new(Full::new(Bytes::from(chain)));
            *resp.status_mut() = StatusCode::OK;
            resp.headers_mut().insert(
                CONTENT_TYPE,
                http::HeaderValue::from_static("application/pem-certificate-chain"),
            );
            resp.headers_mut().insert(
                "replay-nonce",
                http::HeaderValue::from_str(&state.issue_nonce()).unwrap(),
            );
            resp
        }
        _ => state.problem(StatusCode::NOT_FOUND, "malformed", "unknown endpoint"),
    }
}

async fn validate_tls_alpn_01(
    addr: SocketAddr,
    host: &str,
    token: &str,
    thumbprint: &str,
) -> Result<(), String> {
    let verifier = Arc::new(CaptureChallengeCertVerifier::new());
    let mut cfg = ClientConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("tls13 client cfg: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::clone(&verifier) as Arc<dyn ServerCertVerifier>)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![ACME_TLS_ALPN.to_vec()];

    let connector = TlsConnector::from(Arc::new(cfg));
    let tcp = TcpStream::connect(addr)
        .await
        .map_err(|e| format!("connect web server {addr}: {e}"))?;
    let sni = ServerName::try_from(host.to_owned()).map_err(|e| format!("sni: {e}"))?;
    let tls_stream = connector
        .connect(sni, tcp)
        .await
        .map_err(|e| format!("acme-tls/1 handshake failed: {e}"))?;

    if tls_stream.get_ref().1.alpn_protocol() != Some(ACME_TLS_ALPN) {
        return Err(format!(
            "expected negotiated ALPN acme-tls/1, got {:?}",
            tls_stream.get_ref().1.alpn_protocol()
        ));
    }
    let cert_der = verifier
        .take_leaf_der()
        .ok_or_else(|| "server presented no challenge certificate".to_owned())?;
    let (_, parsed) =
        X509Certificate::from_der(&cert_der).map_err(|e| format!("parse challenge cert: {e}"))?;

    // Verify SAN contains exact DNS name.
    let san = parsed
        .subject_alternative_name()
        .map_err(|e| format!("parse SAN: {e}"))?
        .ok_or_else(|| "challenge cert missing SAN".to_owned())?;
    if san.value.general_names.len() != 1
        || !matches!(san.value.general_names[0], GeneralName::DNSName(n) if n.eq_ignore_ascii_case(host))
    {
        return Err(format!(
            "challenge cert SAN mismatch: {:?}",
            san.value.general_names
        ));
    }

    // Verify critical RFC 8737 OID 1.3.6.1.5.5.7.1.31 == DER OCTET STRING(SHA-256(token.thumbprint)).
    let ext = parsed
        .extensions()
        .iter()
        .find(|e| e.oid.to_id_string() == "1.3.6.1.5.5.7.1.31")
        .ok_or_else(|| "challenge cert missing id-pe-acmeIdentifier".to_owned())?;
    if !ext.critical {
        return Err("id-pe-acmeIdentifier extension MUST be critical".to_owned());
    }
    let key_auth = format!("{token}.{thumbprint}");
    let sum = digest(&SHA256, key_auth.as_bytes());
    let mut expected = Vec::with_capacity(34);
    expected.push(0x04);
    expected.push(0x20);
    expected.extend_from_slice(sum.as_ref());
    if ext.value != expected.as_slice() {
        return Err("id-pe-acmeIdentifier digest mismatch".to_owned());
    }
    Ok(())
}

struct MockAcmeCa {
    state: Arc<MockCaState>,
    shutdown_tx: watch::Sender<bool>,
}

impl MockAcmeCa {
    async fn start(inject_bad_nonce: bool, leaf_validity_days: i64) -> Self {
        // Generate self-signed test CA.
        let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "noXa Mock ACME Root CA");
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let ca_cert_der = ca_cert.der().clone();
        let ca_cert_pem = pem::encode(&pem::Pem::new("CERTIFICATE", ca_cert_der.as_ref().to_vec()));
        let issuer = Issuer::new(ca_params, ca_key);

        // Sign HTTPS server cert for 127.0.0.1 for the mock ACME CA itself.
        let srv_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut srv_params = CertificateParams::default();
        srv_params
            .subject_alt_names
            .push(SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        srv_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let srv_cert = srv_params.signed_by(&srv_key, &issuer).unwrap();

        let tls_cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![srv_cert.der().clone(), ca_cert_der.clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(srv_key.serialized_der().to_vec())),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("https://127.0.0.1:{}", addr.port());

        let state = Arc::new(MockCaState {
            base_url,
            target_web_addr: Mutex::new(None),
            ca_cert_pem,
            ca_cert_der,
            issuer,
            nonce_seq: AtomicU64::new(1),
            active_nonces: Mutex::new(HashSet::new()),
            inject_bad_nonce_once: Mutex::new(inject_bad_nonce),
            bad_nonce_injected: AtomicUsize::new(0),
            account_pubkey: Mutex::new(None),
            account_thumbprint: Mutex::new(None),
            account_contact: Mutex::new(Vec::new()),
            order_seq: AtomicUsize::new(0),
            orders: Mutex::new(HashMap::new()),
            tls_alpn_validations: AtomicUsize::new(0),
            fail_orders: AtomicBool::new(false),
            leaf_validity_days,
        });

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let bg_state = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                let accept = tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, _)) = accept else {
                    continue;
                };
                let acceptor = acceptor.clone();
                let st = Arc::clone(&bg_state);
                tokio::spawn(async move {
                    let Ok(tls_stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    let io = TokioIo::new(tls_stream);
                    let svc = service_fn(move |req| {
                        let st = Arc::clone(&st);
                        async move { Ok::<_, std::convert::Infallible>(handle_mock_ca(req, st).await) }
                    });
                    let _ = server_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        Self { state, shutdown_tx }
    }

    fn set_target_web_addr(&self, addr: SocketAddr) {
        *self.state.target_web_addr.lock().unwrap() = Some(addr);
    }

    fn acme_options(&self, renewal_check_interval: Duration) -> AcmeOptions {
        AcmeOptions {
            directory_url: format!("{}/directory", self.state.base_url),
            root_certs: Some(vec![self.state.ca_cert_der.clone()]),
            http_timeout: Duration::from_secs(10),
            poll_interval: Duration::from_millis(10),
            order_timeout: Duration::from_secs(15),
            renewal_check_interval,
            renewal_retry_backoff: Duration::from_millis(50),
        }
    }

    fn mint_leaf_bundle(
        &self,
        host: &str,
        not_before: OffsetDateTime,
        not_after: OffsetDateTime,
    ) -> Vec<u8> {
        let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params = CertificateParams::new(vec![host.to_owned()]).unwrap();
        params.not_before = not_before;
        params.not_after = not_after;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let leaf_cert = params.signed_by(&leaf_key, &self.state.issuer).unwrap();

        let key_pem = pem::encode(&pem::Pem::new(
            "PRIVATE KEY",
            leaf_key.serialized_der().to_vec(),
        ));
        let leaf_pem = pem::encode(&pem::Pem::new(
            "CERTIFICATE",
            leaf_cert.der().as_ref().to_vec(),
        ));
        format!("{key_pem}{leaf_pem}{}", self.state.ca_cert_pem).into_bytes()
    }

    fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
    }
}

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_test_dirs(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("noxa-acme-e2e-{tag}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app_dir = root.join("app");
    let cache_dir = root.join("acme-cache");
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(app_dir.join("index.html"), b"<!doctype html>ok").unwrap();
    (root, app_dir, cache_dir)
}

fn acme_web_config(app_dir: &Path, cache_dir: &Path) -> WebConfig {
    WebConfig {
        enabled: true,
        addr: "127.0.0.1:0".into(),
        public_url: "https://chat.example.test".into(),
        acme: true,
        acme_email: "ops@chat.example.test".into(),
        acme_cache_dir: cache_dir.to_string_lossy().into_owned(),
        app_dir: app_dir.to_string_lossy().into_owned(),
        ws_connections_per_ip: 8,
        ws_attempts_per_minute: 30,
        ..WebConfig::default()
    }
}

async fn https_get_info(
    addr: SocketAddr,
    sni_host: &str,
    ca_cert_der: CertificateDer<'static>,
) -> Result<(StatusCode, Info, CertificateDer<'static>), String> {
    let mut roots = RootCertStore::empty();
    roots
        .add(ca_cert_der)
        .map_err(|e| format!("add root: {e}"))?;
    let mut tls_cfg = ClientConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|e| format!("client cfg: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];

    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let tcp = TcpStream::connect(addr)
        .await
        .map_err(|e| format!("tcp connect: {e}"))?;
    let server_name = ServerName::try_from(sni_host.to_owned()).map_err(|e| format!("sni: {e}"))?;
    let tls_stream = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| format!("tls connect: {e}"))?;
    let peer_leaf = tls_stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certs| certs.first().cloned())
        .ok_or_else(|| "missing peer certificate".to_owned())?;

    let io = TokioIo::new(tls_stream);
    let (mut sender, conn) = client_http1::handshake(io)
        .await
        .map_err(|e| format!("http1 handshake: {e}"))?;
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = Request::builder()
        .method(Method::GET)
        .uri("/api/v1/web/info")
        .header(HOST, sni_host)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| format!("send request: {e}"))?;
    let status = resp.status();
    let body = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| format!("read body: {e}"))?
        .to_bytes();
    conn_task.abort();

    let info: Info = serde_json::from_slice(&body).map_err(|e| format!("parse info JSON: {e}"))?;
    Ok((status, info, peer_leaf))
}

#[tokio::test]
async fn acme_full_lifecycle_issue_singleflight_cache_reload_and_sni_enforcement() {
    let (root, app_dir, cache_dir) = temp_test_dirs("lifecycle");
    let ca = MockAcmeCa::start(true, 90).await;
    let cfg = acme_web_config(&app_dir, &cache_dir);
    let opts = ca.acme_options(Duration::from_secs(3600));

    let srv = Arc::new(
        Server::new_with_acme_options(
            cfg.clone(),
            "noXa ACME Test",
            Some(Arc::new(StubControl)),
            opts.clone(),
        )
        .unwrap(),
    );
    assert!(srv.has_tls());

    let (addr_tx, addr_rx) = oneshot::channel();
    let bg = Arc::clone(&srv);
    let srv_task = tokio::spawn(async move { bg.start_notifying(Some(addr_tx)).await });
    let web_addr = addr_rx.await.unwrap();
    ca.set_target_web_addr(web_addr);

    // Fire 3 concurrent HTTPS handshakes on a cold cache to verify singleflight deduplication.
    let ca_der = ca.state.ca_cert_der.clone();
    let (r1, r2, r3) = tokio::join!(
        https_get_info(web_addr, "chat.example.test", ca_der.clone()),
        https_get_info(web_addr, "chat.example.test", ca_der.clone()),
        https_get_info(web_addr, "chat.example.test", ca_der.clone()),
    );
    for (idx, res) in [r1, r2, r3].into_iter().enumerate() {
        let (status, info, leaf) = res.unwrap_or_else(|e| panic!("client {idx} failed: {e}"));
        assert_eq!(status, StatusCode::OK);
        assert_eq!(info.server_name, "noXa ACME Test");
        assert_eq!(info.rp_id, "chat.example.test");
        let (_, parsed) = X509Certificate::from_der(leaf.as_ref()).unwrap();
        assert!(
            parsed.validity().not_after.to_datetime()
                > OffsetDateTime::now_utc() + time::Duration::days(60)
        );
    }

    // Verify badNonce retry occurred, contact email was sent, and singleflight issued exactly 1 order.
    assert_eq!(ca.state.bad_nonce_injected.load(Ordering::Relaxed), 1);
    assert_eq!(ca.state.order_seq.load(Ordering::Relaxed), 1);
    assert_eq!(ca.state.tls_alpn_validations.load(Ordering::Relaxed), 1);
    assert_eq!(
        *ca.state.account_contact.lock().unwrap(),
        vec!["mailto:ops@chat.example.test".to_owned()]
    );

    // Verify cached files exist with strict 0600 permissions on Unix.
    let account_path = cache_dir.join("acme_account+key");
    let cert_path = cache_dir.join("chat.example.test");
    assert!(account_path.is_file());
    assert!(cert_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&account_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&cert_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Non-whitelisted SNI must be rejected without creating a new ACME order.
    assert!(
        https_get_info(web_addr, "evil.example.test", ca_der.clone())
            .await
            .is_err()
    );
    assert_eq!(ca.state.order_seq.load(Ordering::Relaxed), 1);

    // Stale acme-tls/1 probe after challenge completion must fail at the TLS handshake itself
    // (proving both that the challenge cert was removed and that production leaf certs are never
    // served on acme-tls/1).
    let completed_token = ca
        .state
        .orders
        .lock()
        .unwrap()
        .get(&1)
        .unwrap()
        .token
        .clone();
    let completed_thumbprint = ca.state.account_thumbprint.lock().unwrap().clone().unwrap();
    let stale_err = validate_tls_alpn_01(
        web_addr,
        "chat.example.test",
        &completed_token,
        &completed_thumbprint,
    )
    .await
    .unwrap_err();
    assert!(
        stale_err.contains("acme-tls/1 handshake failed"),
        "expected TLS handshake failure after challenge removal, got: {stale_err}"
    );

    srv.shutdown(Duration::from_secs(3)).await.unwrap();
    srv_task.await.unwrap().unwrap();

    // Restart a fresh server against the same DirCache: must serve immediately without re-issuing.
    let srv2 = Arc::new(
        Server::new_with_acme_options(cfg, "noXa ACME Reloaded", Some(Arc::new(StubControl)), opts)
            .unwrap(),
    );
    let (addr_tx2, addr_rx2) = oneshot::channel();
    let bg2 = Arc::clone(&srv2);
    let srv_task2 = tokio::spawn(async move { bg2.start_notifying(Some(addr_tx2)).await });
    let web_addr2 = addr_rx2.await.unwrap();
    ca.set_target_web_addr(web_addr2);

    let (status, info, _) = https_get_info(web_addr2, "chat.example.test", ca_der)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(info.server_name, "noXa ACME Reloaded");
    assert_eq!(
        ca.state.order_seq.load(Ordering::Relaxed),
        1,
        "restart must reuse cached certificate without issuing a new ACME order"
    );

    srv2.shutdown(Duration::from_secs(3)).await.unwrap();
    srv_task2.await.unwrap().unwrap();
    ca.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn acme_auto_renews_near_expiry_cached_certificate() {
    let (root, app_dir, cache_dir) = temp_test_dirs("renewal");
    let ca = MockAcmeCa::start(false, 90).await;

    // Seed DirCache with a valid 90-day cert that expires in 5 days (< 30 day threshold).
    let now = OffsetDateTime::now_utc();
    let near_expiry_bundle = ca.mint_leaf_bundle(
        "chat.example.test",
        now - time::Duration::days(85),
        now + time::Duration::days(5),
    );
    let cache = noxa_web::DirCache::open(&cache_dir).unwrap();
    cache.put("chat.example.test", &near_expiry_bundle).unwrap();

    let cfg = acme_web_config(&app_dir, &cache_dir);
    let opts = ca.acme_options(Duration::from_millis(50));

    let srv = Arc::new(
        Server::new_with_acme_options(cfg, "noXa ACME Renew", Some(Arc::new(StubControl)), opts)
            .unwrap(),
    );
    let (addr_tx, addr_rx) = oneshot::channel();
    let bg = Arc::clone(&srv);
    let srv_task = tokio::spawn(async move { bg.start_notifying(Some(addr_tx)).await });
    let web_addr = addr_rx.await.unwrap();
    ca.set_target_web_addr(web_addr);

    // Wait for background renewal to replace the near-expiry cert with a fresh 90-day cert.
    let ca_der = ca.state.ca_cert_der.clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok((status, _, leaf)) =
            https_get_info(web_addr, "chat.example.test", ca_der.clone()).await
            && status == StatusCode::OK
        {
            let (_, parsed) = X509Certificate::from_der(leaf.as_ref()).unwrap();
            if parsed.validity().not_after.to_datetime()
                > OffsetDateTime::now_utc() + time::Duration::days(60)
            {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for background ACME renewal (orders={})",
            ca.state.order_seq.load(Ordering::Relaxed)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert!(ca.state.order_seq.load(Ordering::Relaxed) >= 1);
    assert!(ca.state.tls_alpn_validations.load(Ordering::Relaxed) >= 1);

    // Shutdown drains the in-flight ACME task (including spawn_blocking cache persistence).
    srv.shutdown(Duration::from_secs(3)).await.unwrap();
    srv_task.await.unwrap().unwrap();

    // Confirm renewed certificate was persisted to DirCache.
    let persisted = cache.get("chat.example.test").unwrap().unwrap();
    assert_ne!(persisted.as_slice(), near_expiry_bundle.as_slice());

    ca.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn acme_mock_ca_rejects_rcgen_default_common_name_in_csr() {
    let ca = MockAcmeCa::start(false, 90).await;

    // Seed an account and ready order directly in the mock CA state.
    let acct_rng = aws_lc_rs::rand::SystemRandom::new();
    let acct_doc = aws_lc_rs::signature::EcdsaKeyPair::generate_pkcs8(
        &aws_lc_rs::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &acct_rng,
    )
    .unwrap();
    let acct_kp = aws_lc_rs::signature::EcdsaKeyPair::from_pkcs8(
        &aws_lc_rs::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        acct_doc.as_ref(),
    )
    .unwrap();
    use aws_lc_rs::signature::KeyPair as _;
    *ca.state.account_pubkey.lock().unwrap() = Some(acct_kp.public_key().as_ref().to_vec());
    ca.state.orders.lock().unwrap().insert(
        1,
        MockOrder {
            host: "chat.example.test".to_owned(),
            token: "tok-1".to_owned(),
            authz_status: "valid".to_owned(),
            chall_status: "valid".to_owned(),
            order_status: "ready".to_owned(),
            cert_pem: None,
        },
    );

    // Build a CSR WITHOUT clearing rcgen's default CN ("rcgen self signed cert").
    let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let bad_csr_params = CertificateParams::new(vec!["chat.example.test".to_owned()]).unwrap();
    let bad_csr = bad_csr_params.serialize_request(&leaf_key).unwrap();
    let finalize_url = format!("{}/finalize/1", ca.state.base_url);
    let nonce = ca.state.issue_nonce();
    let protected_b64 = URL_SAFE_NO_PAD.encode(
        serde_json::json!({
            "alg": "ES256",
            "kid": format!("{}/acct/1", ca.state.base_url),
            "nonce": nonce,
            "url": finalize_url,
        })
        .to_string(),
    );
    let payload_b64 = URL_SAFE_NO_PAD.encode(
        serde_json::json!({
            "csr": URL_SAFE_NO_PAD.encode(bad_csr.der().as_ref()),
        })
        .to_string(),
    );
    let signing_input = format!("{protected_b64}.{payload_b64}");
    let sig = acct_kp.sign(&acct_rng, signing_input.as_bytes()).unwrap();
    let jws_body = serde_json::json!({
        "protected": protected_b64,
        "payload": payload_b64,
        "signature": URL_SAFE_NO_PAD.encode(sig.as_ref()),
    })
    .to_string();

    let mut roots = RootCertStore::empty();
    roots.add(ca.state.ca_cert_der.clone()).unwrap();
    let tls_cfg = ClientConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let parsed_base = url::Url::parse(&ca.state.base_url).unwrap();
    let port = parsed_base.port().unwrap();
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let tls_stream = connector
        .connect(ServerName::try_from("127.0.0.1".to_owned()).unwrap(), tcp)
        .await
        .unwrap();
    let (mut sender, conn) = client_http1::handshake(TokioIo::new(tls_stream))
        .await
        .unwrap();
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::POST)
        .uri("/finalize/1")
        .header(HOST, format!("127.0.0.1:{port}"))
        .header(CONTENT_TYPE, "application/jose+json")
        .body(Full::new(Bytes::from(jws_body)))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status();
    let resp_body = resp.into_body().collect().await.unwrap().to_bytes();
    conn_task.abort();

    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body_text = String::from_utf8_lossy(&resp_body);
    assert!(
        body_text.contains("badCSR") && body_text.contains("rcgen self signed cert"),
        "expected badCSR rejecting rcgen default CN, got: {body_text}"
    );

    ca.shutdown();
}

#[tokio::test]
async fn acme_per_host_failure_backoff_prevents_order_storm() {
    let (root, app_dir, cache_dir) = temp_test_dirs("backoff");
    let ca = MockAcmeCa::start(false, 90).await;
    ca.state.fail_orders.store(true, Ordering::Relaxed);

    let cfg = acme_web_config(&app_dir, &cache_dir);
    let mut opts = ca.acme_options(Duration::from_secs(3600));
    opts.renewal_retry_backoff = Duration::from_secs(10);

    let srv = Arc::new(
        Server::new_with_acme_options(cfg, "noXa ACME Backoff", Some(Arc::new(StubControl)), opts)
            .unwrap(),
    );
    let (addr_tx, addr_rx) = oneshot::channel();
    let bg = Arc::clone(&srv);
    let srv_task = tokio::spawn(async move { bg.start_notifying(Some(addr_tx)).await });
    let web_addr = addr_rx.await.unwrap();
    ca.set_target_web_addr(web_addr);

    let ca_der = ca.state.ca_cert_der.clone();
    // Fire 5 sequential HTTPS handshakes against a failing CA: only the first
    // should create an ACME order; subsequent handshakes must hit failure backoff.
    for _ in 0..5 {
        assert!(
            https_get_info(web_addr, "chat.example.test", ca_der.clone())
                .await
                .is_err()
        );
    }
    assert_eq!(
        ca.state.order_seq.load(Ordering::Relaxed),
        1,
        "failure backoff must prevent repeated CA orders during cooldown"
    );

    srv.shutdown(Duration::from_secs(3)).await.unwrap();
    srv_task.await.unwrap().unwrap();
    ca.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}
