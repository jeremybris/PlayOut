// The certificate check of the update list request (ps3_updates::sony_get): Sony's PS3 update server shows a
// certificate issued by Sony's own root (SCEI DNAS Root 05), signed with SHA-1 and naming the server only in its
// subject's common name (no subjectAltName).
//
// PORT-NOTE: the TS handed the root to Node (`https.request(url, { ca: SONY_UPDATE_CA })`) and OpenSSL did the rest.
// rustls's own verifier can be given the root too, but it refuses SHA-1 signatures and names that are only in the
// common name, so it cannot accept this server whatever it is told to trust. This verifier checks what OpenSSL
// checked, by hand and for that one root only: the chain up to the root (each signature, with the RSA / SHA-1 and
// SHA-2 algorithms OpenSSL takes), the validity dates, that an intermediate is a CA, that the certificate may be
// used for a server, and the host name (subjectAltName, else the common name). The handshake's own signature is
// checked by rustls as for any other server.

use std::sync::Arc;

use base64::Engine;
use ring::signature::{
    UnparsedPublicKey, VerificationAlgorithm, RSA_PKCS1_2048_8192_SHA1_FOR_LEGACY_USE_ONLY,
    RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_2048_8192_SHA384, RSA_PKCS1_2048_8192_SHA512,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};

const TAG_BOOLEAN: u8 = 0x01;
const TAG_INTEGER: u8 = 0x02;
const TAG_BIT_STRING: u8 = 0x03;
const TAG_OCTET_STRING: u8 = 0x04;
const TAG_OID: u8 = 0x06;
const TAG_UTC_TIME: u8 = 0x17;
const TAG_GENERALIZED_TIME: u8 = 0x18;
const TAG_SEQUENCE: u8 = 0x30;
const TAG_SET: u8 = 0x31;
/// `[0] EXPLICIT` (the version of a certificate), `[3] EXPLICIT` (its extensions).
const TAG_CONTEXT_0: u8 = 0xA0;
const TAG_CONTEXT_3: u8 = 0xA3;
/// `[2] IMPLICIT IA5String`: a dNSName of a subjectAltName.
const TAG_DNS_NAME: u8 = 0x82;

const OID_RSA_ENCRYPTION: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01];
const OID_SHA1_WITH_RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x05];
const OID_SHA256_WITH_RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0B];
const OID_SHA384_WITH_RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0C];
const OID_SHA512_WITH_RSA: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0D];
const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
const OID_SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1D, 0x11];
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1D, 0x13];
const OID_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1D, 0x25];
const OID_ANY_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1D, 0x25, 0x00];
const OID_SERVER_AUTH: &[u8] = &[0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];

/// One DER element: its tag, its content, and the whole of it (tag and length included).
#[derive(Clone, Copy)]
struct Tlv<'a> {
    tag: u8,
    body: &'a [u8],
    whole: &'a [u8],
}

/// The first element of `input` and what follows it.
fn read_tlv(input: &[u8]) -> Option<(Tlv<'_>, &[u8])> {
    let tag = *input.first()?;
    let first = *input.get(1)?;
    let (len, header) = if first < 0x80 {
        (usize::from(first), 2usize)
    } else {
        let count = usize::from(first & 0x7F);
        if count == 0 || count > 4 {
            return None;
        }
        let mut len = 0usize;
        for byte in input.get(2..2 + count)? {
            len = (len << 8) | usize::from(*byte);
        }
        (len, 2 + count)
    };
    let end = header.checked_add(len)?;
    let whole = input.get(..end)?;
    Some((
        Tlv {
            tag,
            body: &whole[header..],
            whole,
        },
        &input[end..],
    ))
}

/// The next element, which must have this tag.
fn expect<'a>(input: &'a [u8], tag: u8) -> Option<(Tlv<'a>, &'a [u8])> {
    let (tlv, rest) = read_tlv(input)?;
    (tlv.tag == tag).then_some((tlv, rest))
}

/// The elements of a SEQUENCE's or SET's content.
fn children(mut body: &[u8]) -> Option<Vec<Tlv<'_>>> {
    let mut out = Vec::new();
    while !body.is_empty() {
        let (tlv, rest) = read_tlv(body)?;
        out.push(tlv);
        body = rest;
    }
    Some(out)
}

