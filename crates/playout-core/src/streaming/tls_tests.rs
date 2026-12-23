// Port of src/main/streaming/tls.test.ts.

use std::sync::Arc;

use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::traits::PublicKeyParts;
use rsa::RsaPrivateKey;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::sign::CertifiedKey;

use super::tls::{
    certificate_fingerprint, ensure_host_certificate, read_validity, same_fingerprint, CERT_FILE,
    KEY_FILE,
};

fn is_fingerprint(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[tokio::test]
async fn ensure_host_certificate_creates_a_ten_year_rsa_2048_certificate_once_and_reuses_it() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let (a, b) = tokio::join!(ensure_host_certificate(dir), ensure_host_certificate(dir));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(b == a);

    let der = CertificateDer::from_pem_slice(a.cert.as_bytes()).unwrap();
    // `x509.publicKey`: the certificate's key is the private key's (as keys_match says), which has 2048 bits.
    let key = PrivateKeyDer::from_pem_slice(a.key.as_bytes()).unwrap();
    let signing = rustls::crypto::ring::sign::any_supported_type(&key).unwrap();
    CertifiedKey::new(vec![der.clone()], signing)
        .keys_match()
        .unwrap();
    let private = RsaPrivateKey::from_pkcs1_pem(&a.key).unwrap();
    assert_eq!(private.n().bits(), 2048);

    let validity = read_validity(&der).unwrap();
    let years = (validity.not_after - validity.not_before) as f64 / (365.0 * 86_400.0);
    assert!(years > 9.9, "{years}");
    assert!(is_fingerprint(&a.fingerprint));
    assert_eq!(a.fingerprint, certificate_fingerprint(&a.cert).unwrap());
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    assert_eq!(read(CERT_FILE), a.cert);
    assert!(read(KEY_FILE) == a.key);

    let again = ensure_host_certificate(dir).await.unwrap();
    assert_eq!(again.fingerprint, a.fingerprint);
}

#[tokio::test]
async fn ensure_host_certificate_makes_a_new_certificate_when_the_files_are_damaged() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let first = ensure_host_certificate(dir).await.unwrap();
    std::fs::write(dir.join(CERT_FILE), "garbage").unwrap();
    let second = ensure_host_certificate(dir).await.unwrap();
    assert_ne!(second.fingerprint, first.fingerprint);
    assert_eq!(
        certificate_fingerprint(&second.cert).unwrap(),
        second.fingerprint
    );
}

/// The certificate is written by hand here (the TS had a library for it), so it is also given to a strict reader:
/// signed by its own key, and good for a TLS server until it expires.
#[tokio::test]
async fn ensure_host_certificate_makes_a_certificate_a_strict_verifier_accepts() {
    let temp = tempfile::tempdir().unwrap();
    let made = ensure_host_certificate(temp.path()).await.unwrap();
    let der = CertificateDer::from_pem_slice(made.cert.as_bytes()).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der.clone()).unwrap();
    // rustls marks it deprecated only for lacking post-quantum key exchange.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .build()
    .unwrap();
    // It names no server (clients pin it), so the name is the one thing a verifier can hold against it: everything
    // before that check (the encoding, the dates, the usage, the signature) passed.
    let refused = rustls::client::danger::ServerCertVerifier::verify_server_cert(
        &*verifier,
        &der,
        &[],
        &ServerName::try_from("playout.test").unwrap(),
        &[],
        UnixTime::now(),
    )
    .unwrap_err();
    assert!(
        matches!(
            refused,
            rustls::Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName
                    | rustls::CertificateError::NotValidForNameContext { .. }
            )
        ),
        "{refused:?}"
    );
    rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![der],
            PrivateKeyDer::from_pem_slice(made.key.as_bytes()).unwrap(),
        )
        .unwrap();
}

#[test]
fn same_fingerprint_ignores_case_and_separators() {
    let fp = "ab".repeat(32);
    let separated = vec!["AB"; 32].join(":");
    assert!(same_fingerprint(&fp, &separated));
    assert!(!same_fingerprint(&fp, &"cd".repeat(32)));
    assert!(!same_fingerprint("", ""));
}
