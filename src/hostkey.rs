//! Host key verification against OpenSSH `known_hosts` files.
//!
//! libssh2 negotiates host *certificates* but its known_hosts support only
//! compares raw key blobs: it knows nothing of `@cert-authority` or `@revoked`.
//! So the lookup is done here instead, following OpenSSH's semantics. Proof that
//! the server holds the private key is still libssh2's job, during key exchange.

use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use ssh_key::known_hosts::{Entry, HostPatterns, Marker};
use ssh_key::public::KeyData;
use ssh_key::{Algorithm, Certificate, EcdsaCurve, HashAlg, PublicKey};
use std::fmt;
use std::path::Path;

const CERT_SUFFIX: &str = "-cert-v01@openssh.com";

/// Everything we're willing to negotiate, most preferred first.
const PLAIN_ALGORITHMS: &[&str] = &[
    "ssh-ed25519",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "rsa-sha2-512",
    "rsa-sha2-256",
];

#[derive(Debug, PartialEq, Eq)]
pub enum HostKeyError {
    /// Nothing in known_hosts vouches for this host.
    Unknown { fingerprint: String },
    /// known_hosts lists other keys for this host, but not this one.
    Changed { fingerprint: String },
    /// The key, or the CA that signed it, is marked `@revoked`.
    Revoked { fingerprint: String },
    /// Signed by a CA trusted for this host, but the certificate is no good.
    BadCertificate(String),
    /// The server sent something we can't parse.
    Malformed(String),
}

impl fmt::Display for HostKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown { fingerprint } => write!(
                f,
                "unknown host key {fingerprint}: no matching key or trusted CA in known_hosts. \
                 Connect with `ssh` once to check the fingerprint and save it"
            ),
            Self::Changed { fingerprint } => write!(
                f,
                "HOST KEY MISMATCH — possible MITM attack! The server's key {fingerprint} is not \
                 the one in known_hosts. If the change is expected, remove the old entry"
            ),
            Self::Revoked { fingerprint } => {
                write!(
                    f,
                    "host key {fingerprint} is marked @revoked in known_hosts"
                )
            }
            Self::BadCertificate(why) => write!(f, "host certificate rejected: {why}"),
            Self::Malformed(why) => write!(f, "cannot parse the server's host key: {why}"),
        }
    }
}

impl std::error::Error for HostKeyError {}

#[derive(Default)]
pub struct KnownHosts {
    entries: Vec<Entry>,
}