/// A UTCTime ("YYMMDDHHMMSSZ") or GeneralizedTime ("YYYYMMDDHHMMSSZ") as seconds since the epoch.
fn parse_time(tlv: Tlv<'_>) -> Option<i64> {
    let text = std::str::from_utf8(tlv.body).ok()?.strip_suffix('Z')?;
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (year, rest) = match tlv.tag {
        TAG_UTC_TIME if text.len() == 12 => {
            let yy: i32 = text[..2].parse().ok()?;
            (if yy >= 50 { 1900 + yy } else { 2000 + yy }, &text[2..])
        }
        TAG_GENERALIZED_TIME if text.len() == 14 => (text[..4].parse().ok()?, &text[4..]),
        _ => return None,
    };
    let part = |at: usize| -> Option<u32> { rest.get(at..at + 2)?.parse().ok() };
    let date = chrono::NaiveDate::from_ymd_opt(year, part(0)?, part(2)?)?;
    let time = date.and_hms_opt(part(4)?, part(6)?, part(8)?)?;
    Some(time.and_utc().timestamp())
}

/// What the check reads of an X.509 certificate.
struct Cert<'a> {
    /// The signed part (tbsCertificate), whole.
    tbs: &'a [u8],
    signature_algorithm: &'a [u8],
    signature: &'a [u8],
    /// The issuer's and the subject's names, whole (compared byte for byte).
    issuer: &'a [u8],
    subject: &'a [u8],
    not_before: i64,
    not_after: i64,
    /// The RSA public key (RSAPublicKey), when the key is an RSA one.
    rsa_key: Option<&'a [u8]>,
    /// basicConstraints says it is a CA.
    is_ca: bool,
    /// The dNSNames of its subjectAltName.
    dns_names: Vec<String>,
    /// The common names of its subject.
    common_names: Vec<String>,
    /// extKeyUsage, when it has one: whether it allows a TLS server.
    server_auth: Option<bool>,
}

fn algorithm_oid(algorithm: Tlv<'_>) -> Option<&[u8]> {
    Some(expect(algorithm.body, TAG_OID)?.0.body)
}

fn parse_cert(der: &[u8]) -> Option<Cert<'_>> {
    let (cert, rest) = expect(der, TAG_SEQUENCE)?;
    if !rest.is_empty() {
        return None;
    }
    let (tbs, rest) = expect(cert.body, TAG_SEQUENCE)?;
    let (outer_algorithm, rest) = expect(rest, TAG_SEQUENCE)?;
    let (signature, rest) = expect(rest, TAG_BIT_STRING)?;
    if !rest.is_empty() || signature.body.first() != Some(&0) {
        return None;
    }
    let signature_algorithm = algorithm_oid(outer_algorithm)?;

    let mut input = tbs.body;
    if let Some((_, rest)) = expect(input, TAG_CONTEXT_0) {
        input = rest;
    }
    let (_serial, input) = expect(input, TAG_INTEGER)?;
    let (inner_algorithm, input) = expect(input, TAG_SEQUENCE)?;
    // The algorithm named inside the signed part must be the one the signature says it was made with.
    if inner_algorithm.body != outer_algorithm.body {
        return None;
    }
    let (issuer, input) = expect(input, TAG_SEQUENCE)?;
    let (validity, input) = expect(input, TAG_SEQUENCE)?;
    let (subject, input) = expect(input, TAG_SEQUENCE)?;
    let (key_info, input) = expect(input, TAG_SEQUENCE)?;

    let (not_before, rest) = read_tlv(validity.body)?;
    let (not_after, _) = read_tlv(rest)?;

    let (key_algorithm, rest) = expect(key_info.body, TAG_SEQUENCE)?;
    let (key_bits, _) = expect(rest, TAG_BIT_STRING)?;
    let rsa_key = (algorithm_oid(key_algorithm)? == OID_RSA_ENCRYPTION
        && key_bits.body.first() == Some(&0))
    .then(|| &key_bits.body[1..]);

    let mut common_names = Vec::new();
    for set in children(subject.body)? {
        if set.tag != TAG_SET {
            return None;
        }
        for attribute in children(set.body)? {
            let (oid, rest) = expect(attribute.body, TAG_OID)?;
            let (value, _) = read_tlv(rest)?;
            if oid.body == OID_COMMON_NAME {
                common_names.push(String::from_utf8_lossy(value.body).into_owned());
            }
        }
    }

    let mut is_ca = false;
    let mut dns_names = Vec::new();
    let mut server_auth = None;
    let extensions = children(input)?
        .into_iter()
        .find(|tlv| tlv.tag == TAG_CONTEXT_3);
    if let Some(extensions) = extensions {
        let (list, _) = expect(extensions.body, TAG_SEQUENCE)?;
        for extension in children(list.body)? {
            let (oid, rest) = expect(extension.body, TAG_OID)?;
            // An optional `critical` flag comes before the value.
            let rest = match expect(rest, TAG_BOOLEAN) {
                Some((_, rest)) => rest,
                None => rest,
            };
            let (value, _) = expect(rest, TAG_OCTET_STRING)?;
            if oid.body == OID_BASIC_CONSTRAINTS {
                let (constraints, _) = expect(value.body, TAG_SEQUENCE)?;
                is_ca = expect(constraints.body, TAG_BOOLEAN)
                    .is_some_and(|(flag, _)| flag.body.first().is_some_and(|b| *b != 0));
            } else if oid.body == OID_SUBJECT_ALT_NAME {
                let (names, _) = expect(value.body, TAG_SEQUENCE)?;
                for name in children(names.body)? {
                    if name.tag == TAG_DNS_NAME {
                        dns_names.push(String::from_utf8_lossy(name.body).into_owned());
                    }
                }
            } else if oid.body == OID_EXT_KEY_USAGE {
                let (usages, _) = expect(value.body, TAG_SEQUENCE)?;
                server_auth = Some(children(usages.body)?.iter().any(|usage| {
                    usage.tag == TAG_OID
                        && (usage.body == OID_SERVER_AUTH || usage.body == OID_ANY_EXT_KEY_USAGE)
                }));
            }
        }
    }

    Some(Cert {
        tbs: tbs.whole,
        signature_algorithm,
        signature: &signature.body[1..],
        issuer: issuer.whole,
        subject: subject.whole,
        not_before: parse_time(not_before)?,
        not_after: parse_time(not_after)?,
        rsa_key,
        is_ca,
        dns_names,
        common_names,
        server_auth,
    })
}

