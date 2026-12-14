// The wire format is made of fixed-width integers, so the conversions below
// wrap and truncate on purpose after the ranges were checked.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::fmt;

use aes::{Aes128, Aes192, Aes256};
use bytes::{Bytes, BytesMut};
use cipher::{Block, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit, KeyIvInit, StreamCipher};
use hmac::{Hmac, Mac};
use rand::RngExt;
use serde::Deserialize;
use sha1::Sha1;

use crate::srt::config::validate_passphrase;
use crate::srt::errors::SrtError;
use crate::srt::packet::{
    DataEncryption, DataPacket, KeyingMaterialMessage, KmKeyFlags, SeqNumber,
};

type Aes128Ctr = ctr::Ctr64BE<Aes128>;
type Aes192Ctr = ctr::Ctr64BE<Aes192>;
type Aes256Ctr = ctr::Ctr64BE<Aes256>;
type HmacSha1 = Hmac<Sha1>;

pub const PBKDF2_ITERATIONS: u32 = 2048;
pub const RFC3394_DEFAULT_IV: [u8; 8] = [0xA6; 8];

#[derive(Copy, Clone, Debug, PartialEq, Eq, Default, Deserialize)]
#[serde(try_from = "u16")]
pub enum KeySize {
    #[default]
    Aes128 = 16,
    Aes192 = 24,
    Aes256 = 32,
}

impl KeySize {
    #[inline]
    pub const fn as_usize(self) -> usize {
        self as usize
    }

    pub fn from_bytes(len: usize) -> Result<Self, SrtError> {
        match len {
            16 => Ok(Self::Aes128),
            24 => Ok(Self::Aes192),
            32 => Ok(Self::Aes256),
            other => Err(SrtError::InvalidKeyLength(other)),
        }
    }
}

impl TryFrom<u16> for KeySize {
    type Error = SrtError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::from_bytes(usize::from(value))
    }
}

#[derive(Clone, PartialEq, Eq)]
enum SekKey {
    Aes128([u8; 16]),
    Aes192([u8; 24]),
    Aes256([u8; 32]),
}

impl fmt::Debug for SekKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Aes128(_) => f.write_str("SekKey::Aes128([REDACTED])"),
            Self::Aes192(_) => f.write_str("SekKey::Aes192([REDACTED])"),
            Self::Aes256(_) => f.write_str("SekKey::Aes256([REDACTED])"),
        }
    }
}

impl SekKey {
    fn new_random(size: KeySize) -> Self {
        let mut rng = rand::rng();
        match size {
            KeySize::Aes128 => {
                let mut k = [0u8; 16];
                rng.fill(&mut k);
                Self::Aes128(k)
            }
            KeySize::Aes192 => {
                let mut k = [0u8; 24];
                rng.fill(&mut k);
                Self::Aes192(k)
            }
            KeySize::Aes256 => {
                let mut k = [0u8; 32];
                rng.fill(&mut k);
                Self::Aes256(k)
            }
        }
    }

    fn from_slice(bytes: &[u8]) -> Result<Self, SrtError> {
        match bytes.len() {
            16 => Ok(Self::Aes128(
                bytes.try_into().expect("the length selects the key size"),
            )),
            24 => Ok(Self::Aes192(
                bytes.try_into().expect("the length selects the key size"),
            )),
            32 => Ok(Self::Aes256(
                bytes.try_into().expect("the length selects the key size"),
            )),
            other => Err(SrtError::InvalidKeyLength(other)),
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Aes128(k) => k,
            Self::Aes192(k) => k,
            Self::Aes256(k) => k,
        }
    }

    fn apply_ctr(&self, iv: &[u8; 16], data: &mut [u8]) {
        match self {
            Self::Aes128(k) => Aes128Ctr::new(k.into(), iv.into()).apply_keystream(data),
            Self::Aes192(k) => Aes192Ctr::new(k.into(), iv.into()).apply_keystream(data),
            Self::Aes256(k) => Aes256Ctr::new(k.into(), iv.into()).apply_keystream(data),
        }
    }
}

/// Pure Safe Rust RFC 2898 PBKDF2-HMAC-SHA1 implementation.
pub fn pbkdf2_hmac_sha1(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    assert!(iterations >= 1, "PBKDF2 iterations must be >= 1");
    for (idx, chunk) in out.chunks_mut(20).enumerate() {
        let block_index = (idx as u32) + 1;
        let mut mac = HmacSha1::new_from_slice(password).expect("HMAC accepts arbitrary key size");
        mac.update(salt);
        mac.update(&block_index.to_be_bytes());
        let mut u: [u8; 20] = mac.finalize().into_bytes().into();
        let mut t = u;

        for _ in 1..iterations {
            let mut round_mac =
                HmacSha1::new_from_slice(password).expect("HMAC accepts arbitrary key size");
            round_mac.update(&u);
            u = round_mac.finalize().into_bytes().into();
            for (tb, ub) in t.iter_mut().zip(u.iter()) {
                *tb ^= *ub;
            }
        }
        chunk.copy_from_slice(&t[..chunk.len()]);
    }
}

