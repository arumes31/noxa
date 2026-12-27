//! The authenticated Olm device directory: the signed bundle a device
//! publishes, the checks before one of its keys is claimed, and the signed
//! transitions that reset an account. Port of `internal/e2ee/olmdir`; the
//! error texts match Go.
//!
//! Times are Unix seconds. Signing keys are raw bytes: 32 for a public key,
//! 64 (seed, then public key) for a private key, as Go holds them.

mod reset;

use std::collections::HashSet;
use std::fmt;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use curve25519_dalek::edwards::CompressedEdwardsY;
use curve25519_dalek::montgomery::MontgomeryPoint;
use noxa_gocompat_ed25519::{PRIVATE_KEY_SIZE, sign, verify};
use serde::Serialize;

pub use reset::{
    ChainError, MAX_RESET_CHAIN_PAGES, RESET_VERSION, Reset, ResetPin, ResetReceipt,
    publication_digest, verify_reset_chain,
};

pub const VERSION: &str = "noxa-olm-directory-v1";
pub const PROTOCOL: &str = "noxa-olm-v1";
pub const MAX_KEYS: usize = 100;
pub const MAX_BYTES: usize = 24 << 10;
pub const MAX_LIFETIME: Duration = Duration::from_secs(7 * 24 * 60 * 60);
pub const DELIVERY_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// The largest integer JavaScript holds exactly; the web client reads the
/// same numbers.
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

const SERVER_PREFIX: &str = "tls-sha256:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Invalid,
    IdentityChanged,
    /// The public half of a signing key is not a curve point. Go signs with
    /// such a key and makes a signature that nothing verifies.
    SigningKey,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "invalid Olm directory bundle",
            Self::IdentityChanged => "Olm account identity changed; explicit approval required",
            Self::SigningKey => "the public half of the signing key is not a curve point",
        })
    }
}

impl std::error::Error for Error {}

/// 64 lowercase hexadecimal digits.
fn is_fingerprint(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `tls-sha256:` and a fingerprint.
fn is_server(s: &str) -> bool {
    s.strip_prefix(SERVER_PREFIX).is_some_and(is_fingerprint)
}

/// Accepts a verified control-channel certificate fingerprint only: 64
/// hexadecimal digits or 32 pairs of them separated by colons. An
/// AuthResponse over an unauthenticated transport does not establish trust.
pub fn server_binding(verified_fingerprint: &str) -> Result<String, Error> {
    // No other letter becomes a hexadecimal digit in lower case.
    let mut f = verified_fingerprint.to_ascii_lowercase();
    let pairs = f.len() == 95
        && f.bytes()
            .enumerate()
            .all(|(i, b)| (b == b':') == (i % 3 == 2));
    if pairs && is_fingerprint(&f.replace(':', "")) {
        f = f.replace(':', "");
    }
    if is_fingerprint(&f) {
        Ok(format!("{SERVER_PREFIX}{f}"))
    } else {
        Err(Error::Invalid)
    }
}

/// A name of 1 to 128 bytes without control characters.
pub fn valid_text(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control)
}

/// Decodes `N` bytes from unpadded base64. Only the one canonical text is
/// taken.
fn raw<const N: usize>(s: &str) -> Option<[u8; N]> {
    let bytes: [u8; N] = STANDARD_NO_PAD.decode(s).ok()?.try_into().ok()?;
    (STANDARD_NO_PAD.encode(bytes) == s).then_some(bytes)
}

/// Decodes vodozemac's big-endian uint64 identifier, bounded to SQL int64.
pub fn key_number(id: &str) -> Result<i64, Error> {
    raw(id)
        .and_then(|b| i64::try_from(u64::from_be_bytes(b)).ok())
        .ok_or(Error::Invalid)
}

/// A canonically encoded X25519 public key that is not of low order.
pub fn valid_curve(s: &str) -> bool {
    // 2^255 - 19, little-endian.
    const P: [u8; 32] = {
        let mut p = [0xff; 32];
        p[0] = 0xed;
        p[31] = 0x7f;
        p
    };
    let Some(b) = raw::<32>(s) else {
        return false;
    };
    // RFC 7748 permits noncanonical encodings; directory v1 deliberately does not.
    if b.iter().rev().ge(P.iter().rev()) {
        return false;
    }
    let mut seed = [0; 32];
    seed[0] = 42;
    MontgomeryPoint(b).mul_clamped(seed).0 != [0; 32]
}