/// `cert` was signed by the holder of `issuer_key` (an RSAPublicKey).
fn verify_signature(cert: &Cert<'_>, issuer_key: Option<&[u8]>) -> Result<(), CertificateError> {
    let algorithm: &'static dyn VerificationAlgorithm = match cert.signature_algorithm {
        OID_SHA1_WITH_RSA => &RSA_PKCS1_2048_8192_SHA1_FOR_LEGACY_USE_ONLY,
        OID_SHA256_WITH_RSA => &RSA_PKCS1_2048_8192_SHA256,
        OID_SHA384_WITH_RSA => &RSA_PKCS1_2048_8192_SHA384,
        OID_SHA512_WITH_RSA => &RSA_PKCS1_2048_8192_SHA512,
        _ => return Err(CertificateError::BadSignature),
    };
    let key = issuer_key.ok_or(CertificateError::BadSignature)?;
    UnparsedPublicKey::new(algorithm, key)
        .verify(cert.tbs, cert.signature)
        .map_err(|_| CertificateError::BadSignature)
}

fn check_dates(cert: &Cert<'_>, now: i64) -> Result<(), CertificateError> {
    if now < cert.not_before {
        return Err(CertificateError::NotValidYet);
    }
    if now > cert.not_after {
        return Err(CertificateError::Expired);
    }
    Ok(())
}

/// One name of a certificate covers the host: the same name, or `*.rest` for exactly one label in front of `rest`.
fn name_matches(pattern: &str, host: &str) -> bool {
    let pattern = pattern.trim_end_matches('.').to_ascii_lowercase();
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    match pattern.strip_prefix("*.") {
        Some(rest) => host
            .split_once('.')
            .is_some_and(|(label, tail)| !label.is_empty() && tail == rest && rest.contains('.')),
        None => pattern == host,
    }
}

/// The certificate is for `host`: by its subjectAltName's DNS names when it has any, else by its common name (what
/// OpenSSL does, and what this server's certificate needs).
fn check_host(cert: &Cert<'_>, host: &str) -> Result<(), CertificateError> {
    let names = if cert.dns_names.is_empty() {
        &cert.common_names
    } else {
        &cert.dns_names
    };
    if names.iter().any(|name| name_matches(name, host)) {
        Ok(())
    } else {
        Err(CertificateError::NotValidForName)
    }
}

