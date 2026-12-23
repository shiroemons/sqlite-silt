#![forbid(unsafe_code)]
//! Authenticated encryption envelope (`SILTENC\0` v1) for `.silt` index files.
//!
//! # Cryptographic Design
//! - **AEAD**: `XChaCha20-Poly1305` (NCC Group audited Pure-Rust `chacha20poly1305`, constant-time
//!   across `x86_64`, ARM64 mobile, and WebAssembly) in 64 KiB STREAM chunked mode.
//! - **Per-Chunk Nonce (192-bit / 24 bytes)**:
//!   `nonce_prefix[0..16] || chunk_index_be_7bytes[16..23] || final_flag[23]`
//!   where `final_flag` is `0x00` for non-final chunks and `0x01` for the final chunk,
//!   preventing chunk reordering, duplication, substitution, and stream truncation.
//! - **Header Authentication (AAD)**: The entire 64-byte header is passed as AEAD associated data
//!   on every chunk so any header tampering fails authentication immediately.
//! - **Key Derivation**:
//!   - 32-byte raw keys (Keychain / Android Keystore / KMS): **HKDF-SHA256** (RFC 5869) with a
//!     fresh 128-bit per-file random salt.
//!   - Passphrases (offline / CLI): **Argon2id** (RFC 9106 / OWASP recommended baseline:
//!     `m = 19_456 KiB`, `t = 2`, `p = 1`).
//! - **Memory Hygiene**: All keys, derived subkeys, and decrypted index buffers are wrapped in
//!   `zeroize::Zeroizing` so sensitive material is scrubbed from RAM on drop.

use std::fmt;
#[cfg(not(target_family = "wasm"))]
use std::path::Path;

use argon2::{Algorithm, Argon2, Block, Params, Version};
use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::error::{Result, SiltError};
use crate::format::{read_u16_le, read_u32_le, read_u64_le};
use crate::types::write_slice;

/// Magic bytes at the start of every encrypted `.silt` v1 envelope.
pub const ENCRYPTED_MAGIC: [u8; 8] = *b"SILTENC\0";

/// Current encrypted `.silt` envelope format version.
pub const ENCRYPTED_VERSION: u16 = 1;

/// Fixed byte size of the encrypted `.silt` header (8-byte aligned).
pub const ENCRYPTED_HEADER_SIZE: usize = 64;

/// Default STREAM plaintext chunk size (64 KiB).
pub const DEFAULT_CHUNK_SIZE: u32 = 65_536;

/// Minimum allowed STREAM chunk size when validating untrusted files (4 KiB).
pub const MIN_CHUNK_SIZE: u32 = 4_096;

/// Maximum allowed STREAM chunk size when validating untrusted files (1 MiB).
pub const MAX_CHUNK_SIZE: u32 = 1_048_576;

/// Poly1305 authentication tag length appended to each ciphertext chunk.
pub const AEAD_TAG_SIZE: usize = 16;

/// Required length of a raw symmetric encryption key in bytes (256 bits).
pub const RAW_KEY_LEN: usize = 32;

/// OWASP 2025/2026 baseline Argon2id memory cost in KiB (~19 MiB).
pub const DEFAULT_ARGON2_M_KIB: u32 = 19_456;

/// OWASP 2025/2026 baseline Argon2id time cost (iterations).
pub const DEFAULT_ARGON2_T_COST: u16 = 2;

/// OWASP 2025/2026 baseline Argon2id parallelism lanes.
pub const DEFAULT_ARGON2_P_COST: u16 = 1;

/// Upper bound on Argon2id memory cost accepted from untrusted headers (256 MiB) to prevent memory exhaustion.
const MAX_ARGON2_M_KIB: u32 = 262_144;
const MIN_ARGON2_M_KIB: u32 = 8;
const MAX_ARGON2_T_COST: u16 = 16;
const MAX_ARGON2_P_COST: u16 = 16;

const HKDF_INFO: &[u8] = b"silt-enc-v1-payload";

/// Cipher identifier stored in [`EncryptedHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum CipherKind {
    /// `XChaCha20-Poly1305` in 64 KiB STREAM chunked AEAD mode.
    XChaCha20Poly1305 = 1,
}

impl CipherKind {
    fn from_u8(raw: u8) -> Result<Self> {
        match raw {
            1 => Ok(Self::XChaCha20Poly1305),
            other => Err(SiltError::InvalidFormat(format!(
                "unsupported encrypted .silt cipher id: {other}"
            ))),
        }
    }

    /// Returns the human-readable cipher name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::XChaCha20Poly1305 => "xchacha20-poly1305",
        }
    }
}

