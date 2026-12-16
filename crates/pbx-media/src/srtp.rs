use std::time::Instant;

use base64::Engine;
use str0m_proto::crypto::dtls::{DtlsInstance, DtlsOutput, KeyingMaterial, SrtpProfile};
use str0m_proto::crypto::{
    AeadAes128Gcm, AeadAes128GcmCipher, AeadAes256GcmCipher, Aes128CmSha1_80,
    Aes128CmSha1_80Cipher, CryptoProvider, DtlsVersion, Sha1HmacProvider, SrtpProvider,
};

const LABEL_RTP_AES: u8 = 0;
const LABEL_RTP_AUTHENTICATION_KEY: u8 = 1;
const LABEL_RTP_SALT: u8 = 2;
const LABEL_RTCP_AES: u8 = 3;
const LABEL_RTCP_AUTHENTICATION_KEY: u8 = 4;
const LABEL_RTCP_SALT: u8 = 5;
const LABEL_AEAD_RTP_AES: u8 = 0;
const LABEL_AEAD_RTP_SALT: u8 = 2;
const LABEL_AEAD_RTCP_AES: u8 = 3;
const LABEL_AEAD_RTCP_SALT: u8 = 5;

const CM_KEY_LEN: usize = Aes128CmSha1_80::KEY_LEN;
const CM_SALT_LEN: usize = Aes128CmSha1_80::SALT_LEN;
const HMAC_KEY_LEN: usize = Aes128CmSha1_80::HMAC_KEY_LEN;
const AEAD_SALT_LEN: usize = AeadAes128Gcm::SALT_LEN;
const AEAD_TAG_LEN: usize = AeadAes128Gcm::TAG_LEN;
const CTR_PADDING: usize = 15;

#[derive(Debug, thiserror::Error)]
pub enum SrtpError {
    #[error("invalid SRTP parameter: {0}")]
    Invalid(String),
    #[error("SRTP authentication failed")]
    Authentication,
    #[error("SRTP replay detected")]
    Replay,
    #[error("SRTP crypto error: {0}")]
    Crypto(String),
    #[error("invalid RTP/RTCP packet")]
    InvalidPacket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrtpCryptoSuite {
    AesCm128HmacSha1_80,
    AesCm128HmacSha1_32,
}

impl SrtpCryptoSuite {
    pub fn sdp_name(self) -> &'static str {
        match self {
            Self::AesCm128HmacSha1_80 => "AES_CM_128_HMAC_SHA1_80",
            Self::AesCm128HmacSha1_32 => "AES_CM_128_HMAC_SHA1_32",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("AES_CM_128_HMAC_SHA1_80") {
            Some(Self::AesCm128HmacSha1_80)
        } else if name.eq_ignore_ascii_case("AES_CM_128_HMAC_SHA1_32") {
            Some(Self::AesCm128HmacSha1_32)
        } else {
            None
        }
    }

    pub fn key_len(self) -> usize {
        CM_KEY_LEN
    }

    pub fn salt_len(self) -> usize {
        CM_SALT_LEN
    }

    pub fn tag_len(self) -> usize {
        match self {
            Self::AesCm128HmacSha1_80 => 10,
            Self::AesCm128HmacSha1_32 => 4,
        }
    }