/// The whole check: `leaf` is a server certificate for `host`, valid at `now` (seconds since the epoch), and its
/// chain (through `intermediates`, if any) ends at `root`.
pub(super) fn verify_chain(
    root_der: &[u8],
    leaf_der: &[u8],
    intermediates: &[&[u8]],
    host: &str,
    now: i64,
) -> Result<(), CertificateError> {
    let root = parse_cert(root_der).ok_or(CertificateError::BadEncoding)?;
    check_dates(&root, now)?;
    let leaf = parse_cert(leaf_der).ok_or(CertificateError::BadEncoding)?;
    check_dates(&leaf, now)?;
    if leaf.server_auth == Some(false) {
        return Err(CertificateError::InvalidPurpose);
    }
    check_host(&leaf, host)?;

    let others: Vec<Cert<'_>> = intermediates
        .iter()
        .filter_map(|der| parse_cert(der))
        .collect();
    let mut current = &leaf;
    // Each step goes one certificate up, so the chain is no longer than the certificates given.
    for _ in 0..=others.len() {
        if current.issuer == root.subject {
            return verify_signature(current, root.rsa_key);
        }
        let issuer = others
            .iter()
            .find(|cert| cert.subject == current.issuer && cert.is_ca)
            .ok_or(CertificateError::UnknownIssuer)?;
        check_dates(issuer, now)?;
        verify_signature(current, issuer.rsa_key)?;
        current = issuer;
    }
    Err(CertificateError::UnknownIssuer)
}

/// The bytes of a PEM certificate (the first one of the text).
pub(super) fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    let start = pem.find("-----BEGIN CERTIFICATE-----")? + "-----BEGIN CERTIFICATE-----".len();
    let end = pem[start..].find("-----END CERTIFICATE-----")? + start;
    let body: String = pem[start..end]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    base64::engine::general_purpose::STANDARD.decode(body).ok()
}

/// Trusts one root, and only it (see the top of this file).
#[derive(Debug)]
pub(super) struct SingleRootVerifier {
    root_der: Vec<u8>,
    provider: Arc<CryptoProvider>,
}

impl SingleRootVerifier {
    pub(super) fn new(root_der: Vec<u8>, provider: Arc<CryptoProvider>) -> Self {
        SingleRootVerifier { root_der, provider }
    }
}

impl ServerCertVerifier for SingleRootVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let ServerName::DnsName(host) = server_name else {
            return Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName,
            ));
        };
        let intermediates: Vec<&[u8]> = intermediates.iter().map(|cert| cert.as_ref()).collect();
        verify_chain(
            &self.root_der,
            end_entity.as_ref(),
            &intermediates,
            host.as_ref(),
            i64::try_from(now.as_secs()).unwrap_or(i64::MAX),
        )
        .map(|()| ServerCertVerified::assertion())
        .map_err(rustls::Error::InvalidCertificate)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

// PORT-NOTE: not in the TS (Node did this check): the verifier against the certificate Sony's server showed in
// December 2026 (public data: any client is sent it).
#[cfg(test)]
mod tests {
    use super::super::SONY_UPDATE_CA;
    use super::*;

    /// The certificate of a0.ww.np.dl.playstation.net (CN=*.ww.np.dl.playstation.net, sha1WithRSAEncryption, valid
    /// 2025-05-15 to 2028-07-13, issued by SCEI DNAS Root 05).
    const SERVER_CERT: &str = "\
MIIEUjCCAzqgAwIBAgICF88wDQYJKoZIhvcNAQEFBQAwVDELMAkGA1UEBhMCSlAxKTAnBgNVBAoTIFNvbnkgQ29tcHV0ZXIgRW50\
ZXJ0YWlubWVudCBJbmMuMRowGAYDVQQDExFTQ0VJIEROQVMgUm9vdCAwNTAeFw0yNTA1MTUwMjM3MTVaFw0yODA3MTMwMjM3MTVa\
MIG0MQswCQYDVQQGEwJKUDEOMAwGA1UECAwFVE9LWU8xEjAQBgNVBAcMCU1JTkFUTy1LVTEsMCoGA1UECgwjU29ueSBJbnRlcmFj\
dGl2ZSBFbnRlcnRhaW5tZW50IEluYy4xLjAsBgNVBAsMJU5ldHdvcmsgRW5naW5lZXJpbmcgJiBPcGVyYXRpb24gRGVwdC4xIzAh\
BgNVBAMMGioud3cubnAuZGwucGxheXN0YXRpb24ubmV0MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAkP67by9Xa0Re\
6dnvrVBgw9ETWR3nAs5fheK3KsS8/kDxvH0fmxHilpsM71Y2jaknxXBcZqJSyQuyreeeNpNej0mEZ8/qoFW/y/jT12323v7On1uz\
BUAX4BZLDj3iLKDx9lcI98ObcpzlbQZmXQMrLEylELUoRYF0v+VbIH1IRuevhigSQeHvOmlyWO3YprjDh/plfUr9kdbwOeRDK7ap\
4mwcWHMJlZAXVAkaNA/pxjvXgamKRcONjiTWtHeMeCpRcCKcftfKK08+wMQvpqLYpl9I5qNX55CN2DcP+pnPeH5FbGddXTaR2ITw\
q3elKa3PugaXSP+4Pn4Pds4Qy4RtHQIDAQABo4HMMIHJMAkGA1UdEwQCMAAwHwYJYIZIAYb4QgENBBIWEEROQVMgQ2VydGlmaWNh\
dGUwHQYDVR0OBBYEFMYaB4xTRHTStFZQfl9EKus8gyGaMHwGA1UdIwR1MHOAFMZWoTNbT86Dd2IFRIZtIFe1r9rcoVikVjBUMQsw\
CQYDVQQGEwJKUDEpMCcGA1UEChMgU29ueSBDb21wdXRlciBFbnRlcnRhaW5tZW50IEluYy4xGjAYBgNVBAMTEVNDRUkgRE5BUyBS\
b290IDA1ggEAMA0GCSqGSIb3DQEBBQUAA4IBAQB5Cf4cnHOtBsGx04lT15Nwpn7JtfutxD9Hvq3B/6hnFJUlBxv0jWwUAAsQnb8b\
+STgdyd1eq7yM5uwXyxeswHk5bL6QBZ3wh4mC/Cgz0n13fU/Q17KAQG/GrgseWvaHIQIVkZ/BCwxXMJfTYWhAEMLR46mfbe+jkm5\
pqKuRBltAXDmzIAbYaiy4vwp7lN3vFRtdWb9TWnhJjDYOinKOdaPP6sFSkPpewez/S70E2B5OBJmSgJlkJJL99S1sK44dXLs+d0p\
xvD+bz3M0X/keoAZ3F8k6AYdtubaAgisiWg3qaIVfpFqPRbum9dGHk5XGcmolagtD7Bl0c9BOAjBOrs2";