/// Key derivation function identifier stored in [`EncryptedHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum KdfKind {
    /// HKDF-SHA256 (RFC 5869) for 256-bit high-entropy raw keys (Keychain / Keystore / KMS).
    HkdfSha256 = 1,
    /// Argon2id (RFC 9106) for human-chosen passphrases.
    Argon2id = 2,
}

impl KdfKind {
    fn from_u8(raw: u8) -> Result<Self> {
        match raw {
            1 => Ok(Self::HkdfSha256),
            2 => Ok(Self::Argon2id),
            other => Err(SiltError::InvalidFormat(format!(
                "unsupported encrypted .silt KDF id: {other}"
            ))),
        }
    }

    /// Returns the human-readable KDF name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HkdfSha256 => "hkdf-sha256",
            Self::Argon2id => "argon2id",
        }
    }
}

/// Secret key material used to encrypt or decrypt a `.silt` snapshot.
///
/// Secrets are wrapped in [`Zeroizing`] and redacted in [`fmt::Debug`].
#[derive(Clone)]
pub enum SiltKey {
    /// High-entropy 256-bit symmetric key (recommended for Keychain / Android Keystore / KMS).
    RawKey(Zeroizing<[u8; RAW_KEY_LEN]>),
    /// Human-entered passphrase stretched with Argon2id.
    Passphrase(Zeroizing<String>),
}

impl fmt::Debug for SiltKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RawKey(_) => f.write_str("SiltKey::RawKey([REDACTED])"),
            Self::Passphrase(_) => f.write_str("SiltKey::Passphrase([REDACTED])"),
        }
    }
}

impl SiltKey {
    /// Constructs a [`SiltKey`] from a 32-byte raw key.
    #[must_use]
    pub fn from_raw_bytes(bytes: [u8; RAW_KEY_LEN]) -> Self {
        Self::RawKey(Zeroizing::new(bytes))
    }

    /// Constructs a [`SiltKey`] from a byte slice that must be exactly 32 bytes long.
    ///
    /// # Errors
    /// Returns [`SiltError::DecryptionFailed`] if `slice.len() != 32`.
    pub fn from_raw_slice(slice: &[u8]) -> Result<Self> {
        let arr: [u8; RAW_KEY_LEN] = slice.try_into().map_err(|_| {
            SiltError::DecryptionFailed(format!(
                "raw encryption key must be exactly {RAW_KEY_LEN} bytes (got {})",
                slice.len()
            ))
        })?;
        Ok(Self::from_raw_bytes(arr))
    }

    /// Parses a 64-character hexadecimal string into a 32-byte [`SiltKey::RawKey`].
    ///
    /// # Errors
    /// Returns [`SiltError::DecryptionFailed`] if the hex string is not 64 valid hex digits.
    pub fn from_hex(hex_str: &str) -> Result<Self> {
        let trimmed = hex_str.strip_prefix('\u{feff}').unwrap_or(hex_str).trim();
        let bytes = trimmed.as_bytes();
        if bytes.len() != RAW_KEY_LEN * 2 {
            return Err(SiltError::DecryptionFailed(format!(
                "hex encryption key must be {} hex characters (got {})",
                RAW_KEY_LEN * 2,
                bytes.len()
            )));
        }
        let mut out = Zeroizing::new([0_u8; RAW_KEY_LEN]);
        for idx in 0..RAW_KEY_LEN {
            let hi = bytes
                .get(idx.saturating_mul(2))
                .and_then(|&b| hex_nibble(b))
                .ok_or_else(|| {
                    SiltError::DecryptionFailed(
                        "invalid hex character in encryption key".to_owned(),
                    )
                })?;
            let lo = bytes
                .get(idx.saturating_mul(2).saturating_add(1))
                .and_then(|&b| hex_nibble(b))
                .ok_or_else(|| {
                    SiltError::DecryptionFailed(
                        "invalid hex character in encryption key".to_owned(),
                    )
                })?;
            if let Some(slot) = out.get_mut(idx) {
                *slot = (hi << 4) | lo;
            }
        }
        Ok(Self::RawKey(out))
    }

    /// Constructs a [`SiltKey::Passphrase`] for Argon2id key stretching.
    ///
    /// # Errors
    /// Returns [`SiltError::DecryptionFailed`] if `passphrase` is empty.
    pub fn from_passphrase(passphrase: impl Into<String>) -> Result<Self> {
        let s = passphrase.into();
        if s.is_empty() {
            return Err(SiltError::DecryptionFailed(
                "encryption passphrase must not be empty".to_owned(),
            ));
        }
        Ok(Self::Passphrase(Zeroizing::new(s)))
    }