    pub fn key_material_len(self) -> usize {
        self.key_len() + self.salt_len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CryptoAttribute {
    pub tag: u32,
    pub suite: SrtpCryptoSuite,
    pub key: Vec<u8>,
}

impl CryptoAttribute {
    pub fn random(tag: u32, suite: SrtpCryptoSuite) -> Result<Self, SrtpError> {
        let mut key = vec![0u8; suite.key_material_len()];
        getrandom::getrandom(&mut key)
            .map_err(|error| SrtpError::Crypto(format!("getrandom failed: {error}")))?;
        Ok(Self { tag, suite, key })
    }

    pub fn parse_line(line: &str) -> Option<Self> {
        let line = line.trim();
        let lower = line.to_ascii_lowercase();
        if !lower.starts_with("a=crypto:") {
            return None;
        }
        let rest = line["a=crypto:".len()..].trim();
        let mut parts = rest.split_whitespace();
        let tag = parts.next()?.parse::<u32>().ok()?;
        let suite = SrtpCryptoSuite::parse(parts.next()?)?;
        let inline = parts.find_map(|part| part.strip_prefix("inline:"))?;
        let encoded = inline.split('|').next()?;
        let key = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(encoded))
            .ok()?;
        if key.len() != suite.key_material_len() {
            return None;
        }
        Some(Self { tag, suite, key })
    }

    pub fn to_line(&self) -> String {
        format!(
            "a=crypto:{} {} inline:{}",
            self.tag,
            self.suite.sdp_name(),
            base64::engine::general_purpose::STANDARD.encode(&self.key)
        )
    }

    pub fn master_key(&self) -> Option<(&[u8], &[u8])> {
        let key_len = self.suite.key_len();
        let salt_len = self.suite.salt_len();
        if self.key.len() != key_len + salt_len {
            return None;
        }
        Some((&self.key[..key_len], &self.key[key_len..]))
    }
}

pub fn find_crypto_in_sdp(sdp: &str) -> Option<CryptoAttribute> {
    sdp.lines().find_map(CryptoAttribute::parse_line)
}

pub fn replace_crypto_in_sdp(sdp: &str, attr: &CryptoAttribute) -> Option<String> {
    let mut lines = sdp
        .lines()
        .map(|line| line.trim_end_matches('\r').to_string())
        .collect::<Vec<_>>();
    if let Some(index) = lines
        .iter()
        .position(|line| line.trim().to_ascii_lowercase().starts_with("a=crypto:"))
    {
        lines[index] = attr.to_line();
        return Some(lines.join("\r\n"));
    }
    let index = lines
        .iter()
        .position(|line| line.trim().starts_with("m=audio "))?;
    lines.insert(index + 1, attr.to_line());
    Some(lines.join("\r\n"))
}

fn derive_bytes(
    provider: &dyn SrtpProvider,
    master: &[u8],
    salt: &[u8],
    label: u8,
    out: &mut [u8],
) -> Result<(), SrtpError> {
    if master.len() != 16 && master.len() != 32 {
        return Err(SrtpError::Invalid("unexpected master key length".into()));
    }
    if salt.len() > 14 {
        return Err(SrtpError::Invalid("unexpected master salt length".into()));
    }
    let mut input = [0u8; 16];
    input[..salt.len()].copy_from_slice(salt);
    input[7] ^= label;
    let mut round: u16 = 0;
    let mut written = 0usize;
    while written < out.len() {
        input[14..16].copy_from_slice(&round.to_be_bytes());
        let mut block = [0u8; 32];
        if master.len() == 16 {
            provider.srtp_aes_128_ecb_round(master, &input, &mut block);
        } else {
            provider.srtp_aes_256_ecb_round(master, &input, &mut block);
        }
        let take = (out.len() - written).min(16);
        out[written..written + take].copy_from_slice(&block[..take]);
        written += take;
        round = round.wrapping_add(1);
    }
    Ok(())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

fn rtp_header_len(packet: &[u8]) -> Option<usize> {
    if packet.len() < 12 || (packet[0] >> 6) != 2 {
        return None;
    }
    let csrc_count = usize::from(packet[0] & 0x0f);
    let mut len = 12 + csrc_count * 4;
    if packet[0] & 0x10 != 0 {
        if len + 4 > packet.len() {
            return None;
        }
        let words = usize::from(u16::from_be_bytes([packet[len + 2], packet[len + 3]]));
        len += 4 + words * 4;
    }
    (len <= packet.len()).then_some(len)
}

#[derive(Clone)]
struct CmSides {
    rtp_key: [u8; CM_KEY_LEN],
    rtp_hmac: [u8; HMAC_KEY_LEN],
    rtp_salt: [u8; CM_SALT_LEN],
    rtcp_key: [u8; CM_KEY_LEN],
    rtcp_hmac: [u8; HMAC_KEY_LEN],
    rtcp_salt: [u8; CM_SALT_LEN],
}

impl CmSides {
    fn derive(provider: &dyn SrtpProvider, master: &[u8], salt: &[u8]) -> Result<Self, SrtpError> {
        if master.len() != CM_KEY_LEN || salt.len() != CM_SALT_LEN {
            return Err(SrtpError::Invalid(
                "unexpected master key/salt length".into(),
            ));
        }
        let mut sides = Self {
            rtp_key: [0; CM_KEY_LEN],
            rtp_hmac: [0; HMAC_KEY_LEN],
            rtp_salt: [0; CM_SALT_LEN],
            rtcp_key: [0; CM_KEY_LEN],
            rtcp_hmac: [0; HMAC_KEY_LEN],
            rtcp_salt: [0; CM_SALT_LEN],
        };
        derive_bytes(provider, master, salt, LABEL_RTP_AES, &mut sides.rtp_key)?;
        derive_bytes(
            provider,
            master,
            salt,
            LABEL_RTP_AUTHENTICATION_KEY,
            &mut sides.rtp_hmac,
        )?;
        derive_bytes(provider, master, salt, LABEL_RTP_SALT, &mut sides.rtp_salt)?;
        derive_bytes(provider, master, salt, LABEL_RTCP_AES, &mut sides.rtcp_key)?;
        derive_bytes(
            provider,
            master,
            salt,
            LABEL_RTCP_AUTHENTICATION_KEY,
            &mut sides.rtcp_hmac,
        )?;
        derive_bytes(
            provider,
            master,
            salt,
            LABEL_RTCP_SALT,
            &mut sides.rtcp_salt,
        )?;
        Ok(sides)
    }
}

struct AeadSides {
    key_len: usize,
    rtp_key: Vec<u8>,
    rtp_salt: [u8; AEAD_SALT_LEN],
    rtcp_key: Vec<u8>,
    rtcp_salt: [u8; AEAD_SALT_LEN],
}

impl AeadSides {
    fn derive(provider: &dyn SrtpProvider, master: &[u8], salt: &[u8]) -> Result<Self, SrtpError> {
        if salt.len() != AEAD_SALT_LEN {
            return Err(SrtpError::Invalid("unexpected AEAD salt length".into()));
        }
        let key_len = master.len();
        let mut rtp_key = vec![0u8; key_len];
        let mut rtp_salt = [0u8; AEAD_SALT_LEN];
        let mut rtcp_key = vec![0u8; key_len];
        let mut rtcp_salt = [0u8; AEAD_SALT_LEN];
        derive_bytes(provider, master, salt, LABEL_AEAD_RTP_AES, &mut rtp_key)?;
        derive_bytes(provider, master, salt, LABEL_AEAD_RTP_SALT, &mut rtp_salt)?;
        derive_bytes(provider, master, salt, LABEL_AEAD_RTCP_AES, &mut rtcp_key)?;
        derive_bytes(provider, master, salt, LABEL_AEAD_RTCP_SALT, &mut rtcp_salt)?;
        Ok(Self {
            key_len,
            rtp_key,
            rtp_salt,
            rtcp_key,
            rtcp_salt,
        })
    }
}

enum AeadEncrypt {
    Aes128(Box<dyn AeadAes128GcmCipher>),
    Aes256(Box<dyn AeadAes256GcmCipher>),
}

impl AeadEncrypt {
    fn encrypt(
        &mut self,
        iv: &[u8; 12],
        aad: &[u8],
        input: &[u8],
        output: &mut [u8],
    ) -> Result<(), SrtpError> {
        match self {
            Self::Aes128(cipher) => cipher.encrypt(iv, aad, input, output),
            Self::Aes256(cipher) => cipher.encrypt(iv, aad, input, output),
        }
        .map_err(|error| SrtpError::Crypto(error.to_string()))
    }
}

enum AeadDecrypt {
    Aes128(Box<dyn AeadAes128GcmCipher>),
    Aes256(Box<dyn AeadAes256GcmCipher>),
}

impl AeadDecrypt {
    fn decrypt(
        &mut self,
        iv: &[u8; 12],
        aads: &[&[u8]],
        input: &[u8],
        output: &mut [u8],
    ) -> Result<usize, SrtpError> {
        match self {
            Self::Aes128(cipher) => cipher.decrypt(iv, aads, input, output),
            Self::Aes256(cipher) => cipher.decrypt(iv, aads, input, output),
        }
        .map_err(|_| SrtpError::Authentication)
    }
}

struct CmContext {
    rtp_tx_hmac: [u8; HMAC_KEY_LEN],
    rtp_tx_salt: [u8; CM_SALT_LEN],
    rtp_tx_enc: Box<dyn Aes128CmSha1_80Cipher>,
    rtp_rx_hmac: [u8; HMAC_KEY_LEN],
    rtp_rx_salt: [u8; CM_SALT_LEN],
    rtp_rx_dec: Box<dyn Aes128CmSha1_80Cipher>,
    rtcp_tx_hmac: [u8; HMAC_KEY_LEN],
    rtcp_tx_salt: [u8; CM_SALT_LEN],
    rtcp_tx_enc: Box<dyn Aes128CmSha1_80Cipher>,
    rtcp_rx_hmac: [u8; HMAC_KEY_LEN],
    rtcp_rx_salt: [u8; CM_SALT_LEN],
    rtcp_rx_dec: Box<dyn Aes128CmSha1_80Cipher>,
    sha1_hmac_provider: &'static dyn Sha1HmacProvider,
    tag_len: usize,
    tx_roc: u32,
    tx_last_seq: Option<u16>,
    rx_high_index: Option<u64>,
    rx_bitmap: u64,
    srtcp_index: u32,
}

impl CmContext {
    fn from_sides(
        provider: &CryptoProvider,
        tx: CmSides,
        rx: CmSides,
        tag_len: usize,
    ) -> Result<Self, SrtpError> {
        let factory = provider.srtp_provider.aes_128_cm_sha1_80();
        Ok(Self {
            rtp_tx_hmac: tx.rtp_hmac,
            rtp_tx_salt: tx.rtp_salt,
            rtp_tx_enc: factory.create_cipher(tx.rtp_key, true),
            rtp_rx_hmac: rx.rtp_hmac,
            rtp_rx_salt: rx.rtp_salt,
            rtp_rx_dec: factory.create_cipher(rx.rtp_key, false),
            rtcp_tx_hmac: tx.rtcp_hmac,
            rtcp_tx_salt: tx.rtcp_salt,
            rtcp_tx_enc: factory.create_cipher(tx.rtcp_key, true),
            rtcp_rx_hmac: rx.rtcp_hmac,
            rtcp_rx_salt: rx.rtcp_salt,
            rtcp_rx_dec: factory.create_cipher(rx.rtcp_key, false),
            sha1_hmac_provider: provider.sha1_hmac_provider,
            tag_len,
            tx_roc: 0,
            tx_last_seq: None,
            rx_high_index: None,
            rx_bitmap: 0,
            srtcp_index: 0,
        })
    }

    fn protect_rtp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        let header_len = rtp_header_len(packet).ok_or(SrtpError::InvalidPacket)?;
        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
        let roc = next_tx_roc(self.tx_roc, self.tx_last_seq, seq);
        let index = (u64::from(roc) << 16) | u64::from(seq);
        let iv = Aes128CmSha1_80::rtp_iv(self.rtp_tx_salt, ssrc, index);
        let input = &packet[header_len..];
        let mut encrypted = vec![0u8; input.len() + CTR_PADDING];
        self.rtp_tx_enc
            .encrypt(&iv, input, &mut encrypted)
            .map_err(|error| SrtpError::Crypto(error.to_string()))?;
        encrypted.truncate(input.len());

        let mut output = Vec::with_capacity(packet.len() + self.tag_len);
        output.extend_from_slice(&packet[..header_len]);
        output.extend_from_slice(&encrypted);
        let tag = self
            .sha1_hmac_provider
            .sha1_hmac(&self.rtp_tx_hmac, &[&output, &roc.to_be_bytes()]);
        output.extend_from_slice(&tag[..self.tag_len]);
        self.tx_roc = roc;
        self.tx_last_seq = Some(seq);
        Ok(output)
    }

    fn unprotect_rtp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        let header_len = rtp_header_len(packet).ok_or(SrtpError::InvalidPacket)?;
        if packet.len() < header_len + self.tag_len {
            return Err(SrtpError::InvalidPacket);
        }
        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
        let roc = estimate_rx_roc(self.rx_high_index, seq);
        let index = (u64::from(roc) << 16) | u64::from(seq);
        check_replay(self.rx_high_index, self.rx_bitmap, index)?;

        let hmac_start = packet.len() - self.tag_len;
        let tag = self.sha1_hmac_provider.sha1_hmac(
            &self.rtp_rx_hmac,
            &[&packet[..hmac_start], &roc.to_be_bytes()],
        );
        if !constant_time_eq(&tag[..self.tag_len], &packet[hmac_start..]) {
            return Err(SrtpError::Authentication);
        }

        let iv = Aes128CmSha1_80::rtp_iv(self.rtp_rx_salt, ssrc, index);
        let ciphertext = &packet[header_len..hmac_start];
        let mut decrypted = vec![0u8; ciphertext.len() + CTR_PADDING];
        self.rtp_rx_dec
            .decrypt(&iv, ciphertext, &mut decrypted)
            .map_err(|error| SrtpError::Crypto(error.to_string()))?;
        decrypted.truncate(ciphertext.len());

        let mut output = Vec::with_capacity(header_len + decrypted.len());
        output.extend_from_slice(&packet[..header_len]);
        output.extend_from_slice(&decrypted);
        accept_rx_index(&mut self.rx_high_index, &mut self.rx_bitmap, index);
        Ok(output)
    }