impl KnownHosts {
    /// Load and merge known_hosts files. Files that don't exist are skipped.
    pub fn load<P: AsRef<Path>>(paths: &[P]) -> std::io::Result<Self> {
        let mut known = Self::default();
        for path in paths {
            match std::fs::read(path) {
                Ok(bytes) => known.add(&String::from_utf8_lossy(&bytes)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(known)
    }

    /// Parse line by line so that, as with OpenSSH, one unsupported or malformed
    /// line doesn't take the rest of the file down with it.
    fn add(&mut self, contents: &str) {
        self.entries.extend(
            contents
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .filter_map(|l| l.parse::<Entry>().ok()),
        );
    }

    fn keys<'a>(
        &'a self,
        name: &'a str,
        marker: Option<Marker>,
    ) -> impl Iterator<Item = &'a KeyData> {
        self.entries
            .iter()
            .filter(move |e| e.marker().copied() == marker && matches(e.host_patterns(), name))
            .map(|e| e.public_key().key_data())
    }

    /// Host key algorithms to offer, ordered so the server picks one we can
    /// actually check: certificates if a CA covers the host, then key types
    /// already on record, then everything else.
    pub fn algorithm_preference(&self, host: &str, port: u16) -> String {
        let names = lookup_names(host, port);
        let certs = PLAIN_ALGORITHMS.iter().map(|a| format!("{a}{CERT_SUFFIX}"));
        let has_ca = names
            .iter()
            .any(|n| self.keys(n, Some(Marker::CertAuthority)).next().is_some());

        let recorded: Vec<&str> = names
            .iter()
            .flat_map(|n| self.keys(n, None))
            .flat_map(|k| negotiable(&k.algorithm()))
            .copied()
            .collect();
        let (known, rest): (Vec<&str>, Vec<&str>) =
            PLAIN_ALGORITHMS.iter().partition(|a| recorded.contains(a));
        let plain = known.into_iter().chain(rest).map(String::from);

        let order: Vec<String> = if has_ca {
            certs.chain(plain).collect()
        } else {
            plain.chain(certs).collect()
        };
        order.join(",")
    }

    /// Decide whether `blob`, the host key or certificate the server presented,
    /// is trusted for `host:port` at `now` (Unix seconds).
    pub fn verify(&self, host: &str, port: u16, blob: &[u8], now: u64) -> Result<(), HostKeyError> {
        let presented = Presented::parse(blob)?;
        let names = lookup_names(host, port);

        // Revocation trumps every other entry.
        for name in &names {
            for revoked in self.keys(name, Some(Marker::Revoked)) {
                if revoked == presented.key() || Some(revoked) == presented.ca() {
                    return Err(HostKeyError::Revoked {
                        fingerprint: fingerprint(revoked),
                    });
                }
            }
        }

        // Like OpenSSH, only look at the port-less name if the exact one is unknown.
        let mut result = Err(HostKeyError::Unknown {
            fingerprint: fingerprint(presented.key()),
        });
        for (i, name) in names.iter().enumerate() {
            match self.verify_name(name, host, &presented, now) {
                Err(HostKeyError::Unknown { .. }) => {}
                // A different key on port 22 says nothing about this port.
                Err(HostKeyError::Changed { .. }) if i > 0 => {}
                decided => {
                    result = decided;
                    break;
                }
            }
        }
        result
    }

    fn verify_name(
        &self,
        name: &str,
        host: &str,
        presented: &Presented,
        now: u64,
    ) -> Result<(), HostKeyError> {
        let mut cert_error = None;
        if let Presented::Cert(cert) = presented
            && self
                .keys(name, Some(Marker::CertAuthority))
                .any(|ca| ca == cert.signature_key())
        {
            match check_certificate(cert, host, now) {
                Ok(()) => return Ok(()),
                Err(why) => cert_error = Some(why),
            }
        }

        // No usable certificate: fall back to the key itself, which for a
        // certificate is the key it certifies.
        let mut recorded = self.keys(name, None).peekable();
        let any_recorded = recorded.peek().is_some();
        if recorded.any(|k| k == presented.key()) {
            return Ok(());
        }

        let fingerprint = fingerprint(presented.key());
        Err(match cert_error {
            _ if any_recorded => HostKeyError::Changed { fingerprint },
            Some(why) => HostKeyError::BadCertificate(why),
            None => HostKeyError::Unknown { fingerprint },
        })
    }
}

enum Presented {
    Key(KeyData),
    Cert(Box<Certificate>),
}

impl Presented {
    fn parse(blob: &[u8]) -> Result<Self, HostKeyError> {
        let malformed = |e: ssh_key::Error| HostKeyError::Malformed(e.to_string());
        // The blob starts with a length-prefixed algorithm name.
        let is_cert = blob
            .split_first_chunk::<4>()
            .and_then(|(len, rest)| rest.get(..u32::from_be_bytes(*len) as usize))
            .is_some_and(|name| name.ends_with(CERT_SUFFIX.as_bytes()));
        if is_cert {
            let cert = Certificate::from_bytes(blob).map_err(malformed)?;
            Ok(Self::Cert(Box::new(cert)))
        } else {
            let key = PublicKey::from_bytes(blob).map_err(malformed)?;
            Ok(Self::Key(key.key_data().clone()))
        }
    }

    fn key(&self) -> &KeyData {
        match self {
            Self::Key(key) => key,
            Self::Cert(cert) => cert.public_key(),
        }
    }