/// Derives the SRT Key Encrypting Key (KEK) from `passphrase` and the **least-significant 64 bits**
/// (`salt[8..16]`) of the 128-bit KM salt using 2048 rounds of PBKDF2-HMAC-SHA1.
fn derive_kek(passphrase: &str, salt: &[u8; 16], key_size: KeySize) -> SekKey {
    let lsb64_salt = &salt[8..16];
    let mut buf = [0u8; 32];
    let len = key_size.as_usize();
    pbkdf2_hmac_sha1(
        passphrase.as_bytes(),
        lsb64_salt,
        PBKDF2_ITERATIONS,
        &mut buf[..len],
    );
    SekKey::from_slice(&buf[..len]).expect("valid key size")
}

/// RFC 3394 AES Key Wrap using the standard `0xA6A6A6A6A6A6A6A6` integrity IV.
pub fn aes_key_wrap(kek: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, SrtError> {
    if plaintext.len() < 16 || !plaintext.len().is_multiple_of(8) {
        return Err(SrtError::InvalidKeyLength(plaintext.len()));
    }
    match kek.len() {
        16 => Ok(aes_wrap_inner(
            &Aes128::new_from_slice(kek).expect("the key length was checked"),
            plaintext,
        )),
        24 => Ok(aes_wrap_inner(
            &Aes192::new_from_slice(kek).expect("the key length was checked"),
            plaintext,
        )),
        32 => Ok(aes_wrap_inner(
            &Aes256::new_from_slice(kek).expect("the key length was checked"),
            plaintext,
        )),
        other => Err(SrtError::InvalidKeyLength(other)),
    }
}

/// RFC 3394 AES Key Unwrap verifying the `0xA6A6A6A6A6A6A6A6` integrity IV.
/// Returns `Err(SrtError::BadSecret)` if the integrity check fails.
pub fn aes_key_unwrap(kek: &[u8], wrapped: &[u8]) -> Result<Vec<u8>, SrtError> {
    if wrapped.len() < 24 || !wrapped.len().is_multiple_of(8) {
        return Err(SrtError::InvalidKeyLength(wrapped.len()));
    }
    match kek.len() {
        16 => aes_unwrap_inner(
            &Aes128::new_from_slice(kek).expect("the key length was checked"),
            wrapped,
        ),
        24 => aes_unwrap_inner(
            &Aes192::new_from_slice(kek).expect("the key length was checked"),
            wrapped,
        ),
        32 => aes_unwrap_inner(
            &Aes256::new_from_slice(kek).expect("the key length was checked"),
            wrapped,
        ),
        other => Err(SrtError::InvalidKeyLength(other)),
    }
}

fn aes_wrap_inner<C>(cipher: &C, plaintext: &[u8]) -> Vec<u8>
where
    C: BlockCipherEncrypt,
    Block<C>: AsMut<[u8]> + AsRef<[u8]> + Default,
{
    let n = plaintext.len() / 8;
    let mut a = u64::from_be_bytes(RFC3394_DEFAULT_IV);
    let mut out = vec![0u8; plaintext.len() + 8];
    out[8..].copy_from_slice(plaintext);

    let mut block = Block::<C>::default();
    let mut t: u64 = 1;
    for _ in 0..6 {
        for i in 0..n {
            let r_offset = 8 + i * 8;
            let buf = block.as_mut();
            buf[..8].copy_from_slice(&a.to_be_bytes());
            buf[8..16].copy_from_slice(&out[r_offset..r_offset + 8]);
            cipher.encrypt_block(&mut block);

            let enc = block.as_ref();
            a = u64::from_be_bytes(enc[..8].try_into().expect("the first half of an AES block"))
                ^ t;
            out[r_offset..r_offset + 8].copy_from_slice(&enc[8..16]);
            t += 1;
        }
    }
    out[..8].copy_from_slice(&a.to_be_bytes());
    out
}

fn aes_unwrap_inner<C>(cipher: &C, wrapped: &[u8]) -> Result<Vec<u8>, SrtError>
where
    C: BlockCipherDecrypt,
    Block<C>: AsMut<[u8]> + AsRef<[u8]> + Default,
{
    let out_len = wrapped.len() - 8;
    let n = out_len / 8;
    let mut a = u64::from_be_bytes(
        wrapped[..8]
            .try_into()
            .expect("the first half of an AES block"),
    );
    let mut out = wrapped[8..].to_vec();

    let mut block = Block::<C>::default();
    let mut t = (6 * n) as u64;
    for _ in 0..6 {
        for i in (0..n).rev() {
            let r_offset = i * 8;
            let buf = block.as_mut();
            buf[..8].copy_from_slice(&(a ^ t).to_be_bytes());
            buf[8..16].copy_from_slice(&out[r_offset..r_offset + 8]);
            cipher.decrypt_block(&mut block);

            let dec = block.as_ref();
            a = u64::from_be_bytes(dec[..8].try_into().expect("the first half of an AES block"));
            out[r_offset..r_offset + 8].copy_from_slice(&dec[8..16]);
            t -= 1;
        }
    }

    let a_bytes = a.to_be_bytes();
    let mut diff = 0u8;
    for (x, y) in a_bytes.iter().zip(RFC3394_DEFAULT_IV.iter()) {
        diff |= x ^ y;
    }
    if diff != 0 {
        return Err(SrtError::BadSecret);
    }
    Ok(out)
}

/// Constructs the 128-bit HaiCrypt AES-CTR IV for a given SRT Data Packet sequence number:
/// `IV[0..14] = salt[0..14]`, `IV[10..14] ^= BE32(seq_number)`, `IV[14..16] = 0x0000`.
#[inline]
pub fn build_ctr_iv(salt: &[u8; 16], seq_number: SeqNumber) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[..14].copy_from_slice(&salt[..14]);
    let seq_be = seq_number.as_raw().to_be_bytes();
    for i in 0..4 {
        iv[10 + i] ^= seq_be[i];
    }
    iv
}