    fn protect_rtcp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        if packet.len() < 8 {
            return Err(SrtpError::InvalidPacket);
        }
        let ssrc = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let index = self.srtcp_index;
        self.srtcp_index = (self.srtcp_index + 1) & 0x7fff_ffff;
        let index_field = 0x8000_0000 | index;
        let iv = Aes128CmSha1_80::rtp_iv(self.rtcp_tx_salt, ssrc, u64::from(index));
        let input = &packet[8..];
        let mut encrypted = vec![0u8; input.len() + CTR_PADDING];
        self.rtcp_tx_enc
            .encrypt(&iv, input, &mut encrypted)
            .map_err(|error| SrtpError::Crypto(error.to_string()))?;
        encrypted.truncate(input.len());

        let mut output = Vec::with_capacity(packet.len() + 4 + self.tag_len);
        output.extend_from_slice(&packet[..8]);
        output.extend_from_slice(&encrypted);
        output.extend_from_slice(&index_field.to_be_bytes());
        let tag = self
            .sha1_hmac_provider
            .sha1_hmac(&self.rtcp_tx_hmac, &[&output]);
        output.extend_from_slice(&tag[..self.tag_len]);
        Ok(output)
    }

    fn unprotect_rtcp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        if packet.len() < 8 + 4 + self.tag_len {
            return Err(SrtpError::InvalidPacket);
        }
        let hmac_start = packet.len() - self.tag_len;
        let tag = self
            .sha1_hmac_provider
            .sha1_hmac(&self.rtcp_rx_hmac, &[&packet[..hmac_start]]);
        if !constant_time_eq(&tag[..self.tag_len], &packet[hmac_start..]) {
            return Err(SrtpError::Authentication);
        }
        let index_start = hmac_start - 4;
        let index_field = u32::from_be_bytes(
            packet[index_start..hmac_start]
                .try_into()
                .expect("four-byte SRTCP index"),
        );
        if index_field & 0x8000_0000 == 0 {
            return Ok(packet[..index_start].to_vec());
        }
        let index = index_field & 0x7fff_ffff;
        let ssrc = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let iv = Aes128CmSha1_80::rtp_iv(self.rtcp_rx_salt, ssrc, u64::from(index));
        let input = &packet[8..index_start];
        let mut decrypted = vec![0u8; input.len() + CTR_PADDING];
        self.rtcp_rx_dec
            .decrypt(&iv, input, &mut decrypted)
            .map_err(|error| SrtpError::Crypto(error.to_string()))?;
        decrypted.truncate(input.len());