    /// Generates a fresh 256-bit cryptographically secure random key using OS CSPRNG.
    ///
    /// # Errors
    /// Returns [`SiltError::DecryptionFailed`] if the OS CSPRNG fails.
    pub fn generate_random() -> Result<Self> {
        let mut buf = Zeroizing::new([0_u8; RAW_KEY_LEN]);
        fill_random(buf.as_mut())?;
        Ok(Self::RawKey(buf))
    }

    /// Loads a 32-byte raw key from a file containing either 64 hex characters or 32 raw bytes.
    ///
    /// # Errors
    /// Returns [`SiltError::Io`] or [`SiltError::DecryptionFailed`] if reading or parsing fails.
    #[cfg(not(target_family = "wasm"))]
    pub fn from_key_file(path: impl AsRef<Path>) -> Result<Self> {
        let raw = Zeroizing::new(std::fs::read(path)?);
        if raw.len() == RAW_KEY_LEN {
            return Self::from_raw_slice(&raw);
        }
        let text = std::str::from_utf8(&raw).map_err(|_| {
            SiltError::DecryptionFailed(format!(
                "key file must contain either {RAW_KEY_LEN} raw bytes or {} hex characters",
                RAW_KEY_LEN * 2
            ))
        })?;
        Self::from_hex(text)
    }

    /// Encodes a [`SiltKey::RawKey`] as a lowercase 64-character hex string wrapped in [`Zeroizing`].
    ///
    /// Returns `None` for [`SiltKey::Passphrase`].
    #[must_use]
    pub fn to_hex(&self) -> Option<Zeroizing<String>> {
        match self {
            Self::RawKey(raw) => {
                let mut s = String::with_capacity(RAW_KEY_LEN * 2);
                for &byte in raw.iter() {
                    use std::fmt::Write;
                    let _ = write!(&mut s, "{byte:02x}");
                }
                Some(Zeroizing::new(s))
            }
            Self::Passphrase(_) => None,
        }
    }

    /// Returns the [`KdfKind`] associated with this key variant.
    #[must_use]
    pub const fn kdf_kind(&self) -> KdfKind {
        match self {
            Self::RawKey(_) => KdfKind::HkdfSha256,
            Self::Passphrase(_) => KdfKind::Argon2id,
        }
    }
}

/// Decoded 64-byte header of an encrypted `.silt` (`SILTENC\0`) envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptedHeader {
    /// Envelope version (`1`).
    pub envelope_version: u16,
    /// AEAD cipher algorithm.
    pub cipher: CipherKind,
    /// Key derivation algorithm.
    pub kdf: KdfKind,
    /// Plaintext byte size per STREAM chunk (`65_536` by default).
    pub chunk_size: u32,
    /// Exact plaintext `.silt` payload byte length.
    pub plaintext_len: u64,
    /// Per-file 128-bit random KDF salt.
    pub salt: [u8; 16],
    /// Per-file 128-bit random `XChaCha20` nonce prefix.
    pub nonce_prefix: [u8; 16],
    /// Argon2id memory parameter in KiB (`0` when `kdf == KdfKind::HkdfSha256`).
    pub argon2_m_kib: u32,
    /// Argon2id time cost iterations (`0` when `kdf == KdfKind::HkdfSha256`).
    pub argon2_t_cost: u16,
    /// Argon2id parallelism lanes (`0` when `kdf == KdfKind::HkdfSha256`).
    pub argon2_p_cost: u16,
}

impl EncryptedHeader {
    /// Encodes the header into its canonical 64-byte Little-Endian wire layout.
    #[must_use]
    pub fn encode(&self) -> [u8; ENCRYPTED_HEADER_SIZE] {
        let mut buf = [0_u8; ENCRYPTED_HEADER_SIZE];
        write_slice(&mut buf, 0, &ENCRYPTED_MAGIC);
        write_slice(&mut buf, 8, &self.envelope_version.to_le_bytes());
        write_slice(&mut buf, 10, &[self.cipher as u8]);
        write_slice(&mut buf, 11, &[self.kdf as u8]);
        write_slice(&mut buf, 12, &self.chunk_size.to_le_bytes());
        write_slice(&mut buf, 16, &self.plaintext_len.to_le_bytes());
        write_slice(&mut buf, 24, &self.salt);
        write_slice(&mut buf, 40, &self.nonce_prefix);
        write_slice(&mut buf, 56, &self.argon2_m_kib.to_le_bytes());
        write_slice(&mut buf, 60, &self.argon2_t_cost.to_le_bytes());
        write_slice(&mut buf, 62, &self.argon2_p_cost.to_le_bytes());
        buf
    }

