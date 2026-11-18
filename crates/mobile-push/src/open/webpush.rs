//! The receiving side of RFC 8291 (Message Encryption for Web Push) with
//! the `aes128gcm` content coding of RFC 8188 (mobile spec 8.4).
//!
//! Body: `salt (16) ‖ rs (u32 BE) ‖ idlen (1) ‖ keyid (idlen) ‖ records`.
//! With the sender's ephemeral point `as_public` as the key id (RFC 8291
//! section 4) and the user agent's key pair `ua` and auth secret:
//!
//! ```text
//! ecdh     = ECDH(ua_private, as_public)
//! PRK_key  = HMAC-SHA-256(auth_secret, ecdh)
//! IKM      = HMAC-SHA-256(PRK_key, "WebPush: info" ‖ 0x00 ‖ ua_public ‖ as_public ‖ 0x01)
//! PRK      = HMAC-SHA-256(salt, IKM)
//! CEK      = HMAC-SHA-256(PRK, "Content-Encoding: aes128gcm" ‖ 0x00 ‖ 0x01)[0..16]
//! NONCE    = HMAC-SHA-256(PRK, "Content-Encoding: nonce" ‖ 0x00 ‖ 0x01)[0..12]
//! ```
//!
//! Our payload is small, so exactly one record is accepted: its plaintext
//! ends with the last-record delimiter `0x02` and optional zero padding
//! (RFC 8188 section 2). Everything else is refused.

use aws_lc_rs::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::agreement::{self, ECDH_P256, PrivateKey, UnparsedPublicKey};
use aws_lc_rs::encoding::{AsBigEndian as _, EcPrivateKeyBin};
use hermitty_crypto::hmac_sha256;
use hermitty_crypto::zeroize::Zeroizing;

/// Length of the salt.
pub const SALT_LEN: usize = 16;
/// Length of the auth secret.
pub const AUTH_LEN: usize = 16;
/// Length of a P-256 point (uncompressed SEC1).
pub const POINT_LEN: usize = 65;
/// Length of the fixed header with a P-256 key id.
pub const HEADER_LEN: usize = SALT_LEN + 4 + 1 + POINT_LEN;
/// AES-GCM tag length.
pub const TAG_LEN: usize = 16;
/// The record size the relay uses (18.5).
pub const RECORD_SIZE: u32 = 4096;
/// The largest body accepted (one record of at most [`RECORD_SIZE`]).
pub const MAX_BODY: usize = HEADER_LEN + RECORD_SIZE as usize;

/// A key pair and auth secret for a Web Push registration (8.4).
pub struct WebPushSecret {
    /// The private scalar (32 bytes, big-endian).
    pub private: Zeroizing<[u8; 32]>,
    /// The public point (65 bytes).
    pub public: [u8; POINT_LEN],
    /// The auth secret.
    pub auth: Zeroizing<[u8; AUTH_LEN]>,
}

impl std::fmt::Debug for WebPushSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WebPushSecret(..)")
    }
}

/// A new key pair and auth secret (`MobileCore::webpush_keys`).
#[must_use]
pub fn new_secret() -> Option<WebPushSecret> {
    let k = PrivateKey::generate(&ECDH_P256).ok()?;
    let bin: EcPrivateKeyBin<'static> = k.as_be_bytes().ok()?;
    let mut private = Zeroizing::new([0u8; 32]);
    private.copy_from_slice(bin.as_ref().get(..32)?);
    let public = public_of(&private)?;
    let auth = Zeroizing::new(hermitty_crypto::random::<AUTH_LEN>().ok()?);
    Some(WebPushSecret {
        private,
        public,
        auth,
    })
}

/// The public point of a private scalar; `None` for an invalid scalar.
#[must_use]
pub fn public_of(private: &[u8; 32]) -> Option<[u8; POINT_LEN]> {
    let k = PrivateKey::from_private_key(&ECDH_P256, private).ok()?;
    let p = k.compute_public_key().ok()?;
    p.as_ref().try_into().ok()
}

fn ecdh(private: &PrivateKey, peer: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    agreement::agree(private, UnparsedPublicKey::new(&ECDH_P256, peer), (), |s| {
        Ok(Zeroizing::new(s.to_vec()))
    })
    .ok()
}

/// The content key and nonce of RFC 8291 section 3.4 and RFC 8188
/// section 2.2.
fn derive(
    ecdh: &[u8],
    auth: &[u8; AUTH_LEN],
    ua_public: &[u8; POINT_LEN],
    as_public: &[u8],
    salt: &[u8],
) -> (Zeroizing<[u8; 16]>, [u8; 12]) {
    let prk_key = Zeroizing::new(hmac_sha256(auth, ecdh));
    let mut info = Vec::with_capacity(14 + 2 * POINT_LEN + 1);
    info.extend_from_slice(b"WebPush: info\0");
    info.extend_from_slice(ua_public);
    info.extend_from_slice(as_public);
    info.push(1);
    let ikm = Zeroizing::new(hmac_sha256(&*prk_key, &info));
    let prk = Zeroizing::new(hmac_sha256(salt, &*ikm));
    let cek_full = Zeroizing::new(hmac_sha256(&*prk, b"Content-Encoding: aes128gcm\0\x01"));
    let nonce_full = hmac_sha256(&*prk, b"Content-Encoding: nonce\0\x01");
    let mut cek = Zeroizing::new([0u8; 16]);
    cek.copy_from_slice(&cek_full[..16]);
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&nonce_full[..12]);
    (cek, nonce)
}