        let mut output = Vec::with_capacity(8 + decrypted.len());
        output.extend_from_slice(&packet[..8]);
        output.extend_from_slice(&decrypted);
        Ok(output)
    }
}

struct AeadContext {
    rtp_tx_salt: [u8; AEAD_SALT_LEN],
    rtp_tx_enc: AeadEncrypt,
    rtp_rx_salt: [u8; AEAD_SALT_LEN],
    rtp_rx_dec: AeadDecrypt,
    rtcp_tx_salt: [u8; AEAD_SALT_LEN],
    rtcp_tx_enc: AeadEncrypt,
    rtcp_rx_salt: [u8; AEAD_SALT_LEN],
    rtcp_rx_dec: AeadDecrypt,
    tx_roc: u32,
    tx_last_seq: Option<u16>,
    rx_high_index: Option<u64>,
    rx_bitmap: u64,
    srtcp_index: u32,
}

fn build_aead_cipher(
    provider: &CryptoProvider,
    key_len: usize,
    key: Vec<u8>,
    encrypt: bool,
) -> Result<(AeadEncrypt, AeadDecrypt), SrtpError> {
    match key_len {
        16 => {
            let key: [u8; 16] = key
                .try_into()
                .map_err(|_| SrtpError::Invalid("invalid AES-128 key length".into()))?;
            let factory = provider.srtp_provider.aead_aes_128_gcm();
            let enc = factory.create_cipher(key, encrypt);
            let dec = factory.create_cipher(key, encrypt);
            Ok((AeadEncrypt::Aes128(enc), AeadDecrypt::Aes128(dec)))
        }
        32 => {
            let key: [u8; 32] = key
                .try_into()
                .map_err(|_| SrtpError::Invalid("invalid AES-256 key length".into()))?;
            let factory = provider.srtp_provider.aead_aes_256_gcm();
            let enc = factory.create_cipher(key, encrypt);
            let dec = factory.create_cipher(key, encrypt);
            Ok((AeadEncrypt::Aes256(enc), AeadDecrypt::Aes256(dec)))
        }
        _ => Err(SrtpError::Invalid("unsupported AEAD key length".into())),
    }
}