    /// Decodes and validates a 64-byte encrypted `.silt` envelope header.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] or [`SiltError::UnsupportedVersion`] on malformed headers.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let hdr = bytes.get(0..ENCRYPTED_HEADER_SIZE).ok_or_else(|| {
            SiltError::InvalidFormat(format!(
                "truncated encrypted header: got {} bytes, need {ENCRYPTED_HEADER_SIZE}",
                bytes.len()
            ))
        })?;
        if hdr.get(0..8) != Some(&ENCRYPTED_MAGIC[..]) {
            return Err(SiltError::InvalidFormat(
                "invalid encrypted .silt magic bytes".to_owned(),
            ));
        }
        let envelope_version = read_u16_le(hdr, 8)?;
        if envelope_version != ENCRYPTED_VERSION {
            return Err(SiltError::UnsupportedVersion {
                found: envelope_version,
                expected: ENCRYPTED_VERSION,
            });
        }
        let cipher_raw = hdr
            .get(10)
            .copied()
            .ok_or_else(|| SiltError::InvalidFormat("missing cipher_id".to_owned()))?;
        let kdf_raw = hdr
            .get(11)
            .copied()
            .ok_or_else(|| SiltError::InvalidFormat("missing kdf_id".to_owned()))?;
        let cipher = CipherKind::from_u8(cipher_raw)?;
        let kdf = KdfKind::from_u8(kdf_raw)?;

        let chunk_size = read_u32_le(hdr, 12)?;
        if !(MIN_CHUNK_SIZE..=MAX_CHUNK_SIZE).contains(&chunk_size) {
            return Err(SiltError::InvalidFormat(format!(
                "encrypted chunk_size {chunk_size} out of bounds ({MIN_CHUNK_SIZE}..={MAX_CHUNK_SIZE})"
            )));
        }
        let plaintext_len = read_u64_le(hdr, 16)?;

        let mut salt = [0_u8; 16];
        let salt_slice = hdr
            .get(24..40)
            .ok_or_else(|| SiltError::InvalidFormat("missing KDF salt".to_owned()))?;
        salt.copy_from_slice(salt_slice);

        let mut nonce_prefix = [0_u8; 16];
        let nonce_slice = hdr
            .get(40..56)
            .ok_or_else(|| SiltError::InvalidFormat("missing nonce_prefix".to_owned()))?;
        nonce_prefix.copy_from_slice(nonce_slice);

        let argon2_mem_kib = read_u32_le(hdr, 56)?;
        let argon2_iters = read_u16_le(hdr, 60)?;
        let argon2_lanes = read_u16_le(hdr, 62)?;

        match kdf {
            KdfKind::HkdfSha256 => {
                if argon2_mem_kib != 0 || argon2_iters != 0 || argon2_lanes != 0 {
                    return Err(SiltError::InvalidFormat(
                        "non-zero Argon2 parameters in HKDF-SHA256 header".to_owned(),
                    ));
                }
            }
            KdfKind::Argon2id => {
                if !(MIN_ARGON2_M_KIB..=MAX_ARGON2_M_KIB).contains(&argon2_mem_kib)
                    || !(1..=MAX_ARGON2_T_COST).contains(&argon2_iters)
                    || !(1..=MAX_ARGON2_P_COST).contains(&argon2_lanes)
                {
                    return Err(SiltError::InvalidFormat(format!(
                        "Argon2id parameters out of safe bounds (m={argon2_mem_kib}, t={argon2_iters}, p={argon2_lanes})"
                    )));
                }
            }
        }

        Ok(Self {
            envelope_version,
            cipher,
            kdf,
            chunk_size,
            plaintext_len,
            salt,
            nonce_prefix,
            argon2_m_kib: argon2_mem_kib,
            argon2_t_cost: argon2_iters,
            argon2_p_cost: argon2_lanes,
        })
    }

    /// Computes the exact expected total encrypted file byte length (header + chunks + tags).
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] on arithmetic overflow.
    pub fn expected_ciphertext_len(&self) -> Result<u64> {
        let chunk_count = self.chunk_count()?;
        let tags_bytes = chunk_count
            .checked_mul(AEAD_TAG_SIZE as u64)
            .ok_or_else(|| {
                SiltError::InvalidFormat("encrypted tag byte length overflow".to_owned())
            })?;
        let header_bytes = ENCRYPTED_HEADER_SIZE as u64;
        header_bytes
            .checked_add(self.plaintext_len)
            .and_then(|v| v.checked_add(tags_bytes))
            .ok_or_else(|| SiltError::InvalidFormat("encrypted file size overflow".to_owned()))
    }

    /// Checks that a file with this header is `actual` bytes long.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if it is truncated or has trailing bytes.
    pub fn check_file_len(&self, actual: u64) -> Result<()> {
        let expected = self.expected_ciphertext_len()?;
        if actual != expected {
            return Err(SiltError::InvalidFormat(format!(
                "encrypted .silt size mismatch: got {actual} bytes, expected {expected}"
            )));
        }
        Ok(())
    }

    /// Returns the number of STREAM chunks (`>= 1`, even for 0-byte plaintext).
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if `chunk_size == 0` or chunk count overflows.
    pub fn chunk_count(&self) -> Result<u64> {
        let cs = u64::from(self.chunk_size);
        if cs == 0 {
            return Err(SiltError::InvalidFormat(
                "chunk_size must be > 0".to_owned(),
            ));
        }
        if self.plaintext_len == 0 {
            return Ok(1);
        }
        let count = self.plaintext_len.div_ceil(cs);
        Ok(count)
    }
}

