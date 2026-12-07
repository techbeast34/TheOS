//! Certificate pinning: the host's certificate is self-signed, so both the
//! WebView2 window and the `/eyes` client accept exactly one certificate, the
//! one whose SHA-256 (over its DER) matches the configured fingerprint.

use base64::{engine::general_purpose::STANDARD, Engine};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2_14, COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW,
    COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_CANCEL,
};
use webview2_com::ServerCertificateErrorDetectedEventHandler;
use windows::core::{Interface, PWSTR};
use wry::WebViewExtWindows;

/// Lowercase hex without separators.
pub fn normalize(fp: &str) -> String {
    fp.chars().filter(|c| c.is_ascii_hexdigit()).map(|c| c.to_ascii_lowercase()).collect()
}

pub fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der).iter().map(|b| format!("{b:02x}")).collect()
}

/// The DER inside the first PEM block.
fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    let body: String = pem
        .lines()
        .skip_while(|l| !l.starts_with("-----BEGIN"))
        .skip(1)
        .take_while(|l| !l.starts_with("-----END"))
        .collect();
    STANDARD.decode(body.trim()).ok()
}

/// WebView2: on a certificate error, allow only the pinned certificate.
/// ICoreWebView2_14 (runtime 1.0.1245+) is the first with this event.
pub fn install(webview: &wry::WebView, pinned: String) -> anyhow::Result<()> {
    let core = webview.webview().cast::<ICoreWebView2_14>()?;
    let handler = ServerCertificateErrorDetectedEventHandler::create(Box::new(move |_, args| {
        let Some(args) = args else { return Ok(()) };
        let cert = unsafe { args.ServerCertificate()? };
        let mut pem = PWSTR::null();
        unsafe { cert.ToPemEncoding(&mut pem)? };
        let pem = webview2_com::take_pwstr(pem);
        let ok = pem_to_der(&pem).is_some_and(|der| fingerprint(&der) == pinned);
        let action = if ok { COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW } else { COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_CANCEL };
        unsafe { args.SetAction(action) }
    }));
    let mut token = 0i64;
    unsafe { core.add_ServerCertificateErrorDetected(&handler, &mut token)? };
    Ok(())
}

/// rustls: the certificate must hash to the pin; the handshake signatures are
/// still checked against that certificate's key.
#[derive(Debug)]
struct Pinned {
    fp: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(&self, end_entity: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        if fingerprint(end_entity.as_ref()) == self.fp {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("certificate does not match the pinned fingerprint".into()))
        }
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

pub fn client_config(fp: &str) -> anyhow::Result<Arc<rustls::ClientConfig>> {
    // ring, not aws-lc (which needs cmake/nasm to cross-build). Its "no post-quantum"
    // deprecation doesn't matter for one pinned self-signed host on a host-only link.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { fp: fp.to_string(), provider }))
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}