    fn ca(&self) -> Option<&KeyData> {
        match self {
            Self::Key(_) => None,
            Self::Cert(cert) => Some(cert.signature_key()),
        }
    }
}

/// Check a certificate whose signing key is already known to be a trusted CA.
fn check_certificate(cert: &Certificate, host: &str, now: u64) -> Result<(), String> {
    if !cert.cert_type().is_host() {
        return Err("it is a user certificate, not a host certificate".into());
    }
    if now < cert.valid_after() {
        return Err("it is not valid yet".into());
    }
    if now >= cert.valid_before() {
        return Err("it has expired".into());
    }
    // An empty list formally means "any host"; that's never what you want here.
    if !cert
        .valid_principals()
        .iter()
        .any(|p| p.eq_ignore_ascii_case(host))
    {
        return Err(format!(
            "it is not valid for {host} (only for: {})",
            cert.valid_principals().join(", ")
        ));
    }
    // No critical options are defined for host certificates, and unrecognised
    // ones must be refused.
    if let Some((name, _)) = cert.critical_options().iter().next() {
        return Err(format!("it has an unsupported critical option {name}"));
    }
    // Verifies the CA's signature over all of the above.
    let ca = cert.signature_key().fingerprint(HashAlg::Sha256);
    cert.validate_at(now, [&ca])
        .map_err(|_| "its CA signature is invalid".into())
}

fn fingerprint(key: &KeyData) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

/// Names a host may be listed under, most specific first.
fn lookup_names(host: &str, port: u16) -> Vec<String> {
    let host = host.to_ascii_lowercase();
    if port == 22 {
        vec![host]
    } else {
        vec![format!("[{host}]:{port}"), host]
    }
}

/// Signature algorithms a recorded key can be used with.
fn negotiable(algorithm: &Algorithm) -> &'static [&'static str] {
    match algorithm {
        Algorithm::Ed25519 => &["ssh-ed25519"],
        Algorithm::Ecdsa { curve } => match curve {
            EcdsaCurve::NistP256 => &["ecdsa-sha2-nistp256"],
            EcdsaCurve::NistP384 => &["ecdsa-sha2-nistp384"],
            EcdsaCurve::NistP521 => &["ecdsa-sha2-nistp521"],
        },
        Algorithm::Rsa { .. } => &["rsa-sha2-512", "rsa-sha2-256"],
        _ => &[],
    }
}

fn matches(patterns: &HostPatterns, name: &str) -> bool {
    match patterns {
        HostPatterns::HashedName { salt, hash } => {
            let mut mac = Hmac::<Sha1>::new_from_slice(salt).expect("HMAC takes any key length");
            mac.update(name.as_bytes());
            mac.verify_slice(hash).is_ok()
        }
        HostPatterns::Patterns(patterns) => {
            let mut matched = false;
            for pattern in patterns {
                let pattern = pattern.to_ascii_lowercase();
                match pattern.strip_prefix('!') {
                    // A negated match vetoes the whole line.
                    Some(negated) if glob(negated.as_bytes(), name.as_bytes()) => return false,
                    Some(_) => {}
                    None => matched |= glob(pattern.as_bytes(), name.as_bytes()),
                }
            }
            matched
        }
    }
}