/// Returns `true` if `bytes` begins with the encrypted `.silt` envelope magic (`SILTENC\0`).
#[must_use]
pub fn is_encrypted_silt(bytes: &[u8]) -> bool {
    bytes.get(0..ENCRYPTED_MAGIC.len()) == Some(&ENCRYPTED_MAGIC[..])
}

/// Decodes and validates the unencrypted metadata envelope header without decrypting the payload.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] or [`SiltError::UnsupportedVersion`] on invalid envelopes.
pub fn inspect_encrypted_header(bytes: &[u8]) -> Result<EncryptedHeader> {
    let header = EncryptedHeader::decode(bytes)?;
    header.check_file_len(u64::try_from(bytes.len()).unwrap_or(u64::MAX))?;
    Ok(header)
}

/// Encrypts a plaintext `.silt` v1 byte buffer into a `SILTENC\0` v1 STREAM envelope using
/// `XChaCha20-Poly1305` (64 KiB chunks) and `HKDF-SHA256` (raw key) or `Argon2id` (passphrase).
///
/// # Errors
/// Returns [`SiltError::DecryptionFailed`] or [`SiltError::InvalidFormat`] if CSPRNG, KDF, or
/// encryption fails.
pub fn encrypt_silt_bytes(plaintext: &[u8], key: &SiltKey) -> Result<Vec<u8>> {
    let mut salt = [0_u8; 16];
    let mut nonce_prefix = [0_u8; 16];
    fill_random(&mut salt)?;
    fill_random(&mut nonce_prefix)?;

    let (kdf, argon2_mem_kib, argon2_iters, argon2_lanes) = match key {
        SiltKey::RawKey(_) => (KdfKind::HkdfSha256, 0, 0, 0),
        SiltKey::Passphrase(_) => (
            KdfKind::Argon2id,
            DEFAULT_ARGON2_M_KIB,
            DEFAULT_ARGON2_T_COST,
            DEFAULT_ARGON2_P_COST,
        ),
    };

    let plaintext_len = u64::try_from(plaintext.len())
        .map_err(|_| SiltError::InvalidFormat("plaintext exceeds u64 length".to_owned()))?;
    let header = EncryptedHeader {
        envelope_version: ENCRYPTED_VERSION,
        cipher: CipherKind::XChaCha20Poly1305,
        kdf,
        chunk_size: DEFAULT_CHUNK_SIZE,
        plaintext_len,
        salt,
        nonce_prefix,
        argon2_m_kib: argon2_mem_kib,
        argon2_t_cost: argon2_iters,
        argon2_p_cost: argon2_lanes,
    };

    let header_bytes = header.encode();
    let subkey = derive_payload_key(key, &header)?;
    let cipher = XChaCha20Poly1305::new(subkey.as_ref().into());

    let expected_total = usize::try_from(header.expected_ciphertext_len()?)
        .map_err(|_| SiltError::InvalidFormat("encrypted output exceeds usize".to_owned()))?;
    let mut out = Vec::with_capacity(expected_total);
    out.extend_from_slice(&header_bytes);

    let chunk_size = usize::try_from(header.chunk_size)
        .map_err(|_| SiltError::InvalidFormat("chunk_size exceeds usize".to_owned()))?;

    // Even an empty file has one chunk, whose tag authenticates the header.
    let empty_file = plaintext.is_empty().then_some(plaintext);
    let total_chunks = plaintext.len().div_ceil(chunk_size).max(1);
    for (idx, chunk) in plaintext.chunks(chunk_size).chain(empty_file).enumerate() {
        let is_final = idx.saturating_add(1) == total_chunks;
        let idx_u64 = u64::try_from(idx)
            .map_err(|_| SiltError::InvalidFormat("chunk index exceeds u64".to_owned()))?;
        let nonce_bytes = build_chunk_nonce(&header.nonce_prefix, idx_u64, is_final)?;
        let start = out.len();
        out.extend_from_slice(chunk);
        let tag = cipher
            .encrypt_in_place_detached(
                XNonce::from_slice(&nonce_bytes),
                &header_bytes,
                out.get_mut(start..).unwrap_or_default(),
            )
            .map_err(|_| SiltError::DecryptionFailed("AEAD encryption failed".to_owned()))?;
        out.extend_from_slice(&tag);
    }

    Ok(out)
}

