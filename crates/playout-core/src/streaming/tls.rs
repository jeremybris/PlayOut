//! The host's TLS identity. A self-signed certificate is enough: clients never trust it through a CA, they pin its
//! SHA-256 fingerprint when they pair (the PIN proof is bound to it), so the certificate has to stay the same for as
//! long as the pairings should last. That is why it is made once, valid for ten years, and kept in userData.
//!
//! PORT-NOTE: the TypeScript made the certificate with the npm package `selfsigned` (node-forge). Here the RSA key
//! comes from the `rsa` crate and the certificate, one fixed shape, is written as DER below, with the same names,
//! extensions and algorithms. Both files keep the format of the original (PKCS#1 and X.509 PEM, CRLF line ends), so an
//! existing install keeps its certificate, and with it its pairings.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, bail};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use chrono::{DateTime, Datelike, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use rand::rngs::OsRng;
use rand::RngCore;
use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
use rsa::pkcs8::EncodePublicKey;
use rsa::{Pkcs1v15Sign, RsaPrivateKey};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use sha2::{Digest, Sha256};

use crate::i18n::t_main;

pub const KEY_FILE: &str = "host-key.pem";
pub const CERT_FILE: &str = "host-cert.pem";
const VALID_DAYS: i64 = 3650;
const KEY_BITS: usize = 2048;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct HostCertificate {
    /// The private key, PEM.
    pub key: String,
    /// The certificate, PEM.
    pub cert: String,
    /// SHA-256 of the DER certificate, lowercase hex without separators.
    pub fingerprint: String,
}