/// Decrypts a Web Push body for the key pair `ua_private` and the auth
/// secret; the plaintext of its single record without delimiter and
/// padding. `None` for any malformed or unauthentic body.
#[must_use]
pub fn decrypt(
    ua_private: &[u8; 32],
    auth: &[u8; AUTH_LEN],
    body: &[u8],
) -> Option<Zeroizing<Vec<u8>>> {
    if body.len() < HEADER_LEN + TAG_LEN + 1 || body.len() > MAX_BODY {
        return None;
    }
    let salt = &body[..SALT_LEN];
    let rs = u32::from_be_bytes(body[SALT_LEN..SALT_LEN + 4].try_into().ok()?);
    let idlen = usize::from(body[SALT_LEN + 4]);
    if idlen != POINT_LEN || rs < 18 {
        return None;
    }
    let as_public = &body[SALT_LEN + 5..HEADER_LEN];
    if as_public[0] != 0x04 {
        return None;
    }
    let record = &body[HEADER_LEN..];
    // One record only: it fills at most `rs` bytes.
    if record.len() > rs as usize {
        return None;
    }
    let private = PrivateKey::from_private_key(&ECDH_P256, ua_private).ok()?;
    let ua_public: [u8; POINT_LEN] = private
        .compute_public_key()
        .ok()?
        .as_ref()
        .try_into()
        .ok()?;
    let secret = ecdh(&private, as_public)?;
    let (cek, nonce) = derive(&secret, auth, &ua_public, as_public, salt);
    let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &*cek).ok()?);
    let mut buf = Zeroizing::new(record.to_vec());
    let plain = key
        .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut buf)
        .ok()?;
    // The last record: `data ‖ 0x02 ‖ 0x00*`.
    let end = plain.iter().rposition(|&b| b != 0)?;
    if plain[end] != 0x02 {
        return None;
    }
    Some(Zeroizing::new(plain[..end].to_vec()))
}

/// The sending side for one record (tests and fuzz seeds only; the relay
/// encrypts in production): `as_private` and `salt` as given, record size
/// 4096, no padding.
#[doc(hidden)]
#[must_use]
pub fn encrypt_with(
    as_private: &[u8; 32],
    salt: &[u8; SALT_LEN],
    ua_public: &[u8; POINT_LEN],
    auth: &[u8; AUTH_LEN],
    plaintext: &[u8],
) -> Option<Vec<u8>> {
    if plaintext.len() + 1 + TAG_LEN > RECORD_SIZE as usize {
        return None;
    }
    let private = PrivateKey::from_private_key(&ECDH_P256, as_private).ok()?;
    let as_public: [u8; POINT_LEN] = private
        .compute_public_key()
        .ok()?
        .as_ref()
        .try_into()
        .ok()?;
    let secret = ecdh(&private, ua_public)?;
    let (cek, nonce) = derive(&secret, auth, ua_public, &as_public, salt);
    let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &*cek).ok()?);
    let mut record = plaintext.to_vec();
    record.push(0x02);
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::empty(),
        &mut record,
    )
    .ok()?;
    let mut out = Vec::with_capacity(HEADER_LEN + record.len());
    out.extend_from_slice(salt);
    out.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    out.push(POINT_LEN as u8);
    out.extend_from_slice(&as_public);
    out.extend_from_slice(&record);
    Some(out)
}

/// The intermediate values of RFC 8291 Appendix A (tests compare them):
/// the content key and the nonce for a given body.
#[doc(hidden)]
#[must_use]
pub fn intermediates(
    ua_private: &[u8; 32],
    auth: &[u8; AUTH_LEN],
    body: &[u8],
) -> Option<([u8; 16], [u8; 12])> {
    if body.len() < HEADER_LEN {
        return None;
    }
    let private = PrivateKey::from_private_key(&ECDH_P256, ua_private).ok()?;
    let ua_public: [u8; POINT_LEN] = private
        .compute_public_key()
        .ok()?
        .as_ref()
        .try_into()
        .ok()?;
    let as_public = &body[SALT_LEN + 5..HEADER_LEN];
    let secret = ecdh(&private, as_public)?;
    let (cek, nonce) = derive(&secret, auth, &ua_public, as_public, &body[..SALT_LEN]);
    Some((*cek, nonce))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_refuses_tampering() {
        let ua = new_secret().unwrap();
        let sender = new_secret().unwrap();
        let body = encrypt_with(&sender.private, &[7; 16], &ua.public, &ua.auth, b"hello").unwrap();
        assert_eq!(&*decrypt(&ua.private, &ua.auth, &body).unwrap(), b"hello");
        // Another auth secret, another key, a flipped bit, a cut body.
        assert!(decrypt(&ua.private, &[0; 16], &body).is_none());
        assert!(decrypt(&sender.private, &ua.auth, &body).is_none());
        // Salt, key id length, key id, ciphertext (the record size is not
        // authenticated: any value the record fits in is accepted).
        for i in [0, 20, 30, body.len() - 1] {
            let mut b = body.clone();
            b[i] ^= 1;
            assert!(decrypt(&ua.private, &ua.auth, &b).is_none(), "byte {i}");
        }
        assert!(decrypt(&ua.private, &ua.auth, &body[..body.len() - 1]).is_none());
        assert!(decrypt(&ua.private, &ua.auth, &[]).is_none());
        // A record size smaller than the record.
        let mut b = body.clone();
        b[16..20].copy_from_slice(&20u32.to_be_bytes());
        assert!(decrypt(&ua.private, &ua.auth, &b).is_none());
        assert_eq!(public_of(&ua.private), Some(ua.public));
        assert!(public_of(&[0; 32]).is_none());
        assert_eq!(format!("{ua:?}"), "WebPushSecret(..)");
    }
}
