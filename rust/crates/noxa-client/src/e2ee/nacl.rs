//! Pure-Rust NaCl `secretbox`, `box`, and anonymous sealed box
//! (`crypto_box_seal`) compatible with `golang.org/x/crypto/nacl/{box,secretbox}`,
//! plus symlink-safe regular-file reading and cross-process state locking.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

use blake2::digest::consts::U24;
use blake2::{Blake2b, Digest};
use crypto_secretbox::aead::{Aead, KeyInit};
use crypto_secretbox::{Nonce, XSalsa20Poly1305};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

use crate::fs_util::{create_dir_all_mode, open_parent_root};

/// Poly1305 authentication tag overhead in bytes (`secretbox.Overhead` / `box.Overhead`).
pub const SECRETBOX_OVERHEAD: usize = 16;

/// NaCl nonce length in bytes (XSalsa20).
pub const NACL_NONCE_LEN: usize = 24;

/// Overhead of `box_seal_anonymous`: 32-byte ephemeral public key + 16-byte tag.
pub const ANONYMOUS_OVERHEAD: usize = 32 + SECRETBOX_OVERHEAD;

/// Generates a fresh X25519 key pair `(public, private)` using OS randomness.
pub fn generate_keypair() -> Result<([u8; 32], Zeroizing<[u8; 32]>), String> {
    let mut priv_bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(priv_bytes.as_mut()).map_err(|e| format!("generating X25519 key: {e}"))?;
    let secret = StaticSecret::from(*priv_bytes);
    let public = PublicKey::from(&secret);
    let out_priv = Zeroizing::new(secret.to_bytes());
    Ok((*public.as_bytes(), out_priv))
}

/// Reports whether `public_key` produces a contributory X25519 shared secret
/// (rejecting the all-zero key and all small-subgroup Curve25519 points).
#[must_use]
pub fn is_contributory_public_key(public_key: &[u8; 32]) -> bool {
    let probe = StaticSecret::from([1u8; 32]);
    probe
        .diffie_hellman(&PublicKey::from(*public_key))
        .was_contributory()
}

/// Fills a fixed-size buffer with OS cryptographic random bytes.
pub fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).map_err(|e| format!("generating random bytes: {e}"))?;
    Ok(buf)
}

/// Encrypts `plaintext` with XSalsa20-Poly1305 (`nacl/secretbox.Seal`).
pub fn secretbox_seal(plaintext: &[u8], nonce: &[u8; NACL_NONCE_LEN], key: &[u8; 32]) -> Vec<u8> {
    let cipher = XSalsa20Poly1305::new(key.into());
    cipher
        .encrypt(Nonce::from_slice(nonce), plaintext)
        .expect("secretbox encryption does not fail for bounded messages")
}

/// Decrypts `ciphertext` with XSalsa20-Poly1305 (`nacl/secretbox.Open`).
pub fn secretbox_open(
    ciphertext: &[u8],
    nonce: &[u8; NACL_NONCE_LEN],
    key: &[u8; 32],
) -> Option<Zeroizing<Vec<u8>>> {
    if ciphertext.len() < SECRETBOX_OVERHEAD {
        return None;
    }
    let cipher = XSalsa20Poly1305::new(key.into());
    cipher
        .decrypt(Nonce::from_slice(nonce), ciphertext)
        .ok()
        .map(Zeroizing::new)
}

/// Derives the shared NaCl box key from `(peer_public, own_private)` via
/// X25519 + HSalsa20(0^16) (`nacl/box.Precompute`), rejecting non-contributory
/// or low-order Curve25519 points.
pub fn box_precompute(
    peer_public: &[u8; 32],
    own_private: &[u8; 32],
) -> Option<Zeroizing<[u8; 32]>> {
    let secret = StaticSecret::from(*own_private);
    let shared = secret.diffie_hellman(&PublicKey::from(*peer_public));
    if !shared.was_contributory() {
        return None;
    }
    let zero_nonce = [0u8; 16];
    let mut derived = salsa20::hsalsa::<salsa20::cipher::consts::U10>(
        shared.as_bytes().into(),
        (&zero_nonce).into(),
    );
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&derived);
    derived.as_mut_slice().zeroize();
    Some(out)
}