impl std::fmt::Debug for HostCertificate {
    // The private key stays out of logs and panic messages.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostCertificate")
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

/// SHA-256 of a certificate given as PEM text, lowercase hex: the value clients pin. An error when the text holds no
/// certificate.
///
/// PORT-NOTE: the TS function took PEM text or DER bytes; [`certificate_fingerprint_der`] is the second form.
pub fn certificate_fingerprint(cert: &str) -> anyhow::Result<String> {
    let certificate = CertificateDer::from_pem_slice(cert.as_bytes())
        .map_err(|err| anyhow!("not a certificate: {err}"))?;
    if read_validity(&certificate).is_none() {
        bail!("not a certificate");
    }
    Ok(certificate_fingerprint_der(&certificate))
}

/// SHA-256 of a DER certificate, lowercase hex: the value clients pin.
pub fn certificate_fingerprint_der(certificate: &[u8]) -> String {
    hex::encode(Sha256::digest(certificate))
}

/// Whether two fingerprints are the same, whatever their case or separators ("AB:CD..." from other tools).
pub fn same_fingerprint(a: &str, b: &str) -> bool {
    let norm = |s: &str| -> String {
        s.chars()
            .filter(char::is_ascii_hexdigit)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let a = norm(a);
    a.len() == 64 && a == norm(b)
}

/// A certificate being read or made, shared by everyone who asks for the same folder meanwhile.
type Job = Shared<BoxFuture<'static, Result<HostCertificate, Arc<anyhow::Error>>>>;

static IN_FLIGHT: LazyLock<Mutex<HashMap<PathBuf, Job>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The host certificate in `dir`, created on first use (or again when the files are unreadable or expired).
pub async fn ensure_host_certificate(dir: impl AsRef<Path>) -> anyhow::Result<HostCertificate> {
    let dir = dir.as_ref().to_path_buf();
    let job = {
        let mut in_flight = IN_FLIGHT.lock();
        match in_flight.get(&dir) {
            Some(running) => running.clone(),
            None => {
                let folder = dir.clone();
                // Spawned: like a promise, it goes on when its first caller gives up. It cannot remove itself before
                // it is registered, because the lock is held until then.
                let task = crate::main_process::spawn_awaited(async move {
                    let result = crate::main_process::caught(load_or_create(&folder)).await;
                    IN_FLIGHT.lock().remove(&folder);
                    result
                });
                let job: Job = async move {
                    match task.await {
                        Ok(result) => result.map_err(Arc::new),
                        Err(err) => Err(Arc::new(err.into())),
                    }
                }
                .boxed()
                .shared();
                in_flight.insert(dir, job.clone());
                job
            }
        }
    };
    job.await.map_err(|err| anyhow!("{err}"))
}

async fn load_or_create(dir: &Path) -> anyhow::Result<HostCertificate> {
    if let Some(existing) = read_existing(dir).await {
        return Ok(existing);
    }
    // Finding the primes takes a moment: off the async threads.
    let made = crate::main_process::spawn_blocking(generate_certificate)
        .await
        .map_err(|_| anyhow!(t_main("mainStreaming.host.hostCertificate", None)))??;
    tokio::fs::create_dir_all(dir).await?;
    // Key first, certificate last: a crash in between leaves no certificate, so the next start makes a new pair
    // instead of serving a certificate whose key is missing.
    write_atomic(&dir.join(KEY_FILE), &made.key).await?;
    write_atomic(&dir.join(CERT_FILE), &made.cert).await?;
    Ok(made)
}

async fn read_existing(dir: &Path) -> Option<HostCertificate> {
    let (key, cert) = tokio::join!(
        tokio::fs::read_to_string(dir.join(KEY_FILE)),
        tokio::fs::read_to_string(dir.join(CERT_FILE))
    );
    let (key, cert) = (key.ok()?, cert.ok()?);
    let certificate = CertificateDer::from_pem_slice(cert.as_bytes()).ok()?;
    if read_validity(&certificate)?.not_after <= Utc::now().timestamp() {
        return None;
    }
    let fingerprint = certificate_fingerprint_der(&certificate);
    // A certificate that does not belong to the key would fail every TLS handshake: treat it as missing.
    let private_key = PrivateKeyDer::from_pem_slice(key.as_bytes()).ok()?;
    let signing_key = rustls::crypto::ring::sign::any_supported_type(&private_key).ok()?;
    CertifiedKey::new(vec![certificate], signing_key)
        .keys_match()
        .ok()?;
    Some(HostCertificate {
        key,
        cert,
        fingerprint,
    })
}

async fn write_atomic(file: &Path, text: &str) -> anyhow::Result<()> {
    let mut tmp = file.as_os_str().to_os_string();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    tokio::fs::write(&tmp, text).await?;
    tokio::fs::rename(&tmp, file).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// The certificate, as DER
// ---------------------------------------------------------------------------

const TAG_INTEGER: u8 = 0x02;
const TAG_BIT_STRING: u8 = 0x03;
const TAG_OCTET_STRING: u8 = 0x04;
const TAG_PRINTABLE_STRING: u8 = 0x13;
const TAG_UTC_TIME: u8 = 0x17;
const TAG_GENERALIZED_TIME: u8 = 0x18;
const TAG_SEQUENCE: u8 = 0x30;
const TAG_SET: u8 = 0x31;
/// `[0] EXPLICIT` (the version of a certificate), `[3] EXPLICIT` (its extensions).
const TAG_CONTEXT_0: u8 = 0xA0;
const TAG_CONTEXT_3: u8 = 0xA3;

/// Object identifiers, tag and length included.
const OID_COMMON_NAME: &[u8] = &[0x06, 0x03, 0x55, 0x04, 0x03];
const OID_ORGANIZATION_NAME: &[u8] = &[0x06, 0x03, 0x55, 0x04, 0x0A];
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x13];
const OID_KEY_USAGE: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x0F];
const OID_EXT_KEY_USAGE: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x25];
const OID_SERVER_AUTH: &[u8] = &[0x06, 0x08, 0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
/// AlgorithmIdentifier: sha256WithRSAEncryption, with its NULL parameters.
const ALG_SHA256_WITH_RSA: &[u8] = &[
    0x30, 0x0D, 0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0B, 0x05, 0x00,
];

/// One DER element around the parts of its content.
fn der(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let len: usize = parts.iter().map(|p| p.len()).sum();
    let mut out = Vec::with_capacity(len + 6);
    out.push(tag);
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes = len.to_be_bytes();
        let skip = bytes.iter().take_while(|b| **b == 0).count();
        out.push(0x80 | (bytes.len() - skip) as u8);
        out.extend_from_slice(&bytes[skip..]);
    }
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

/// A time as RFC 5280 wants it: UTCTime up to 2049, GeneralizedTime after.
fn der_time(at: DateTime<Utc>) -> Vec<u8> {
    let (tag, format) = if at.year() < 2050 {
        (TAG_UTC_TIME, "%y%m%d%H%M%SZ")
    } else {
        (TAG_GENERALIZED_TIME, "%Y%m%d%H%M%SZ")
    };
    der(tag, &[at.format(format).to_string().as_bytes()])
}

fn name_attribute(oid: &[u8], value: &str) -> Vec<u8> {
    let value = der(TAG_PRINTABLE_STRING, &[value.as_bytes()]);
    let attribute = der(TAG_SEQUENCE, &[oid, &value]);
    der(TAG_SET, &[&attribute])
}

fn extension(oid: &[u8], value: &[u8]) -> Vec<u8> {
    let value = der(TAG_OCTET_STRING, &[value]);
    der(TAG_SEQUENCE, &[oid, &value])
}

/// A random serial number: 9 bytes, positive and in its shortest form, as DER wants it.
fn serial_number() -> Vec<u8> {
    let mut bytes = [0u8; 9];
    OsRng.fill_bytes(&mut bytes);
    // The top bit clear (positive), the next one set (no leading zero byte to drop).
    bytes[0] = (bytes[0] & 0x7F) | 0x40;
    der(TAG_INTEGER, &[&bytes])
}

/// The PEM text of a DER certificate (64 characters a line, CRLF, as node-forge wrote it).
fn certificate_pem(certificate: &[u8]) -> String {
    let body = STANDARD.encode(certificate);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\r\n");
    let mut rest = body.as_str();
    while !rest.is_empty() {
        let (line, tail) = rest.split_at(rest.len().min(64));
        out.push_str(line);
        out.push_str("\r\n");
        rest = tail;
    }
    out.push_str("-----END CERTIFICATE-----\r\n");
    out
}

/// A new RSA key and its self-signed certificate: `CN=PlayOut host, O=PlayOut`, not a CA, for a TLS server.
fn generate_certificate() -> anyhow::Result<HostCertificate> {
    let key = RsaPrivateKey::new(&mut OsRng, KEY_BITS)?;
    let public_key = key.to_public_key().to_public_key_der()?;
    let now = Utc::now();

    // Version 3.
    let version = der(TAG_CONTEXT_0, &[&der(TAG_INTEGER, &[&[2]])]);
    let name = der(
        TAG_SEQUENCE,
        &[
            &name_attribute(OID_COMMON_NAME, "PlayOut host"),
            &name_attribute(OID_ORGANIZATION_NAME, "PlayOut"),
        ],
    );
    let validity = der(
        TAG_SEQUENCE,
        &[
            &der_time(now),
            &der_time(now + chrono::Duration::days(VALID_DAYS)),
        ],
    );
    // digitalSignature (bit 0) and keyEncipherment (bit 2); the last 5 bits of the byte are unused.
    let key_usage = der(TAG_BIT_STRING, &[&[5, 0b1010_0000]]);
    let extensions = der(
        TAG_SEQUENCE,
        &[
            // An empty sequence: cA is FALSE by default.
            &extension(OID_BASIC_CONSTRAINTS, &der(TAG_SEQUENCE, &[])),
            &extension(OID_KEY_USAGE, &key_usage),
            &extension(OID_EXT_KEY_USAGE, &der(TAG_SEQUENCE, &[OID_SERVER_AUTH])),
        ],
    );
    let to_sign = der(
        TAG_SEQUENCE,
        &[
            &version,
            &serial_number(),
            ALG_SHA256_WITH_RSA,
            &name,
            &validity,
            &name,
            public_key.as_bytes(),
            &der(TAG_CONTEXT_3, &[&extensions]),
        ],
    );
    let signature = key.sign_with_rng(
        &mut OsRng,
        Pkcs1v15Sign::new::<Sha256>(),
        &Sha256::digest(&to_sign),
    )?;
    let certificate = der(
        TAG_SEQUENCE,
        &[
            &to_sign,
            ALG_SHA256_WITH_RSA,
            &der(TAG_BIT_STRING, &[&[0], &signature]),
        ],
    );
    Ok(HostCertificate {
        key: key.to_pkcs1_pem(LineEnding::CRLF)?.to_string(),
        cert: certificate_pem(&certificate),
        fingerprint: certificate_fingerprint_der(&certificate),
    })
}

/// When a certificate is valid, in seconds since the epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Validity {
    pub(super) not_before: i64,
    pub(super) not_after: i64,
}