/// A canonically encoded Ed25519 public key that is not of small order.
pub fn valid_signing(s: &str) -> bool {
    let Some(compressed) = raw(s).map(CompressedEdwardsY) else {
        return false;
    };
    compressed
        .decompress()
        .is_some_and(|p| p.compress() == compressed && !p.is_small_order())
}

/// The JSON form of a field as `encoding/json` of Go 1.27.5 reads and
/// writes it; `rust/olmdir-rs/proof/constants.txt` holds what Go answers,
/// and `rust/MAP.md` what stays different.
pub(crate) mod go_json {
    use base64::Engine as _;
    use base64::alphabet::STANDARD;
    use base64::engine::general_purpose::{GeneralPurpose, PAD};
    use serde::de::{DeserializeOwned, Error, MapAccess};
    use serde::{Serialize, Serializer};

    const BASE64: GeneralPurpose =
        GeneralPurpose::new(&STANDARD, PAD.with_decode_allow_trailing_bits(true));

    /// Go's `strings.EqualFold` for ASCII struct field names (`ſ` -> `s`, `K` -> `k`).
    pub fn fold_eq(name: &str, ascii: &str) -> bool {
        name.chars()
            .map(|c| match c {
                '\u{017f}' => 's',
                '\u{212a}' => 'k',
                _ => c.to_ascii_lowercase(),
            })
            .eq(ascii.chars())
    }

    pub trait GoField {
        fn read<'de, A: MapAccess<'de>>(&mut self, map: &mut A) -> Result<(), A::Error>;
    }

    fn read_scalar<'de, T: DeserializeOwned, A: MapAccess<'de>>(
        dst: &mut T,
        map: &mut A,
    ) -> Result<(), A::Error> {
        if let Some(v) = map.next_value()? {
            *dst = v;
        }
        Ok(())
    }

    impl GoField for String {
        fn read<'de, A: MapAccess<'de>>(&mut self, map: &mut A) -> Result<(), A::Error> {
            read_scalar(self, map)
        }
    }

    impl GoField for i64 {
        fn read<'de, A: MapAccess<'de>>(&mut self, map: &mut A) -> Result<(), A::Error> {
            read_scalar(self, map)
        }
    }

    impl GoField for Vec<crate::Key> {
        fn read<'de, A: MapAccess<'de>>(&mut self, map: &mut A) -> Result<(), A::Error> {
            let list: Option<Vec<Option<crate::Key>>> = map.next_value()?;
            *self = list
                .unwrap_or_default()
                .into_iter()
                .map(Option::unwrap_or_default)
                .collect();
            Ok(())
        }
    }

    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Bytes {
        Text(String),
        List(Vec<Option<u8>>),
    }

    impl GoField for Vec<u8> {
        fn read<'de, A: MapAccess<'de>>(&mut self, map: &mut A) -> Result<(), A::Error> {
            *self = match map.next_value::<Option<Bytes>>()? {
                None => Vec::new(),
                Some(Bytes::Text(s)) => BASE64
                    .decode(s.replace(['\r', '\n'], ""))
                    .map_err(A::Error::custom)?,
                Some(Bytes::List(l)) => l.into_iter().map(Option::unwrap_or_default).collect(),
            };
            Ok(())
        }
    }

    pub fn write_list<S: Serializer, T: Serialize>(list: &[T], s: S) -> Result<S::Ok, S::Error> {
        if list.is_empty() {
            s.serialize_none()
        } else {
            list.serialize(s)
        }
    }

    pub fn write_bytes<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        if bytes.is_empty() {
            s.serialize_none()
        } else {
            s.serialize_str(&BASE64.encode(bytes))
        }
    }
}