/// `*` and `?` matching, backtracking only to the most recent `*`.
fn glob(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some(b'*') => {
                star = Some((p, t));
                p += 1;
            }
            Some(&c) if c == b'?' || c == text[t] => {
                p += 1;
                t += 1;
            }
            _ => match star {
                Some((star_p, star_t)) => {
                    star = Some((star_p, star_t + 1));
                    p = star_p + 1;
                    t = star_t + 1;
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssh_key::PrivateKey;
    use ssh_key::certificate::{Builder, CertType};
    use ssh_key::private::Ed25519Keypair;

    const HOST: &str = "web1.example.com";
    const NOW: u64 = 1_000;

    fn key(seed: u8) -> PrivateKey {
        Ed25519Keypair::from_seed(&[seed; 32]).into()
    }

    fn line(prefix: &str, key: &PrivateKey) -> String {
        format!("{prefix} {}\n", key.public_key().to_openssh().unwrap())
    }

    fn known(contents: &str) -> KnownHosts {
        let mut known = KnownHosts::default();
        known.add(contents);
        known
    }

    fn plain(key: &PrivateKey) -> Vec<u8> {
        key.public_key().to_bytes().unwrap()
    }

    /// Certificate for `host_key`, valid for 500..2000, tweaked by `f`.
    fn cert(host_key: &PrivateKey, ca: &PrivateKey, f: impl FnOnce(&mut Builder)) -> Vec<u8> {
        typed_cert(CertType::Host, host_key, ca, f)
    }

    fn typed_cert(
        cert_type: CertType,
        host_key: &PrivateKey,
        ca: &PrivateKey,
        f: impl FnOnce(&mut Builder),
    ) -> Vec<u8> {
        let mut b = Builder::new(vec![7; 16], host_key.public_key(), 500, 2_000).unwrap();
        b.cert_type(cert_type).unwrap();
        b.key_id("test").unwrap();
        f(&mut b);
        b.sign(ca).unwrap().to_bytes().unwrap()
    }

    fn host_cert(host_key: &PrivateKey, ca: &PrivateKey) -> Vec<u8> {
        cert(host_key, ca, |b| {
            b.valid_principal(HOST).unwrap();
        })
    }

    fn check(known_hosts: &str, blob: &[u8]) -> Result<(), HostKeyError> {
        known(known_hosts).verify(HOST, 22, blob, NOW)
    }

    #[track_caller]
    fn assert_bad_cert(result: Result<(), HostKeyError>, expected: &str) {
        match result {
            Err(HostKeyError::BadCertificate(why)) => assert!(why.contains(expected), "{why}"),
            other => panic!("expected BadCertificate({expected}), got {other:?}"),
        }
    }

    #[test]
    fn plain_key_match_change_and_unknown() {
        let kh = line(HOST, &key(1));
        assert_eq!(check(&kh, &plain(&key(1))), Ok(()));
        assert!(matches!(
            check(&kh, &plain(&key(2))),
            Err(HostKeyError::Changed { .. })
        ));
        assert!(matches!(
            check("", &plain(&key(1))),
            Err(HostKeyError::Unknown { .. })
        ));
    }

    #[test]
    fn certificate_from_trusted_ca_is_accepted() {
        let kh = line("@cert-authority *", &key(9));
        assert_eq!(check(&kh, &host_cert(&key(1), &key(9))), Ok(()));
    }

    /// The original bug: a plain entry for the host alongside the CA made a
    /// perfectly good certificate look like a changed key.
    #[test]
    fn certificate_is_accepted_alongside_plain_entry() {
        let kh = line("@cert-authority *", &key(9)) + &line(HOST, &key(1));
        assert_eq!(check(&kh, &host_cert(&key(1), &key(9))), Ok(()));
    }

    #[test]
    fn certificate_from_untrusted_ca_falls_back_to_its_key() {
        let blob = host_cert(&key(1), &key(8));
        let ca = line("@cert-authority *", &key(9));
        assert!(matches!(
            check(&ca, &blob),
            Err(HostKeyError::Unknown { .. })
        ));
        assert_eq!(check(&(ca.clone() + &line(HOST, &key(1))), &blob), Ok(()));
        assert!(matches!(
            check(&(ca + &line(HOST, &key(2))), &blob),
            Err(HostKeyError::Changed { .. })
        ));
    }

    #[test]
    fn ca_only_applies_to_its_host_patterns() {
        let blob = host_cert(&key(1), &key(9));
        for prefix in [
            "@cert-authority *.other.com",
            "@cert-authority *,!web1.example.com",
        ] {
            assert!(matches!(
                check(&line(prefix, &key(9)), &blob),
                Err(HostKeyError::Unknown { .. })
            ));
        }
    }

    #[test]
    fn ca_key_is_not_itself_a_host_key() {
        let kh = line("@cert-authority *", &key(9));
        assert!(matches!(
            check(&kh, &plain(&key(9))),
            Err(HostKeyError::Unknown { .. })
        ));
    }

    #[test]
    fn bad_certificates_are_rejected() {
        let kh = line("@cert-authority *", &key(9));
        let (host, ca) = (key(1), key(9));

        let wrong_name = cert(&host, &ca, |b| {
            b.valid_principal("web2.example.com").unwrap();
        });
        assert_bad_cert(check(&kh, &wrong_name), "not valid for");

        let any_name = cert(&host, &ca, |b| {
            b.all_principals_valid().unwrap();
        });
        assert_bad_cert(check(&kh, &any_name), "not valid for");

        let user = typed_cert(CertType::User, &host, &ca, |b| {
            b.valid_principal(HOST).unwrap();
        });
        assert_bad_cert(check(&kh, &user), "user certificate");

        let critical = cert(&host, &ca, |b| {
            b.valid_principal(HOST).unwrap();
            b.critical_option("force-command", "true").unwrap();
        });
        assert_bad_cert(check(&kh, &critical), "critical option");

        let good = host_cert(&host, &ca);
        assert_bad_cert(known(&kh).verify(HOST, 22, &good, 499), "not valid yet");
        assert_bad_cert(known(&kh).verify(HOST, 22, &good, 2_000), "expired");
    }

    #[test]
    fn tampered_certificate_is_rejected() {
        let kh = line("@cert-authority *", &key(9));
        let mut blob = host_cert(&key(1), &key(9));
        // Swap the certified name without re-signing.
        let at = blob
            .windows(HOST.len())
            .position(|w| w == HOST.as_bytes())
            .unwrap();
        blob[at + 3] = b'2';
        assert_bad_cert(
            known(&kh).verify("web2.example.com", 22, &blob, NOW),
            "signature",
        );
    }

    #[test]
    fn revocation_wins_for_keys_and_cas() {
        let trust = line("@cert-authority *", &key(9)) + &line(HOST, &key(1));
        let blob = host_cert(&key(1), &key(9));
        for revoked in [key(1), key(9)] {
            let kh = trust.clone() + &line("@revoked *", &revoked);
            assert!(matches!(
                check(&kh, &blob),
                Err(HostKeyError::Revoked { .. })
            ));
        }
    }

    #[test]
    fn non_default_port() {
        let verify = |kh: &str, k| known(kh).verify(HOST, 2222, &plain(&key(k)), NOW);
        let with_port = line("[web1.example.com]:2222", &key(1));
        let without_port = line(HOST, &key(2));

        assert_eq!(verify(&with_port, 1), Ok(()));
        assert_eq!(verify(&without_port, 2), Ok(()));
        // The port-specific entry is authoritative when there is one.
        assert!(matches!(
            verify(&(with_port + &without_port), 2),
            Err(HostKeyError::Changed { .. })
        ));
        assert!(matches!(
            verify(&without_port, 1),
            Err(HostKeyError::Unknown { .. })
        ));
    }

    #[test]
    fn hashed_hostnames_match() {
        let mut mac = Hmac::<Sha1>::new_from_slice(b"salt").unwrap();
        mac.update(HOST.as_bytes());
        let patterns = HostPatterns::HashedName {
            salt: b"salt".to_vec(),
            hash: mac.finalize().into_bytes().into(),
        };
        assert!(matches(&patterns, HOST));
        assert!(!matches(&patterns, "web2.example.com"));
    }

    #[test]
    fn unparseable_lines_are_skipped() {
        let kh = format!(
            "# comment\n\nnonsense\n{HOST} ssh-ed25519 !!!\n{}",
            line(HOST, &key(1))
        );
        assert_eq!(check(&kh, &plain(&key(1))), Ok(()));
    }

    #[test]
    fn malformed_blobs_are_errors() {
        for blob in [&b""[..], &[0xff; 8], &[0, 0, 0, 1, b'x']] {
            assert!(matches!(check("", blob), Err(HostKeyError::Malformed(_))));
        }
    }

    #[test]
    fn preference_leads_with_what_can_be_checked() {
        let first = |kh: &str| {
            let prefs = known(kh).algorithm_preference(HOST, 22);
            prefs.split(',').next().unwrap().to_string()
        };
        let p256 = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBAoOZmXlNM6eCQZedBEloj4pV7FTPaOPgOC+0gNFeYCM1kzRnxE+35IbRE1kD87lh46trkjhhwB63dlv6/iavE8=";
        assert_eq!(first(""), "ssh-ed25519");
        assert_eq!(first(&format!("{HOST} {p256}")), "ecdsa-sha2-nistp256");
        assert_eq!(
            first(&format!("@cert-authority * {p256}")),
            "ssh-ed25519-cert-v01@openssh.com"
        );
    }

    #[test]
    fn globbing() {
        for (pattern, text, expected) in [
            ("*", "", true),
            ("*.example.com", "a.b.example.com", true),
            ("*.example.com", "example.com", false),
            ("web?", "web1", true),
            ("web?", "web", false),
            ("w*b*1", "webbb21", true),
            ("web", "web1", false),
        ] {
            assert_eq!(
                glob(pattern.as_bytes(), text.as_bytes()),
                expected,
                "{pattern} vs {text}"
            );
        }
    }
}