impl AeadContext {
    fn from_sides(
        provider: &CryptoProvider,
        tx: AeadSides,
        rx: AeadSides,
    ) -> Result<Self, SrtpError> {
        let key_len = tx.key_len;
        let (rtp_tx_enc, _) = build_aead_cipher(provider, key_len, tx.rtp_key, true)?;
        let (_, rtp_rx_dec) = build_aead_cipher(provider, key_len, rx.rtp_key, false)?;
        let (rtcp_tx_enc, _) = build_aead_cipher(provider, key_len, tx.rtcp_key, true)?;
        let (_, rtcp_rx_dec) = build_aead_cipher(provider, key_len, rx.rtcp_key, false)?;
        Ok(Self {
            rtp_tx_salt: tx.rtp_salt,
            rtp_tx_enc,
            rtp_rx_salt: rx.rtp_salt,
            rtp_rx_dec,
            rtcp_tx_salt: tx.rtcp_salt,
            rtcp_tx_enc,
            rtcp_rx_salt: rx.rtcp_salt,
            rtcp_rx_dec,
            tx_roc: 0,
            tx_last_seq: None,
            rx_high_index: None,
            rx_bitmap: 0,
            srtcp_index: 0,
        })
    }

    fn protect_rtp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        let header_len = rtp_header_len(packet).ok_or(SrtpError::InvalidPacket)?;
        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
        let roc = next_tx_roc(self.tx_roc, self.tx_last_seq, seq);
        let iv = AeadAes128Gcm::rtp_iv(self.rtp_tx_salt, ssrc, roc, seq);
        let aad = &packet[..header_len];
        let input = &packet[header_len..];
        let mut output = vec![0u8; packet.len() + AEAD_TAG_LEN];
        output[..header_len].copy_from_slice(aad);
        self.rtp_tx_enc
            .encrypt(&iv, aad, input, &mut output[header_len..])?;
        self.tx_roc = roc;
        self.tx_last_seq = Some(seq);
        Ok(output)
    }

    fn unprotect_rtp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        let header_len = rtp_header_len(packet).ok_or(SrtpError::InvalidPacket)?;
        if packet.len() < header_len + AEAD_TAG_LEN {
            return Err(SrtpError::InvalidPacket);
        }
        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
        let roc = estimate_rx_roc(self.rx_high_index, seq);
        let index = (u64::from(roc) << 16) | u64::from(seq);
        check_replay(self.rx_high_index, self.rx_bitmap, index)?;

        let (aad, input) = packet.split_at(header_len);
        let mut plain = vec![0u8; input.len() - AEAD_TAG_LEN];
        let iv = AeadAes128Gcm::rtp_iv(self.rtp_rx_salt, ssrc, roc, seq);
        let written = self.rtp_rx_dec.decrypt(&iv, &[aad], input, &mut plain)?;
        plain.truncate(written);

        let mut output = Vec::with_capacity(header_len + plain.len());
        output.extend_from_slice(aad);
        output.extend_from_slice(&plain);
        accept_rx_index(&mut self.rx_high_index, &mut self.rx_bitmap, index);
        Ok(output)
    }

    fn protect_rtcp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        if packet.len() < 8 {
            return Err(SrtpError::InvalidPacket);
        }
        let ssrc = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let index = self.srtcp_index;
        self.srtcp_index = (self.srtcp_index + 1) & 0x7fff_ffff;
        let index_field = 0x8000_0000 | index;
        let iv = AeadAes128Gcm::rtcp_iv(self.rtcp_tx_salt, ssrc, index);
        let mut aad = [0u8; AeadAes128Gcm::RTCP_AAD_LEN];
        aad[..8].copy_from_slice(&packet[..8]);
        aad[8..12].copy_from_slice(&index_field.to_be_bytes());
        let input = &packet[8..];
        let mut output = vec![0u8; packet.len() + 4 + AEAD_TAG_LEN];
        output[..8].copy_from_slice(&packet[..8]);
        let enc_end = input.len() + 8 + AEAD_TAG_LEN;
        self.rtcp_tx_enc
            .encrypt(&iv, &aad, input, &mut output[8..enc_end])?;
        output[enc_end..enc_end + 4].copy_from_slice(&index_field.to_be_bytes());
        Ok(output)
    }

    fn unprotect_rtcp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        if packet.len() < 8 + 4 + AEAD_TAG_LEN {
            return Err(SrtpError::InvalidPacket);
        }
        let index_start = packet.len() - 4;
        let index_field = u32::from_be_bytes(
            packet[index_start..]
                .try_into()
                .expect("four-byte SRTCP index"),
        );
        let encrypted = index_field & 0x8000_0000 != 0;
        let index = index_field & 0x7fff_ffff;
        let ssrc = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let iv = AeadAes128Gcm::rtcp_iv(self.rtcp_rx_salt, ssrc, index);
        let mut output = vec![0u8; packet.len() - AEAD_TAG_LEN - 4];
        output[..8].copy_from_slice(&packet[..8]);

        if encrypted {
            let mut aad = [0u8; AeadAes128Gcm::RTCP_AAD_LEN];
            aad[..8].copy_from_slice(&packet[..8]);
            aad[8..12].copy_from_slice(&index_field.to_be_bytes());
            let input = &packet[8..index_start];
            let written = self
                .rtcp_rx_dec
                .decrypt(&iv, &[&aad], input, &mut output[8..])?;
            output.truncate(8 + written);
        } else {
            let tag_start = index_start - AEAD_TAG_LEN;
            let mut sink = [];
            self.rtcp_rx_dec.decrypt(
                &iv,
                &[&packet[..tag_start], &packet[index_start..]],
                &packet[tag_start..index_start],
                &mut sink,
            )?;
            output.copy_from_slice(&packet[..packet.len() - 4 - AEAD_TAG_LEN]);
        }
        Ok(output)
    }
}