/// Declares a Go-compatible serde struct: derives `Serialize` and implements
/// `Deserialize` accepting a JSON object or `null`, rejecting JSON arrays (`[]`),
/// matching names case-insensitively (`EqualFold`), and applying duplicate keys
/// in order (`null` leaves scalar fields intact).
macro_rules! go_struct {
    ($(#[$meta:meta])* pub struct $ty:ident { $($(#[$fmeta:meta])* pub $field:ident : $fty:ty),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
        pub struct $ty { $($(#[$fmeta])* pub $field: $fty,)+ }
        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct V;
                impl<'de> serde::de::Visitor<'de> for V {
                    type Value = $ty;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("a JSON object or null") }
                    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> { Ok(<$ty>::default()) }
                    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut m: A) -> Result<Self::Value, A::Error> {
                        use $crate::go_json::{GoField, fold_eq};
                        let mut out = <$ty>::default();
                        while let Some(k) = m.next_key::<String>()? {
                            let mut hit = false;
                            $(if !hit && fold_eq(&k, stringify!($field)) { out.$field.read(&mut m)?; hit = true; })+
                            if !hit { let _ = m.next_value::<serde::de::IgnoredAny>()?; }
                        }
                        Ok(out)
                    }
                }
                d.deserialize_any(V)
            }
        }
    };
}
pub(crate) use go_struct;

/// The transcript of a list of fields: each as its length in bytes, a
/// colon and the field. It does not depend on a JSON layout.
fn transcript(fields: &[&str]) -> Vec<u8> {
    fields
        .iter()
        .map(|f| format!("{}:{f}", f.len()))
        .collect::<String>()
        .into_bytes()
}

/// Whether `signature` is the signature of `key` over `transcript`.
fn signed(key: &[u8], transcript: &[u8], signature: &[u8]) -> bool {
    key.len() == 32 && verify(key, transcript, signature)
}

/// Signs `transcript` with a private key of 64 bytes.
fn sign_transcript(key: &[u8], transcript: &[u8]) -> Result<Vec<u8>, Error> {
    let key: &[u8; PRIVATE_KEY_SIZE] = key.try_into().map_err(|_| Error::Invalid)?;
    Ok(sign(key, transcript).ok_or(Error::SigningKey)?.to_vec())
}

go_struct! {
    /// A one-time key and its identifier.
    pub struct Key {
        pub id: String,
        pub key: String,
    }
}

go_struct! {
    /// What a device publishes to the directory.
    pub struct Bundle {
        pub version: String,
        pub protocol: String,
        pub server: String,
        pub principal: String,
        pub device_id: String,
        pub account_epoch: i64,
        pub generation: i64,
        pub issued_at: i64,
        pub expires_at: i64,
        pub identity: String,
        pub signing: String,
        #[serde(serialize_with = "go_json::write_list")]
        pub one_time_keys: Vec<Key>,
        #[serde(serialize_with = "go_json::write_bytes")]
        pub signature: Vec<u8>,
    }
}

impl Bundle {
    /// The signed bytes. Key order is signed; callers must persist and retry
    /// the original ordered bundle.
    pub fn transcript(&self) -> Result<Vec<u8>, Error> {
        let safe = |n: i64| (1..=MAX_SAFE_INTEGER).contains(&n);
        let valid = self.version == VERSION
            && self.protocol == PROTOCOL
            && is_server(&self.server)
            && valid_text(&self.principal)
            && valid_text(&self.device_id)
            && safe(self.account_epoch)
            && safe(self.generation)
            && self.issued_at >= 1
            && self.expires_at > self.issued_at
            && self.expires_at <= MAX_SAFE_INTEGER
            && self.expires_at - self.issued_at <= MAX_LIFETIME.as_secs() as i64
            && valid_curve(&self.identity)
            && valid_signing(&self.signing)
            && (1..=MAX_KEYS).contains(&self.one_time_keys.len());
        if !valid {
            return Err(Error::Invalid);
        }
        let numbers = [
            self.account_epoch,
            self.generation,
            self.issued_at,
            self.expires_at,
        ]
        .map(|n| n.to_string());
        let count = self.one_time_keys.len().to_string();
        let mut fields = vec![
            &*self.version,
            &self.protocol,
            &self.server,
            &self.principal,
            &self.device_id,
        ];
        fields.extend(numbers.iter().map(String::as_str));
        fields.extend([&*self.identity, &self.signing, &count]);
        let (mut ids, mut keys) = (HashSet::new(), HashSet::new());
        for k in &self.one_time_keys {
            let fresh = key_number(&k.id).is_ok() && ids.insert(&k.id) && keys.insert(&k.key);
            if !fresh || k.key == self.identity || !valid_curve(&k.key) {
                return Err(Error::Invalid);
            }
            fields.extend([&*k.id, &k.key]);
        }
        Ok(transcript(&fields))
    }