/// Decrypts and authenticates a `SILTENC\0` v1 envelope into a [`Zeroizing`] plaintext buffer.
///
/// Validates exact file length against the header BEFORE allocating plaintext storage so
/// crafted headers cannot trigger OOM allocations.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`], [`SiltError::UnsupportedVersion`], or
/// [`SiltError::DecryptionFailed`] on wrong key, KDF mismatch, tampering, or truncation.
pub fn decrypt_silt_bytes(ciphertext: &[u8], key: &SiltKey) -> Result<Zeroizing<Vec<u8>>> {
    let header = inspect_encrypted_header(ciphertext)?;
    let header_bytes = ciphertext
        .get(0..ENCRYPTED_HEADER_SIZE)
        .ok_or_else(|| SiltError::InvalidFormat("missing encrypted header".to_owned()))?;

    if key.kdf_kind() != header.kdf {
        return Err(SiltError::DecryptionFailed(format!(
            "key type mismatch: file uses {} KDF, provided key uses {}",
            header.kdf.as_str(),
            key.kdf_kind().as_str()
        )));
    }

    let subkey = derive_payload_key(key, &header)?;
    let cipher = XChaCha20Poly1305::new(subkey.as_ref().into());

    let plain_len_usize = usize::try_from(header.plaintext_len)
        .map_err(|_| SiltError::InvalidFormat("plaintext_len exceeds usize".to_owned()))?;
    let chunk_size = usize::try_from(header.chunk_size)
        .map_err(|_| SiltError::InvalidFormat("chunk_size exceeds usize".to_owned()))?;
    let ct_chunk_stride = chunk_size
        .checked_add(AEAD_TAG_SIZE)
        .ok_or_else(|| SiltError::InvalidFormat("chunk stride overflow".to_owned()))?;

    // Every chunk is decrypted where it stays. The capacity covers all of them, so that no
    // reallocation leaves plaintext behind.
    let mut plain = Zeroizing::new(Vec::with_capacity(plain_len_usize));
    let body = ciphertext
        .get(ENCRYPTED_HEADER_SIZE..)
        .ok_or_else(|| SiltError::InvalidFormat("missing encrypted body".to_owned()))?;

    let total_chunks = body.len().div_ceil(ct_chunk_stride);
    for (idx, ct_chunk) in body.chunks(ct_chunk_stride).enumerate() {
        let is_final = idx.saturating_add(1) == total_chunks;
        let idx_u64 = u64::try_from(idx)
            .map_err(|_| SiltError::InvalidFormat("chunk index exceeds u64".to_owned()))?;
        let nonce_bytes = build_chunk_nonce(&header.nonce_prefix, idx_u64, is_final)?;
        let (payload, tag) = ct_chunk
            .split_last_chunk::<AEAD_TAG_SIZE>()
            .ok_or_else(|| SiltError::InvalidFormat("truncated encrypted chunk".to_owned()))?;
        let start = plain.len();
        plain.extend_from_slice(payload);
        cipher
            .decrypt_in_place_detached(
                XNonce::from_slice(&nonce_bytes),
                header_bytes,
                plain.get_mut(start..).unwrap_or_default(),
                tag.into(),
            )
            .map_err(|_| {
                SiltError::DecryptionFailed(
                    "authentication failed (wrong key or tampered .silt file)".to_owned(),
                )
            })?;
    }

    if plain.len() != plain_len_usize {
        return Err(SiltError::DecryptionFailed(
            "decrypted length did not match authenticated header".to_owned(),
        ));
    }

    Ok(plain)
}