/// Active SRT session encryption/decryption context (AES-128/192/256-CTR).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SrtCryptoContext {
    key_size: KeySize,
    salt: [u8; 16],
    even_key: Option<SekKey>,
    odd_key: Option<SekKey>,
    active_tx_slot: DataEncryption,
}

impl SrtCryptoContext {
    /// Initiator (Caller): generates a fresh 16-byte salt and random Even SEK, wrapping them
    /// into a `KMREQ` `KeyingMaterialMessage` using the shared `passphrase`.
    pub fn new_initiator(
        passphrase: &str,
        key_size: KeySize,
    ) -> Result<(Self, KeyingMaterialMessage), SrtError> {
        validate_passphrase(passphrase)?;
        let mut salt = [0u8; 16];
        rand::rng().fill(&mut salt);
        let even_sek = SekKey::new_random(key_size);
        let kek = derive_kek(passphrase, &salt, key_size);
        let wrapped_keys = aes_key_wrap(kek.as_slice(), even_sek.as_slice())?;

        let km = KeyingMaterialMessage {
            key_flags: KmKeyFlags::EVEN,
            keki: 0,
            cipher: KeyingMaterialMessage::CIPHER_AES_CTR,
            auth: KeyingMaterialMessage::AUTH_NONE,
            key_size,
            salt,
            wrapped_keys,
        };

        let ctx = Self {
            key_size,
            salt,
            even_key: Some(even_sek),
            odd_key: None,
            active_tx_slot: DataEncryption::Even,
        };
        Ok((ctx, km))
    }

    /// Responder (Listener) or post-handshake KM refresh: unwraps incoming `KMREQ` using
    /// `passphrase`, returning the initialized `SrtCryptoContext` and echoed `KMRSP` message.
    pub fn from_km_req(
        passphrase: &str,
        expected_key_size: Option<KeySize>,
        km: &KeyingMaterialMessage,
    ) -> Result<(Self, KeyingMaterialMessage), SrtError> {
        validate_passphrase(passphrase)?;
        if km.cipher != KeyingMaterialMessage::CIPHER_AES_CTR
            || km.auth != KeyingMaterialMessage::AUTH_NONE
        {
            return Err(SrtError::BadSecret);
        }
        if let Some(expected) = expected_key_size
            && km.key_size != expected
        {
            return Err(SrtError::BadSecret);
        }

        let key_len = km.key_size.as_usize();
        let key_count = km.key_flags.bits().count_ones() as usize;
        if key_count == 0 || km.wrapped_keys.len() != key_count * key_len + 8 {
            return Err(SrtError::MalformedPacket(
                "KMmsg wrapped key length mismatch",
            ));
        }

        let kek = derive_kek(passphrase, &km.salt, km.key_size);
        let unwrapped = aes_key_unwrap(kek.as_slice(), &km.wrapped_keys)?;

        let mut offset = 0;
        let even_key = if km.key_flags.contains(KmKeyFlags::EVEN) {
            let k = SekKey::from_slice(&unwrapped[offset..offset + key_len])?;
            offset += key_len;
            Some(k)
        } else {
            None
        };
        let odd_key = if km.key_flags.contains(KmKeyFlags::ODD) {
            let k = SekKey::from_slice(&unwrapped[offset..offset + key_len])?;
            Some(k)
        } else {
            None
        };

        let active_tx_slot = if even_key.is_some() {
            DataEncryption::Even
        } else {
            DataEncryption::Odd
        };

        let ctx = Self {
            key_size: km.key_size,
            salt: km.salt,
            even_key,
            odd_key,
            active_tx_slot,
        };
        Ok((ctx, km.clone()))
    }