/// Encrypts `plaintext` with `nacl/box.Seal`, failing on non-contributory
/// peer public keys.
pub fn box_seal(
    plaintext: &[u8],
    nonce: &[u8; NACL_NONCE_LEN],
    peer_public: &[u8; 32],
    own_private: &[u8; 32],
) -> Result<Vec<u8>, String> {
    let shared = box_precompute(peer_public, own_private)
        .ok_or_else(|| "non-contributory Curve25519 public key".to_owned())?;
    Ok(secretbox_seal(plaintext, nonce, &shared))
}

/// Decrypts `ciphertext` with `nacl/box.Open`, rejecting non-contributory
/// peer public keys.
pub fn box_open(
    ciphertext: &[u8],
    nonce: &[u8; NACL_NONCE_LEN],
    peer_public: &[u8; 32],
    own_private: &[u8; 32],
) -> Option<Zeroizing<Vec<u8>>> {
    let shared = box_precompute(peer_public, own_private)?;
    secretbox_open(ciphertext, nonce, &shared)
}

fn anonymous_nonce(
    ephemeral_public: &[u8; 32],
    recipient_public: &[u8; 32],
) -> [u8; NACL_NONCE_LEN] {
    let mut hasher = Blake2b::<U24>::new();
    hasher.update(ephemeral_public);
    hasher.update(recipient_public);
    let digest = hasher.finalize();
    let mut nonce = [0u8; NACL_NONCE_LEN];
    nonce.copy_from_slice(&digest);
    nonce
}

/// Seals `plaintext` anonymously to `recipient_public` (`nacl/box.SealAnonymous`).
pub fn box_seal_anonymous(
    plaintext: &[u8],
    recipient_public: &[u8; 32],
) -> Result<Vec<u8>, String> {
    let (eph_pub, eph_priv) = generate_keypair()?;
    let nonce = anonymous_nonce(&eph_pub, recipient_public);
    let sealed = box_seal(plaintext, &nonce, recipient_public, &eph_priv)?;
    let mut out = Vec::with_capacity(32 + sealed.len());
    out.extend_from_slice(&eph_pub);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Opens an anonymous sealed box (`nacl/box.OpenAnonymous`).
pub fn box_open_anonymous(
    sealed: &[u8],
    recipient_public: &[u8; 32],
    recipient_private: &[u8; 32],
) -> Option<Zeroizing<Vec<u8>>> {
    if sealed.len() < ANONYMOUS_OVERHEAD {
        return None;
    }
    let eph_pub: [u8; 32] = sealed[..32].try_into().ok()?;
    let nonce = anonymous_nonce(&eph_pub, recipient_public);
    box_open(&sealed[32..], &nonce, &eph_pub, recipient_private)
}

/// Reads a private regular file confined to its parent directory, refusing
/// symlinks and non-regular files and capping the read at `max_bytes`
/// (`0` = unbounded). Returns `Ok(None)` when the file or parent directory
/// does not exist.
pub(crate) fn read_private_regular_file(
    path: &Path,
    max_bytes: usize,
) -> io::Result<Option<Vec<u8>>> {
    let (dir, name) = match open_parent_root(path) {
        Ok(pair) => pair,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta = match dir.symlink_metadata(&name) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if meta.is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "refusing non-regular or symlink state file",
        ));
    }
    let mut file = dir.open(&name)?;
    if max_bytes == 0 {
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;
        return Ok(Some(buf));
    }
    let limit = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    file.take(limit).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "state file exceeds maximum allowed size",
        ));
    }
    Ok(Some(buf))
}

/// Ensures `path` is not a symlink before an atomic write replaces it.
pub(crate) fn reject_existing_symlink(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to write through a symlink",
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Acquires a cross-process exclusive advisory lock on a sibling lock file
/// inside `dir` (created with `0o700` / `0o600` on Unix).
pub(crate) fn lock_state_dir(dir: &Path, lock_name: &str) -> io::Result<File> {
    create_dir_all_mode(dir, 0o700)?;
    let lock_path = dir.join(lock_name);
    reject_existing_symlink(&lock_path)?;
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&lock_path)?;
    file.lock()?;
    Ok(file)
}