fn derive_payload_key(key: &SiltKey, header: &EncryptedHeader) -> Result<Zeroizing<[u8; 32]>> {
    let mut subkey = Zeroizing::new([0_u8; 32]);
    match (key, header.kdf) {
        (SiltKey::RawKey(raw), KdfKind::HkdfSha256) => {
            let hk = Hkdf::<Sha256>::new(Some(&header.salt), raw.as_ref());
            hk.expand(HKDF_INFO, subkey.as_mut()).map_err(|_| {
                SiltError::DecryptionFailed("HKDF-SHA256 key expansion failed".to_owned())
            })?;
            Ok(subkey)
        }
        (SiltKey::Passphrase(pass), KdfKind::Argon2id) => {
            let params = Params::new(
                header.argon2_m_kib,
                u32::from(header.argon2_t_cost),
                u32::from(header.argon2_p_cost),
                Some(RAW_KEY_LEN),
            )
            .map_err(|err| {
                SiltError::DecryptionFailed(format!("invalid Argon2id parameters: {err}"))
            })?;
            // `Argon2::hash_password_into` allocates the same memory, but needs a feature that also
            // pulls in the crates for password hash strings.
            let mut memory = vec![Block::default(); params.block_count()];
            let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
            argon2
                .hash_password_into_with_memory(
                    pass.as_bytes(),
                    &header.salt,
                    subkey.as_mut(),
                    &mut memory,
                )
                .map_err(|err| {
                    SiltError::DecryptionFailed(format!("Argon2id key derivation failed: {err}"))
                })?;
            Ok(subkey)
        }
        _ => Err(SiltError::DecryptionFailed(
            "key kind does not match encrypted header KDF".to_owned(),
        )),
    }
}

fn build_chunk_nonce(prefix: &[u8; 16], chunk_index: u64, is_final: bool) -> Result<[u8; 24]> {
    if chunk_index >= (1_u64 << 56) {
        return Err(SiltError::InvalidFormat(
            "encrypted chunk index exceeds 56-bit STREAM counter limit".to_owned(),
        ));
    }
    let mut nonce = [0_u8; 24];
    write_slice(&mut nonce, 0, prefix);
    let idx_be = chunk_index.to_be_bytes();
    if let Some(low7) = idx_be.get(1..8) {
        write_slice(&mut nonce, 16, low7);
    }
    if let Some(flag) = nonce.get_mut(23) {
        *flag = u8::from(is_final);
    }
    Ok(nonce)
}