    /// Updates RX/TX keys from a mid-stream `KMREQ` rotation packet (`UMSG_EXT` cmd=3).
    pub fn apply_km_refresh(
        &mut self,
        passphrase: &str,
        km: &KeyingMaterialMessage,
    ) -> Result<KeyingMaterialMessage, SrtError> {
        let updated = Self::from_km_req(passphrase, Some(self.key_size), km)?.0;
        self.salt = updated.salt;
        if let Some(even) = updated.even_key {
            self.even_key = Some(even);
        }
        if let Some(odd) = updated.odd_key {
            self.odd_key = Some(odd);
        }
        Ok(km.clone())
    }

    #[inline]
    pub const fn key_size(&self) -> KeySize {
        self.key_size
    }

    #[inline]
    pub const fn salt(&self) -> &[u8; 16] {
        &self.salt
    }

    #[inline]
    pub const fn active_tx_slot(&self) -> DataEncryption {
        self.active_tx_slot
    }

    pub fn encrypt_in_place(
        &self,
        seq_number: SeqNumber,
        payload: &mut [u8],
    ) -> Result<DataEncryption, SrtError> {
        let sek = self.get_slot(self.active_tx_slot)?;
        let iv = build_ctr_iv(&self.salt, seq_number);
        sek.apply_ctr(&iv, payload);
        Ok(self.active_tx_slot)
    }

    pub fn encrypt_payload(
        &self,
        seq_number: SeqNumber,
        payload: &[u8],
    ) -> Result<(DataEncryption, Bytes), SrtError> {
        let mut buf = BytesMut::from(payload);
        let slot = self.encrypt_in_place(seq_number, &mut buf)?;
        Ok((slot, buf.freeze()))
    }

    pub fn decrypt_in_place(
        &self,
        slot: DataEncryption,
        seq_number: SeqNumber,
        payload: &mut [u8],
    ) -> Result<(), SrtError> {
        if slot == DataEncryption::None {
            return Err(SrtError::UnexpectedUnencryptedPacket);
        }
        let sek = self.get_slot(slot)?;
        let iv = build_ctr_iv(&self.salt, seq_number);
        sek.apply_ctr(&iv, payload);
        Ok(())
    }

    pub fn decrypt_payload(
        &self,
        slot: DataEncryption,
        seq_number: SeqNumber,
        payload: &[u8],
    ) -> Result<Bytes, SrtError> {
        let mut buf = BytesMut::from(payload);
        self.decrypt_in_place(slot, seq_number, &mut buf)?;
        Ok(buf.freeze())
    }

    /// Encrypts `pkt.payload` in place (replacing `Bytes`) while leaving the 16-byte SRT header cleartext.
    pub fn encrypt_packet(&self, pkt: &mut DataPacket) -> Result<(), SrtError> {
        let (slot, encrypted) = self.encrypt_payload(pkt.seq_number, &pkt.payload)?;
        pkt.encryption = slot;
        pkt.payload = encrypted;
        Ok(())
    }

    /// Decrypts `pkt.payload` and clears `pkt.encryption` to `DataEncryption::None`.
    pub fn decrypt_packet(&self, pkt: &mut DataPacket) -> Result<(), SrtError> {
        let decrypted = self.decrypt_payload(pkt.encryption, pkt.seq_number, &pkt.payload)?;
        pkt.encryption = DataEncryption::None;
        pkt.payload = decrypted;
        Ok(())
    }

    fn get_slot(&self, slot: DataEncryption) -> Result<&SekKey, SrtError> {
        match slot {
            DataEncryption::Even => self
                .even_key
                .as_ref()
                .ok_or(SrtError::MissingEncryptionKey(slot)),
            DataEncryption::Odd => self
                .odd_key
                .as_ref()
                .ok_or(SrtError::MissingEncryptionKey(slot)),
            DataEncryption::None => Err(SrtError::UnexpectedUnencryptedPacket),
        }
    }
}