    const HOST: &str = "a0.ww.np.dl.playstation.net";
    /// 2026-12-20T00:00:00Z.
    const NOW: i64 = 1_797_724_800;

    fn root() -> Vec<u8> {
        pem_to_der(SONY_UPDATE_CA).expect("the root's PEM")
    }

    fn server() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(SERVER_CERT)
            .expect("the server certificate's base64")
    }

    #[test]
    fn accepts_sonys_server_certificate_for_its_host() {
        assert_eq!(verify_chain(&root(), &server(), &[], HOST, NOW), Ok(()));
        // The server sends the root along; it changes nothing.
        let root = root();
        assert_eq!(
            verify_chain(&root, &server(), &[root.as_slice()], HOST, NOW),
            Ok(())
        );
        assert_eq!(
            verify_chain(&root, &server(), &[], "B0.WW.NP.DL.PLAYSTATION.NET", NOW),
            Ok(())
        );
    }

    #[test]
    fn refuses_another_host() {
        for host in [
            "example.com",
            "ww.np.dl.playstation.net",
            "a.b.ww.np.dl.playstation.net",
            "a0.ww.np.dl.playstation.net.evil.com",
        ] {
            assert_eq!(
                verify_chain(&root(), &server(), &[], host, NOW),
                Err(CertificateError::NotValidForName),
                "{host}"
            );
        }
    }

    #[test]
    fn refuses_a_certificate_outside_its_dates() {
        // 2020-01-01 and 2030-01-01.
        assert_eq!(
            verify_chain(&root(), &server(), &[], HOST, 1_577_836_800),
            Err(CertificateError::NotValidYet)
        );
        assert_eq!(
            verify_chain(&root(), &server(), &[], HOST, 1_893_456_000),
            Err(CertificateError::Expired)
        );
    }

    #[test]
    fn refuses_a_changed_certificate_and_one_of_another_issuer() {
        // One bit of the public key changed: the signature no longer holds.
        let mut changed = server();
        let at = changed.len() / 2;
        changed[at] ^= 0x01;
        assert_eq!(
            verify_chain(&root(), &changed, &[], HOST, NOW),
            Err(CertificateError::BadSignature)
        );
        // The server's certificate is no root of itself.
        assert_eq!(
            verify_chain(&server(), &server(), &[], HOST, NOW),
            Err(CertificateError::UnknownIssuer)
        );
        assert_eq!(
            verify_chain(&root(), b"not a certificate", &[], HOST, NOW),
            Err(CertificateError::BadEncoding)
        );
    }

    #[test]
    fn matches_wildcards_for_one_label_only() {
        assert!(name_matches("*.example.com", "a.example.com"));
        assert!(name_matches("Example.com", "example.COM."));
        assert!(!name_matches("*.example.com", "example.com"));
        assert!(!name_matches("*.example.com", "a.b.example.com"));
        assert!(!name_matches("*.com", "example.com"));
        assert!(!name_matches("example.com", "a.example.com"));
    }
}