fn fill_random(dest: &mut [u8]) -> Result<()> {
    getrandom::fill(dest)
        .map_err(|err| SiltError::DecryptionFailed(format!("OS CSPRNG error: {err}")))
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b.saturating_sub(b'0')),
        b'a'..=b'f' => Some(b.saturating_sub(b'a').saturating_add(10)),
        b'A'..=b'F' => Some(b.saturating_sub(b'A').saturating_add(10)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_key_hkdf_multi_chunk_roundtrip_and_tamper_detection() -> Result<()> {
        let key = SiltKey::generate_random()?;
        let hex = key
            .to_hex()
            .ok_or_else(|| SiltError::DecryptionFailed("expected hex for raw key".to_owned()))?;
        let key_reloaded = SiltKey::from_hex(&hex)?;

        // > 2 full 64 KiB chunks + partial tail
        let plaintext: Vec<u8> = (0..150_000_usize)
            .map(|i| u8::try_from(i % 251).unwrap_or(0))
            .collect();
        let encrypted = encrypt_silt_bytes(&plaintext, &key)?;
        assert!(is_encrypted_silt(&encrypted));

        let hdr = inspect_encrypted_header(&encrypted)?;
        assert_eq!(hdr.cipher, CipherKind::XChaCha20Poly1305);
        assert_eq!(hdr.kdf, KdfKind::HkdfSha256);
        assert_eq!(hdr.plaintext_len, 150_000);

        let decrypted = decrypt_silt_bytes(&encrypted, &key_reloaded)?;
        assert_eq!(decrypted.as_slice(), plaintext.as_slice());

        // Wrong key must fail authentication.
        let wrong_key = SiltKey::generate_random()?;
        assert!(matches!(
            decrypt_silt_bytes(&encrypted, &wrong_key),
            Err(SiltError::DecryptionFailed(_))
        ));

        // Flipping a header byte (salt) must fail AAD authentication.
        let mut tampered_hdr = encrypted.clone();
        if let Some(b) = tampered_hdr.get_mut(25) {
            *b ^= 0x01;
        }
        assert!(matches!(
            decrypt_silt_bytes(&tampered_hdr, &key),
            Err(SiltError::DecryptionFailed(_))
        ));

        // Flipping a ciphertext byte must fail Poly1305 tag authentication.
        let mut tampered_body = encrypted.clone();
        if let Some(b) = tampered_body.get_mut(ENCRYPTED_HEADER_SIZE + 100) {
            *b ^= 0x80;
        }
        assert!(matches!(
            decrypt_silt_bytes(&tampered_body, &key),
            Err(SiltError::DecryptionFailed(_))
        ));

        // Swapping chunk 0 and chunk 1 must fail per-chunk nonce authentication.
        let stride = (DEFAULT_CHUNK_SIZE as usize) + AEAD_TAG_SIZE;
        let mut swapped = encrypted.clone();
        let c0 = encrypted
            .get(ENCRYPTED_HEADER_SIZE..ENCRYPTED_HEADER_SIZE + stride)
            .unwrap_or(&[])
            .to_vec();
        let c1 = encrypted
            .get(ENCRYPTED_HEADER_SIZE + stride..ENCRYPTED_HEADER_SIZE + stride * 2)
            .unwrap_or(&[])
            .to_vec();
        if let Some(dst0) = swapped.get_mut(ENCRYPTED_HEADER_SIZE..ENCRYPTED_HEADER_SIZE + stride) {
            dst0.copy_from_slice(&c1);
        }
        if let Some(dst1) =
            swapped.get_mut(ENCRYPTED_HEADER_SIZE + stride..ENCRYPTED_HEADER_SIZE + stride * 2)
        {
            dst1.copy_from_slice(&c0);
        }
        assert!(matches!(
            decrypt_silt_bytes(&swapped, &key),
            Err(SiltError::DecryptionFailed(_))
        ));

        // Truncated stream must fail immediately.
        let truncated = encrypted
            .get(0..encrypted.len().saturating_sub(5))
            .unwrap_or(&[]);
        assert!(decrypt_silt_bytes(truncated, &key).is_err());

        // Debug redaction check.
        assert!(!format!("{key:?}").contains(hex.as_str()));
        Ok(())
    }

    #[test]
    fn passphrase_argon2id_roundtrip_and_oom_header_rejection() -> Result<()> {
        let pass = SiltKey::from_passphrase("correct-horse-battery-staple-陶器")?;
        let plaintext = b"SILTIDX\0dummy-payload-for-argon2id-test";
        let encrypted = encrypt_silt_bytes(plaintext, &pass)?;

        let hdr = inspect_encrypted_header(&encrypted)?;
        assert_eq!(hdr.kdf, KdfKind::Argon2id);
        assert_eq!(hdr.argon2_m_kib, DEFAULT_ARGON2_M_KIB);

        let decrypted = decrypt_silt_bytes(&encrypted, &pass)?;
        assert_eq!(decrypted.as_slice(), plaintext);

        let wrong = SiltKey::from_passphrase("wrong-passphrase")?;
        assert!(matches!(
            decrypt_silt_bytes(&encrypted, &wrong),
            Err(SiltError::DecryptionFailed(_))
        ));

        // Crafted header claiming huge plaintext_len or huge Argon2 memory must be rejected cleanly.
        let mut bomb = encrypted;
        if let Some(dst) = bomb.get_mut(56..60) {
            dst.copy_from_slice(&u32::MAX.to_le_bytes());
        }
        assert!(matches!(
            inspect_encrypted_header(&bomb),
            Err(SiltError::InvalidFormat(_))
        ));
        Ok(())
    }

    /// The expected keys come from `openssl kdf ... ARGON2ID`. Files that were encrypted before stay
    /// readable only while these do not change.
    #[test]
    fn passphrases_derive_the_same_keys_as_openssl() -> Result<()> {
        let pass = SiltKey::from_passphrase("correct horse battery staple")?;
        let expected_keys = [
            (
                (19_456, 2, 1),
                "818259b6310026a8e0dbac5d2e6927abcfdb07b32258fac4f61b18b80f929085",
            ),
            (
                (4_096, 3, 4),
                "e92577b29f1c561949068c39c1e6fdabd3bf114afe10d9800018204d9787b193",
            ),
        ];
        for ((argon2_m_kib, argon2_t_cost, argon2_p_cost), expected) in expected_keys {
            let header = EncryptedHeader {
                envelope_version: ENCRYPTED_VERSION,
                cipher: CipherKind::XChaCha20Poly1305,
                kdf: KdfKind::Argon2id,
                chunk_size: DEFAULT_CHUNK_SIZE,
                plaintext_len: 0,
                salt: std::array::from_fn(|idx| u8::try_from(idx).unwrap_or(0)),
                nonce_prefix: [0; 16],
                argon2_m_kib,
                argon2_t_cost,
                argon2_p_cost,
            };
            let key = derive_payload_key(&pass, &header)?;
            assert!(matches!(SiltKey::from_hex(expected)?, SiltKey::RawKey(raw) if raw == key));
        }
        Ok(())
    }

    #[test]
    fn from_hex_accepts_utf8_bom_and_crlf() -> Result<()> {
        let key = SiltKey::generate_random()?;
        let hex = key
            .to_hex()
            .ok_or_else(|| SiltError::DecryptionFailed("missing hex".to_owned()))?;
        let with_bom = format!("\u{feff}{}\r\n", hex.as_str());
        let parsed = SiltKey::from_hex(&with_bom)?;
        assert_eq!(parsed.to_hex().as_deref(), Some(&*hex));
        Ok(())
    }
}