    /// Checks the bundle for a new claim at `now`: its form, whose it is,
    /// that it is neither from the future nor expired, and the signature of
    /// the noXa device key `key`.
    pub fn verify(
        &self,
        key: &[u8],
        server: &str,
        principal: &str,
        device: &str,
        now: i64,
    ) -> Result<(), Error> {
        // Go's int64 wraps, so the sum is taken the same way.
        let current = self.issued_at <= now.wrapping_add(300) && self.expires_at > now;
        if current {
            self.verify_evidence(key, server, principal, device)
        } else {
            Err(Error::Invalid)
        }
    }

    /// Requires a signing key obtained from a currently trusted device chain
    /// and an independently pinned Olm identity (empty only on first
    /// approval), and returns the claimed one-time key.
    #[allow(clippy::too_many_arguments)]
    pub fn verify_claim(
        &self,
        key: &[u8],
        server: &str,
        principal: &str,
        device: &str,
        pinned_identity: &str,
        claimed_id: &str,
        now: i64,
    ) -> Result<Key, Error> {
        self.verify(key, server, principal, device, now)?;
        if !pinned_identity.is_empty() && pinned_identity != self.identity {
            return Err(Error::IdentityChanged);
        }
        self.one_time_key(claimed_id)
    }

    fn one_time_key(&self, id: &str) -> Result<Key, Error> {
        self.one_time_keys
            .iter()
            .find(|k| k.id == id)
            .cloned()
            .ok_or(Error::Invalid)
    }

    /// Creates the publication using the existing authenticated noXa device
    /// private key. The caller must atomically persist its account snapshot
    /// and this exact signed publication before sending either to the
    /// directory.
    pub fn sign(mut self, noxa_device_key: &[u8]) -> Result<Bundle, Error> {
        self.signature = sign_transcript(noxa_device_key, &self.transcript()?)?;
        Ok(self)
    }

    /// Validates immutable signed identity evidence for an admitted delayed
    /// initial packet. Publication expiry forbids new claims, not receipt.
    /// The caller independently verifies the admitted claim or session and
    /// the current trust.
    pub fn verify_evidence(
        &self,
        key: &[u8],
        server: &str,
        principal: &str,
        device: &str,
    ) -> Result<(), Error> {
        let valid = self.transcript().is_ok_and(|t| {
            self.server == server
                && self.principal == principal
                && self.device_id == device
                && signed(key, &t, &self.signature)
        });
        if valid { Ok(()) } else { Err(Error::Invalid) }
    }

    /// Like [`Bundle::verify_claim`] for a key the directory reserved until
    /// `claim_until`, which may lie up to an hour past the bundle's expiry.
    #[allow(clippy::too_many_arguments)]
    pub fn verify_reserved_claim(
        &self,
        key: &[u8],
        server: &str,
        principal: &str,
        device: &str,
        pinned_identity: &str,
        claimed_id: &str,
        claim_until: i64,
        now: i64,
    ) -> Result<Key, Error> {
        // Go's int64 wraps, so the sums are taken the same way.
        let valid = claim_until > now
            && claim_until <= self.expires_at.wrapping_add(3600)
            && self.issued_at <= now.wrapping_add(300)
            && self.verify_evidence(key, server, principal, device).is_ok()
            && (pinned_identity.is_empty() || pinned_identity == self.identity);
        if valid {
            self.one_time_key(claimed_id)
        } else {
            Err(Error::Invalid)
        }
    }
}