fn next_tx_roc(current_roc: u32, last_seq: Option<u16>, seq: u16) -> u32 {
    match last_seq {
        Some(last) if seq < last && last - seq > 0x8000 => current_roc.wrapping_add(1),
        _ => current_roc,
    }
}

fn estimate_rx_roc(high_index: Option<u64>, seq: u16) -> u32 {
    match high_index {
        None => 0,
        Some(high_index) => {
            let high_seq = (high_index & 0xffff) as u16;
            let high_roc = (high_index >> 16) as u32;
            if seq > high_seq && seq - high_seq > 0x8000 {
                high_roc.wrapping_sub(1)
            } else if seq < high_seq && high_seq - seq > 0x8000 {
                high_roc.wrapping_add(1)
            } else {
                high_roc
            }
        }
    }
}

fn check_replay(high_index: Option<u64>, bitmap: u64, index: u64) -> Result<(), SrtpError> {
    if let Some(high_index) = high_index {
        if index <= high_index {
            let delta = high_index - index;
            if delta >= 64 {
                return Err(SrtpError::Replay);
            }
            if bitmap & (1u64 << delta) != 0 {
                return Err(SrtpError::Replay);
            }
        }
    }
    Ok(())
}

fn accept_rx_index(high_index: &mut Option<u64>, bitmap: &mut u64, index: u64) {
    match *high_index {
        None => {
            *high_index = Some(index);
            *bitmap = 1;
        }
        Some(high) if index > high => {
            let shift = index - high;
            *bitmap = if shift >= 64 {
                1
            } else {
                (*bitmap << shift) | 1
            };
            *high_index = Some(index);
        }
        Some(high) => {
            let delta = high - index;
            if delta < 64 {
                *bitmap |= 1u64 << delta;
            }
        }
    }
}

enum Inner {
    Cm(CmContext),
    Aead(AeadContext),
}

pub struct SrtpContext {
    inner: Inner,
}

impl SrtpContext {
    pub fn from_sdes(attr: &CryptoAttribute) -> Result<Self, SrtpError> {
        let (master, salt) = attr
            .master_key()
            .ok_or_else(|| SrtpError::Invalid("invalid SDES key material length".into()))?;
        let provider = str0m_rust_crypto::default_provider();
        let sides = CmSides::derive(provider.srtp_provider, master, salt)?;
        let inner = CmContext::from_sides(&provider, sides.clone(), sides, attr.suite.tag_len())?;
        Ok(Self {
            inner: Inner::Cm(inner),
        })
    }