/// The first DER element of `input` (its tag and content) and what follows it.
fn read_der(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *input.first()?;
    let first = *input.get(1)?;
    let (len, header) = if first < 0x80 {
        (usize::from(first), 2)
    } else {
        let count = usize::from(first & 0x7F);
        if count == 0 || count > 4 {
            return None;
        }
        let len = input
            .get(2..2 + count)?
            .iter()
            .fold(0usize, |len, byte| (len << 8) | usize::from(*byte));
        (len, 2 + count)
    };
    let end = header.checked_add(len)?;
    Some((tag, input.get(header..end)?, &input[end..]))
}

/// The content of the element at the start of `input`, which must have this tag, and what follows it.
fn expect_der(input: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (found, body, rest) = read_der(input)?;
    (found == tag).then_some((body, rest))
}

/// A UTCTime or GeneralizedTime at the start of `input` as seconds since the epoch, and what follows it.
fn read_time(input: &[u8]) -> Option<(i64, &[u8])> {
    let (tag, body, rest) = read_der(input)?;
    let text = std::str::from_utf8(body).ok()?;
    let full = match tag {
        // RFC 5280: a two-digit year from 50 on is in the 1900s.
        TAG_UTC_TIME => {
            let year: u32 = text.get(..2)?.parse().ok()?;
            format!("{}{text}", if year >= 50 { "19" } else { "20" })
        }
        TAG_GENERALIZED_TIME => text.to_string(),
        _ => return None,
    };
    let at = chrono::NaiveDateTime::parse_from_str(&full, "%Y%m%d%H%M%SZ").ok()?;
    Some((at.and_utc().timestamp(), rest))
}

/// The validity of a DER certificate; None when the bytes are not a certificate.
pub(super) fn read_validity(certificate: &[u8]) -> Option<Validity> {
    let (certificate, _) = expect_der(certificate, TAG_SEQUENCE)?;
    let (mut input, _) = expect_der(certificate, TAG_SEQUENCE)?;
    // A version 1 certificate leaves the version out.
    if let Some((_, rest)) = expect_der(input, TAG_CONTEXT_0) {
        input = rest;
    }
    let (_serial, input) = expect_der(input, TAG_INTEGER)?;
    let (_algorithm, input) = expect_der(input, TAG_SEQUENCE)?;
    let (_issuer, input) = expect_der(input, TAG_SEQUENCE)?;
    let (validity, _) = expect_der(input, TAG_SEQUENCE)?;
    let (not_before, rest) = read_time(validity)?;
    let (not_after, _) = read_time(rest)?;
    Some(Validity {
        not_before,
        not_after,
    })
}