    pub fn from_dtls_keying_material(
        material: &KeyingMaterial,
        profile: SrtpProfile,
        active: bool,
    ) -> Result<Self, SrtpError> {
        let bytes: &[u8] = material;
        let provider = str0m_rust_crypto::default_provider();
        let inner = match profile {
            SrtpProfile::AES128_CM_SHA1_80 => {
                let expected = CM_KEY_LEN * 2 + CM_SALT_LEN * 2;
                if bytes.len() < expected {
                    return Err(SrtpError::Invalid(
                        "DTLS keying material is too short".into(),
                    ));
                }
                let key_input = &bytes[..CM_KEY_LEN];
                let key_output = &bytes[CM_KEY_LEN..CM_KEY_LEN * 2];
                let salt_input = &bytes[CM_KEY_LEN * 2..CM_KEY_LEN * 2 + CM_SALT_LEN];
                let salt_output = &bytes[CM_KEY_LEN * 2 + CM_SALT_LEN..expected];
                let input_sides = CmSides::derive(provider.srtp_provider, key_input, salt_input)?;
                let output_sides =
                    CmSides::derive(provider.srtp_provider, key_output, salt_output)?;
                let (tx, rx) = if active {
                    (input_sides, output_sides)
                } else {
                    (output_sides, input_sides)
                };
                Inner::Cm(CmContext::from_sides(&provider, tx, rx, 10)?)
            }
            SrtpProfile::AEAD_AES_128_GCM | SrtpProfile::AEAD_AES_256_GCM => {
                let key_len = if matches!(profile, SrtpProfile::AEAD_AES_256_GCM) {
                    32
                } else {
                    16
                };
                let expected = key_len * 2 + AEAD_SALT_LEN * 2;
                if bytes.len() < expected {
                    return Err(SrtpError::Invalid(
                        "DTLS keying material is too short".into(),
                    ));
                }
                let key_input = &bytes[..key_len];
                let key_output = &bytes[key_len..key_len * 2];
                let salt_input = &bytes[key_len * 2..key_len * 2 + AEAD_SALT_LEN];
                let salt_output = &bytes[key_len * 2 + AEAD_SALT_LEN..expected];
                let input_sides = AeadSides::derive(provider.srtp_provider, key_input, salt_input)?;
                let output_sides =
                    AeadSides::derive(provider.srtp_provider, key_output, salt_output)?;
                let (tx, rx) = if active {
                    (input_sides, output_sides)
                } else {
                    (output_sides, input_sides)
                };
                Inner::Aead(AeadContext::from_sides(&provider, tx, rx)?)
            }
            _ => {
                return Err(SrtpError::Invalid(format!(
                    "unsupported DTLS-SRTP profile: {profile}"
                )));
            }
        };
        Ok(Self { inner })
    }

    pub fn protect_rtp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        match &mut self.inner {
            Inner::Cm(context) => context.protect_rtp(packet),
            Inner::Aead(context) => context.protect_rtp(packet),
        }
    }

    pub fn unprotect_rtp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        match &mut self.inner {
            Inner::Cm(context) => context.unprotect_rtp(packet),
            Inner::Aead(context) => context.unprotect_rtp(packet),
        }
    }

    pub fn protect_rtcp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        match &mut self.inner {
            Inner::Cm(context) => context.protect_rtcp(packet),
            Inner::Aead(context) => context.protect_rtcp(packet),
        }
    }

    pub fn unprotect_rtcp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        match &mut self.inner {
            Inner::Cm(context) => context.unprotect_rtcp(packet),
            Inner::Aead(context) => context.unprotect_rtcp(packet),
        }
    }
}

pub struct DtlsSrtpEndpoint {
    instance: Box<dyn DtlsInstance>,
    active: bool,
    outgoing: Vec<Vec<u8>>,
    keying_material: Option<(KeyingMaterial, SrtpProfile)>,
    connected: bool,
    closed: bool,
}

impl DtlsSrtpEndpoint {
    pub fn new(active: bool) -> Result<Self, SrtpError> {
        let provider = str0m_rust_crypto::default_provider();
        let certificate = provider
            .dtls_provider
            .generate_certificate()
            .ok_or_else(|| SrtpError::Crypto("DTLS certificate generation failed".into()))?;
        let mut instance = provider
            .dtls_provider
            .new_dtls(&certificate, Instant::now(), DtlsVersion::Dtls12, None)
            .map_err(|error| SrtpError::Crypto(error.to_string()))?;
        instance.set_active(active);
        Ok(Self {
            instance,
            active,
            outgoing: Vec::new(),
            keying_material: None,
            connected: false,
            closed: false,
        })
    }

    pub fn handle_packet(&mut self, packet: &[u8]) -> Result<(), SrtpError> {
        self.instance
            .handle_packet(packet)
            .map_err(|error| SrtpError::Crypto(error.to_string()))?;
        self.drain_outputs()
    }

    pub fn handle_timeout(&mut self, now: Instant) -> Result<(), SrtpError> {
        self.instance
            .handle_timeout(now)
            .map_err(|error| SrtpError::Crypto(error.to_string()))?;
        self.drain_outputs()
    }

    pub fn take_outgoing(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.outgoing)
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn has_keying_material(&self) -> bool {
        self.keying_material.is_some()
    }

    pub fn srtp_context(&self) -> Result<Option<SrtpContext>, SrtpError> {
        let Some((material, profile)) = &self.keying_material else {
            return Ok(None);
        };
        SrtpContext::from_dtls_keying_material(material, *profile, self.active).map(Some)
    }

    fn drain_outputs(&mut self) -> Result<(), SrtpError> {
        enum Next {
            Packet(Vec<u8>),
            Retry(usize),
            Continue,
            Done,
        }
        let mut buffer = vec![0u8; 4096];
        loop {
            let next = match self.instance.poll_output(&mut buffer) {
                DtlsOutput::Packet(packet) => Next::Packet(packet.to_vec()),
                DtlsOutput::BufferTooSmall { needed } => Next::Retry(needed),
                DtlsOutput::Timeout(_) => Next::Done,
                DtlsOutput::Connected => {
                    self.connected = true;
                    Next::Continue
                }
                DtlsOutput::PeerCert(_) => Next::Continue,
                DtlsOutput::KeyingMaterial(material, profile) => {
                    self.keying_material = Some((material, profile));
                    Next::Continue
                }
                DtlsOutput::ApplicationData(_) => Next::Continue,
                DtlsOutput::CloseNotify => {
                    self.closed = true;
                    Next::Continue
                }
                _ => Next::Continue,
            };
            match next {
                Next::Packet(packet) => self.outgoing.push(packet),
                Next::Retry(needed) => {
                    if needed > 65536 {
                        return Err(SrtpError::Invalid(format!(
                            "DTLS output buffer too small: {needed}"
                        )));
                    }
                    if needed > buffer.len() {
                        buffer.resize(needed, 0);
                    }
                }
                Next::Continue => continue,
                Next::Done => break,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_attr() -> CryptoAttribute {
        CryptoAttribute {
            tag: 1,
            suite: SrtpCryptoSuite::AesCm128HmacSha1_80,
            key: (0..30u8).collect(),
        }
    }

    fn rtp_packet(seq: u16, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x80, 0x00];
        packet.extend_from_slice(&seq.to_be_bytes());
        packet.extend_from_slice(&[0, 0, 0, 160, 0x12, 0x34, 0x56, 0x78]);
        packet.extend_from_slice(payload);
        packet
    }

    #[test]
    fn parses_and_serializes_sdes_crypto_line() {
        let attr = test_attr();
        let line = attr.to_line();
        assert!(line.starts_with("a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:"));
        assert_eq!(CryptoAttribute::parse_line(&line), Some(attr.clone()));
        let sdp = format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=audio 4000 RTP/AVP 0\r\n{}\r\n",
            attr.to_line()
        );
        let parsed = find_crypto_in_sdp(&sdp).expect("crypto in SDP");
        assert_eq!(parsed, attr);
        let replacement = CryptoAttribute {
            tag: 2,
            suite: SrtpCryptoSuite::AesCm128HmacSha1_80,
            key: vec![0xAA; 30],
        };
        let rewritten = replace_crypto_in_sdp(&sdp, &replacement).expect("rewritten SDP");
        assert!(rewritten.contains(&replacement.to_line()));
        assert!(rewritten.contains("m=audio 4000 RTP/AVP 0"));
    }

    #[test]
    fn srtp_round_trip_replay_and_tamper_detection() {
        let attr = test_attr();
        let mut sender = SrtpContext::from_sdes(&attr).expect("sender");
        let mut receiver = SrtpContext::from_sdes(&attr).expect("receiver");
        let plain = rtp_packet(7, b"hello-srtp");
        let protected = sender.protect_rtp(&plain).expect("protect");
        assert_ne!(protected, plain);
        assert_eq!(protected.len(), plain.len() + 10);
        let decrypted = receiver.unprotect_rtp(&protected).expect("unprotect");
        assert_eq!(decrypted, plain);
        assert!(matches!(
            receiver.unprotect_rtp(&protected),
            Err(SrtpError::Replay)
        ));

        let fresh = rtp_packet(8, b"hello-srtp");
        let mut tampered = sender.protect_rtp(&fresh).expect("protect fresh");
        tampered[12] ^= 0x01;
        assert!(matches!(
            receiver.unprotect_rtp(&tampered),
            Err(SrtpError::Authentication)
        ));
    }

    #[test]
    fn srtp_rtcp_round_trip() {
        let attr = test_attr();
        let mut sender = SrtpContext::from_sdes(&attr).expect("sender");
        let mut receiver = SrtpContext::from_sdes(&attr).expect("receiver");
        let plain = vec![
            0x80, 200, 0, 6, 0x12, 0x34, 0x56, 0x78, 1, 2, 3, 4, 5, 6, 7, 8,
        ];
        let protected = sender.protect_rtcp(&plain).expect("protect rtcp");
        assert_eq!(protected.len(), plain.len() + 4 + 10);
        let decrypted = receiver.unprotect_rtcp(&protected).expect("unprotect rtcp");
        assert_eq!(decrypted, plain);
    }

    #[test]
    fn dtls_srtp_handshake_derives_interoperable_contexts() {
        let now = Instant::now();
        let mut client = DtlsSrtpEndpoint::new(true).expect("client");
        let mut server = DtlsSrtpEndpoint::new(false).expect("server");
        client.handle_timeout(now).expect("client timeout");
        server.handle_timeout(now).expect("server timeout");
        for _ in 0..30 {
            for packet in client.take_outgoing() {
                server.handle_packet(&packet).expect("server packet");
            }
            for packet in server.take_outgoing() {
                client.handle_packet(&packet).expect("client packet");
            }
            if client.is_connected() && server.is_connected() {
                break;
            }
            client.handle_timeout(now).expect("client timeout");
            server.handle_timeout(now).expect("server timeout");
        }
        assert!(client.is_connected(), "client DTLS handshake incomplete");
        assert!(server.is_connected(), "server DTLS handshake incomplete");
        assert!(client.has_keying_material());
        assert!(server.has_keying_material());
        let mut client_ctx = client
            .srtp_context()
            .expect("client context")
            .expect("client keying material");
        let mut server_ctx = server
            .srtp_context()
            .expect("server context")
            .expect("server keying material");
        let plain = rtp_packet(1, b"dtls-srtp");
        let protected = client_ctx.protect_rtp(&plain).expect("client protect");
        let decrypted = server_ctx
            .unprotect_rtp(&protected)
            .expect("server unprotect");
        assert_eq!(decrypted, plain);
        let reverse = rtp_packet(2, b"server-dtls-srtp");
        let protected = server_ctx.protect_rtp(&reverse).expect("server protect");
        let decrypted = client_ctx
            .unprotect_rtp(&protected)
            .expect("client unprotect");
        assert_eq!(decrypted, reverse);
    }
}
