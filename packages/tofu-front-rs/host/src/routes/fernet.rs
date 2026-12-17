//! Pure safe-Rust Fernet (AES-128-CBC + PKCS#7 + HMAC-SHA256), PBKDF2-HMAC-SHA256,
//! operator credential vault (`data/config/credentials_vault.json`), and bound secret
//! envelope (`packages/tofu-front-rs/host/src/routes/fernet.rs`) helpers.
//!
//! Zero new Cargo crates, `unsafe_code = "forbid"`, MSRV 1.85 compatible, and
//! byte-for-byte interoperable with Python `cryptography.fernet.Fernet`,
//! `packages/tofu-front-rs/host/src/routes/credentials.rs`, `packages/tofu-front-rs/host/src/routes/fernet.rs`, and `packages/tofu-business-domains/src/billing`.

use crate::routes::database_panel::{
    open_regular_nofollow, read_regular_nofollow_to_string_bounded, BoundedReadError,
};
use crate::routes::{
    now_seconds, random_hex, sort_json_value, update_json_file_atomic, JsonFileError,
};
use hmac::{Hmac, Mac};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Map, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

pub(crate) const MAX_VAULT_VALUE_BYTES: usize = 8192;
const VAULT_STORE_VERSION: i64 = 1;
const PBKDF2_ITERATIONS: u32 = 200_000;

// ── Constant-time comparison & CSPRNG ─────────────────────────────────

pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn random_bytes(len: usize) -> Result<Vec<u8>, String> {
    static RNG: OnceLock<SystemRandom> = OnceLock::new();
    let mut buf = vec![0u8; len];
    RNG.get_or_init(SystemRandom::new)
        .fill(&mut buf)
        .map_err(|_| "CSPRNG unavailable".to_owned())?;
    Ok(buf)
}

// ── URL-safe Base64 (padded, RFC 4648 §5) ─────────────────────────────

const B64URL_ALPHA: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub(crate) fn b64url_encode_padded(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(B64URL_ALPHA[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64URL_ALPHA[((n >> 12) & 0x3f) as usize] as char);
        out.push(B64URL_ALPHA[((n >> 6) & 0x3f) as usize] as char);
        out.push(B64URL_ALPHA[(n & 0x3f) as usize] as char);
        i += 3;
    }
    match input.len() - i {
        1 => {
            let n = (input[i] as u32) << 16;
            out.push(B64URL_ALPHA[((n >> 18) & 0x3f) as usize] as char);
            out.push(B64URL_ALPHA[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
            out.push(B64URL_ALPHA[((n >> 18) & 0x3f) as usize] as char);
            out.push(B64URL_ALPHA[((n >> 12) & 0x3f) as usize] as char);
            out.push(B64URL_ALPHA[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

fn b64url_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

pub(crate) fn b64url_decode_padded(input: &str) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return Err("invalid base64url length".to_owned());
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let chunks = bytes.chunks_exact(4);
    let total = chunks.len();
    for (idx, chunk) in chunks.enumerate() {
        let last = idx + 1 == total;
        let a = b64url_val(chunk[0]).ok_or_else(|| "invalid base64url character".to_owned())?;
        let b = b64url_val(chunk[1]).ok_or_else(|| "invalid base64url character".to_owned())?;
        if chunk[2] == b'=' {
            if !last || chunk[3] != b'=' {
                return Err("invalid base64url padding".to_owned());
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !last {
                return Err("invalid base64url padding".to_owned());
            }
            let c = b64url_val(chunk[2]).ok_or_else(|| "invalid base64url character".to_owned())?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = b64url_val(chunk[2]).ok_or_else(|| "invalid base64url character".to_owned())?;
            let d = b64url_val(chunk[3]).ok_or_else(|| "invalid base64url character".to_owned())?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

// ── FIPS-197 AES-128 (pure safe Rust) ─────────────────────────────────

#[rustfmt::skip]
const SBOX: [u8; 256] = [
    0x63,0x7c,0x77,0x7b,0xf2,0x6b,0x6f,0xc5,0x30,0x01,0x67,0x2b,0xfe,0xd7,0xab,0x76,
    0xca,0x82,0xc9,0x7d,0xfa,0x59,0x47,0xf0,0xad,0xd4,0xa2,0xaf,0x9c,0xa4,0x72,0xc0,
    0xb7,0xfd,0x93,0x26,0x36,0x3f,0xf7,0xcc,0x34,0xa5,0xe5,0xf1,0x71,0xd8,0x31,0x15,
    0x04,0xc7,0x23,0xc3,0x18,0x96,0x05,0x9a,0x07,0x12,0x80,0xe2,0xeb,0x27,0xb2,0x75,
    0x09,0x83,0x2c,0x1a,0x1b,0x6e,0x5a,0xa0,0x52,0x3b,0xd6,0xb3,0x29,0xe3,0x2f,0x84,
    0x53,0xd1,0x00,0xed,0x20,0xfc,0xb1,0x5b,0x6a,0xcb,0xbe,0x39,0x4a,0x4c,0x58,0xcf,
    0xd0,0xef,0xaa,0xfb,0x43,0x4d,0x33,0x85,0x45,0xf9,0x02,0x7f,0x50,0x3c,0x9f,0xa8,
    0x51,0xa3,0x40,0x8f,0x92,0x9d,0x38,0xf5,0xbc,0xb6,0xda,0x21,0x10,0xff,0xf3,0xd2,
    0xcd,0x0c,0x13,0xec,0x5f,0x97,0x44,0x17,0xc4,0xa7,0x7e,0x3d,0x64,0x5d,0x19,0x73,
    0x60,0x81,0x4f,0xdc,0x22,0x2a,0x90,0x88,0x46,0xee,0xb8,0x14,0xde,0x5e,0x0b,0xdb,
    0xe0,0x32,0x3a,0x0a,0x49,0x06,0x24,0x5c,0xc2,0xd3,0xac,0x62,0x91,0x95,0xe4,0x79,
    0xe7,0xc8,0x37,0x6d,0x8d,0xd5,0x4e,0xa9,0x6c,0x56,0xf4,0xea,0x65,0x7a,0xae,0x08,
    0xba,0x78,0x25,0x2e,0x1c,0xa6,0xb4,0xc6,0xe8,0xdd,0x74,0x1f,0x4b,0xbd,0x8b,0x8a,
    0x70,0x3e,0xb5,0x66,0x48,0x03,0xf6,0x0e,0x61,0x35,0x57,0xb9,0x86,0xc1,0x1d,0x9e,
    0xe1,0xf8,0x98,0x11,0x69,0xd9,0x8e,0x94,0x9b,0x1e,0x87,0xe9,0xce,0x55,0x28,0xdf,
    0x8c,0xa1,0x89,0x0d,0xbf,0xe6,0x42,0x68,0x41,0x99,0x2d,0x0f,0xb0,0x54,0xbb,0x16,
];

#[rustfmt::skip]
const INV_SBOX: [u8; 256] = [
    0x52,0x09,0x6a,0xd5,0x30,0x36,0xa5,0x38,0xbf,0x40,0xa3,0x9e,0x81,0xf3,0xd7,0xfb,
    0x7c,0xe3,0x39,0x82,0x9b,0x2f,0xff,0x87,0x34,0x8e,0x43,0x44,0xc4,0xde,0xe9,0xcb,
    0x54,0x7b,0x94,0x32,0xa6,0xc2,0x23,0x3d,0xee,0x4c,0x95,0x0b,0x42,0xfa,0xc3,0x4e,
    0x08,0x2e,0xa1,0x66,0x28,0xd9,0x24,0xb2,0x76,0x5b,0xa2,0x49,0x6d,0x8b,0xd1,0x25,
    0x72,0xf8,0xf6,0x64,0x86,0x68,0x98,0x16,0xd4,0xa4,0x5c,0xcc,0x5d,0x65,0xb6,0x92,
    0x6c,0x70,0x48,0x50,0xfd,0xed,0xb9,0xda,0x5e,0x15,0x46,0x57,0xa7,0x8d,0x9d,0x84,
    0x90,0xd8,0xab,0x00,0x8c,0xbc,0xd3,0x0a,0xf7,0xe4,0x58,0x05,0xb8,0xb3,0x45,0x06,
    0xd0,0x2c,0x1e,0x8f,0xca,0x3f,0x0f,0x02,0xc1,0xaf,0xbd,0x03,0x01,0x13,0x8a,0x6b,
    0x3a,0x91,0x11,0x41,0x4f,0x67,0xdc,0xea,0x97,0xf2,0xcf,0xce,0xf0,0xb4,0xe6,0x73,
    0x96,0xac,0x74,0x22,0xe7,0xad,0x35,0x85,0xe2,0xf9,0x37,0xe8,0x1c,0x75,0xdf,0x6e,
    0x47,0xf1,0x1a,0x71,0x1d,0x29,0xc5,0x89,0x6f,0xb7,0x62,0x0e,0xaa,0x18,0xbe,0x1b,
    0xfc,0x56,0x3e,0x4b,0xc6,0xd2,0x79,0x20,0x9a,0xdb,0xc0,0xfe,0x78,0xcd,0x5a,0xf4,
    0x1f,0xdd,0xa8,0x33,0x88,0x07,0xc7,0x31,0xb1,0x12,0x10,0x59,0x27,0x80,0xec,0x5f,
    0x60,0x51,0x7f,0xa9,0x19,0xb5,0x4a,0x0d,0x2d,0xe5,0x7a,0x9f,0x93,0xc9,0x9c,0xef,
    0xa0,0xe0,0x3b,0x4d,0xae,0x2a,0xf5,0xb0,0xc8,0xeb,0xbb,0x3c,0x83,0x53,0x99,0x61,
    0x17,0x2b,0x04,0x7e,0xba,0x77,0xd6,0x26,0xe1,0x69,0x14,0x63,0x55,0x21,0x0c,0x7d,
];

const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

#[inline]
fn xtime(x: u8) -> u8 {
    (x << 1) ^ (((x >> 7) & 1).wrapping_mul(0x1b))
}

#[inline]
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut acc = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            acc ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    acc
}

struct Aes128 {
    round_keys: [[u8; 16]; 11],
}

impl Aes128 {
    fn new(key: &[u8; 16]) -> Self {
        let mut w = [[0u8; 4]; 44];
        for i in 0..4 {
            w[i] = [key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]];
        }
        for i in 4..44 {
            let mut temp = w[i - 1];
            if i % 4 == 0 {
                temp = [
                    SBOX[temp[1] as usize] ^ RCON[i / 4 - 1],
                    SBOX[temp[2] as usize],
                    SBOX[temp[3] as usize],
                    SBOX[temp[0] as usize],
                ];
            }
            for j in 0..4 {
                w[i][j] = w[i - 4][j] ^ temp[j];
            }
        }
        let mut round_keys = [[0u8; 16]; 11];
        for r in 0..11 {
            for c in 0..4 {
                round_keys[r][4 * c..4 * c + 4].copy_from_slice(&w[4 * r + c]);
            }
        }
        Self { round_keys }
    }

    fn add_round_key(state: &mut [u8; 16], rk: &[u8; 16]) {
        for (s, &k) in state.iter_mut().zip(rk.iter()) {
            *s ^= k;
        }
    }

    fn encrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
        let mut s = *input;
        Self::add_round_key(&mut s, &self.round_keys[0]);
        for (r, rk) in self.round_keys.iter().enumerate().skip(1) {
            // SubBytes
            for b in &mut s {
                *b = SBOX[*b as usize];
            }
            // ShiftRows (column-major layout: row r, col c => index 4*c + r)
            let t = s;
            s[1] = t[5];
            s[5] = t[9];
            s[9] = t[13];
            s[13] = t[1];
            s[2] = t[10];
            s[6] = t[14];
            s[10] = t[2];
            s[14] = t[6];
            s[3] = t[15];
            s[7] = t[3];
            s[11] = t[7];
            s[15] = t[11];
            // MixColumns (skip in round 10)
            if r < 10 {
                for c in 0..4 {
                    let i = 4 * c;
                    let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
                    let all = a0 ^ a1 ^ a2 ^ a3;
                    s[i] = a0 ^ all ^ xtime(a0 ^ a1);
                    s[i + 1] = a1 ^ all ^ xtime(a1 ^ a2);
                    s[i + 2] = a2 ^ all ^ xtime(a2 ^ a3);
                    s[i + 3] = a3 ^ all ^ xtime(a3 ^ a0);
                }
            }
            Self::add_round_key(&mut s, rk);
        }
        s
    }

    fn decrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
        let mut s = *input;
        Self::add_round_key(&mut s, &self.round_keys[10]);
        for r in (0..10).rev() {
            // InvShiftRows
            let t = s;
            s[1] = t[13];
            s[5] = t[1];
            s[9] = t[5];
            s[13] = t[9];
            s[2] = t[10];
            s[6] = t[14];
            s[10] = t[2];
            s[14] = t[6];
            s[3] = t[7];
            s[7] = t[11];
            s[11] = t[15];
            s[15] = t[3];
            // InvSubBytes
            for b in &mut s {
                *b = INV_SBOX[*b as usize];
            }
            Self::add_round_key(&mut s, &self.round_keys[r]);
            // InvMixColumns (skip in round 0)
            if r > 0 {
                for c in 0..4 {
                    let i = 4 * c;
                    let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
                    s[i] = gf_mul(a0, 14) ^ gf_mul(a1, 11) ^ gf_mul(a2, 13) ^ gf_mul(a3, 9);
                    s[i + 1] = gf_mul(a0, 9) ^ gf_mul(a1, 14) ^ gf_mul(a2, 11) ^ gf_mul(a3, 13);
                    s[i + 2] = gf_mul(a0, 13) ^ gf_mul(a1, 9) ^ gf_mul(a2, 14) ^ gf_mul(a3, 11);
                    s[i + 3] = gf_mul(a0, 11) ^ gf_mul(a1, 13) ^ gf_mul(a2, 9) ^ gf_mul(a3, 14);
                }
            }
        }
        s
    }
}

// ── Fernet Codec (`cryptography.fernet.Fernet`) ───────────────────────

#[derive(Clone)]
pub(crate) struct FernetKey {
    signing_key: [u8; 16],
    encryption_key: [u8; 16],
}

impl FernetKey {
    pub(crate) fn from_b64(encoded: &str) -> Result<Self, String> {
        let raw = b64url_decode_padded(encoded.trim())?;
        if raw.len() != 32 {
            return Err("Fernet key must be 32 url-safe base64-encoded bytes".to_owned());
        }
        let mut signing_key = [0u8; 16];
        let mut encryption_key = [0u8; 16];
        signing_key.copy_from_slice(&raw[0..16]);
        encryption_key.copy_from_slice(&raw[16..32]);
        Ok(Self {
            signing_key,
            encryption_key,
        })
    }

    pub(crate) fn generate_b64() -> Result<String, String> {
        let raw = random_bytes(32)?;
        Ok(b64url_encode_padded(&raw))
    }

    pub(crate) fn encrypt(&self, plaintext: &[u8]) -> Result<String, String> {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let iv_vec = random_bytes(16)?;
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&iv_vec);
        Ok(self.encrypt_with_parts(plaintext, ts, &iv))
    }

    pub(crate) fn encrypt_with_parts(&self, plaintext: &[u8], ts: u64, iv: &[u8; 16]) -> String {
        let pad_len = 16 - (plaintext.len() % 16);
        let mut padded = Vec::with_capacity(plaintext.len() + pad_len);
        padded.extend_from_slice(plaintext);
        padded.resize(plaintext.len() + pad_len, pad_len as u8);

        let aes = Aes128::new(&self.encryption_key);
        let mut basic_parts = Vec::with_capacity(1 + 8 + 16 + padded.len() + 32);
        basic_parts.push(0x80);
        basic_parts.extend_from_slice(&ts.to_be_bytes());
        basic_parts.extend_from_slice(iv);

        let mut prev = *iv;
        for chunk in padded.chunks_exact(16) {
            let mut block = [0u8; 16];
            for i in 0..16 {
                block[i] = chunk[i] ^ prev[i];
            }
            let ct = aes.encrypt_block(&block);
            basic_parts.extend_from_slice(&ct);
            prev = ct;
        }

        let mut mac =
            <HmacSha256 as Mac>::new_from_slice(&self.signing_key).expect("HMAC accepts 16B key");
        mac.update(&basic_parts);
        let tag = mac.finalize().into_bytes();
        basic_parts.extend_from_slice(&tag);
        b64url_encode_padded(&basic_parts)
    }

    pub(crate) fn decrypt(&self, token: &str) -> Result<Vec<u8>, String> {
        let raw = b64url_decode_padded(token.trim())?;
        // Min size: 1 (ver) + 8 (ts) + 16 (iv) + 16 (min 1 padded block) + 32 (hmac) = 73
        if raw.len() < 73 || raw[0] != 0x80 {
            return Err("invalid Fernet token".to_owned());
        }
        let ct_end = raw.len() - 32;
        let ct_slice = &raw[25..ct_end];
        if ct_slice.len() % 16 != 0 {
            return Err("invalid Fernet ciphertext length".to_owned());
        }
        let mut mac =
            <HmacSha256 as Mac>::new_from_slice(&self.signing_key).expect("HMAC accepts 16B key");
        mac.update(&raw[..ct_end]);
        let expected_tag = mac.finalize().into_bytes();
        if !ct_eq(&expected_tag, &raw[ct_end..]) {
            return Err("invalid Fernet HMAC".to_owned());
        }

        let aes = Aes128::new(&self.encryption_key);
        let mut prev = [0u8; 16];
        prev.copy_from_slice(&raw[9..25]);
        let mut plain = Vec::with_capacity(ct_slice.len());
        for chunk in ct_slice.chunks_exact(16) {
            let mut ct_block = [0u8; 16];
            ct_block.copy_from_slice(chunk);
            let dec = aes.decrypt_block(&ct_block);
            for i in 0..16 {
                plain.push(dec[i] ^ prev[i]);
            }
            prev = ct_block;
        }
        let pad = *plain.last().ok_or_else(|| "empty plaintext".to_owned())? as usize;
        if pad == 0 || pad > 16 || pad > plain.len() {
            return Err("invalid PKCS7 padding".to_owned());
        }
        let mut bad = 0u8;
        for &b in &plain[plain.len() - pad..] {
            bad |= b ^ (pad as u8);
        }
        if bad != 0 {
            return Err("invalid PKCS7 padding".to_owned());
        }
        plain.truncate(plain.len() - pad);
        Ok(plain)
    }
}

// ── PBKDF2-HMAC-SHA256 (`packages/tofu-business-domains/src/billing`) ───────────────────────

pub(crate) fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(password).expect("HMAC accepts any key");
    mac.update(salt);
    mac.update(&1u32.to_be_bytes());
    let mut u = [0u8; 32];
    u.copy_from_slice(&mac.finalize().into_bytes());
    let mut out = u;
    for _ in 1..iterations {
        let mut step = <HmacSha256 as Mac>::new_from_slice(password).expect("HMAC accepts any key");
        step.update(&u);
        u.copy_from_slice(&step.finalize().into_bytes());
        for (dst, &src) in out.iter_mut().zip(u.iter()) {
            *dst ^= src;
        }
    }
    out
}

pub(crate) fn hash_password_pbkdf2(password: &str) -> Result<String, String> {
    if password.is_empty() {
        return Ok(String::new());
    }
    let salt = random_bytes(16)?;
    let dk = pbkdf2_hmac_sha256(password.as_bytes(), &salt, PBKDF2_ITERATIONS);
    Ok(format!("pbkdf2${}${}", hex::encode(&salt), hex::encode(dk)))
}

pub(crate) fn verify_password_pbkdf2(password: &str, stored: &str) -> Option<bool> {
    let rest = stored.strip_prefix("pbkdf2$")?;
    let (salt_hex, expected_hex) = rest.split_once('$')?;
    if expected_hex.contains('$') {
        return Some(false);
    }
    let Ok(salt) = hex::decode(salt_hex) else {
        return Some(false);
    };
    let Ok(expected) = hex::decode(expected_hex) else {
        return Some(false);
    };
    if expected.len() != 32 {
        return Some(false);
    }
    let dk = pbkdf2_hmac_sha256(password.as_bytes(), &salt, PBKDF2_ITERATIONS);
    Some(ct_eq(&dk, &expected))
}

// ── Operator Credential Vault (`data/config/credentials_vault.json`) ──

/// Partitioning scope for operator credential vault and envelope encryption keys.
///
/// Personal single-owner requests (`tenant_id: None`, `owner_user_id: None | Some(PERSONAL_USER_ID)`)
/// map to the host config directory (`credentials_vault.json`, `.credentials_vault.key`,
/// `.secret_encryption.key`) for zero-migration backward compatibility. Any explicit
/// multi-tenant `tenant_id` or distinct `owner_user_id` partitions both vault store and
/// encryption key under `config_dir/vaults/<tenant>/u<owner>/` with default-deny path validation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct VaultScope<'a> {
    pub(crate) tenant_id: Option<&'a str>,
    pub(crate) owner_user_id: Option<i64>,
}

fn validate_vault_tenant_segment(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed == "."
        || trimmed == ".."
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err("invalid vault tenant_id scope".to_owned());
    }
    Ok(trimmed)
}

/// Resolve `(vault_store_path, vault_key_path)` for `scope` (default-deny on malformed identity).
pub(crate) fn vault_paths_for_scope(
    config_dir: &Path,
    scope: VaultScope<'_>,
) -> Result<(PathBuf, PathBuf), String> {
    let tenant = match scope.tenant_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => Some(validate_vault_tenant_segment(t)?),
        None => None,
    };
    if let Some(uid) = scope.owner_user_id {
        if uid <= 0 {
            return Err("vault owner_user_id must be positive".to_owned());
        }
    }
    let is_personal_default = tenant.is_none()
        && matches!(
            scope.owner_user_id,
            None | Some(crate::auth::PERSONAL_USER_ID)
        );
    if is_personal_default {
        return Ok((
            config_dir.join("credentials_vault.json"),
            config_dir.join(".credentials_vault.key"),
        ));
    }
    let Some(uid) = scope.owner_user_id else {
        return Err("multi-tenant vault scope requires a positive owner_user_id".to_owned());
    };
    let dir = config_dir
        .join("vaults")
        .join(tenant.unwrap_or("default"))
        .join(format!("u{uid}"));
    Ok((
        dir.join("credentials_vault.json"),
        dir.join(".credentials_vault.key"),
    ))
}

fn secret_envelope_key_path_for_scope(
    config_dir: &Path,
    tenant_id: Option<&str>,
    owner_user_id: i64,
) -> Result<PathBuf, String> {
    if owner_user_id <= 0 {
        return Err("secret owner requires a positive user_id".to_owned());
    }
    match tenant_id.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(config_dir.join(".secret_encryption.key")),
        Some(raw) => {
            let tenant = validate_vault_tenant_segment(raw)?;
            Ok(config_dir
                .join("vaults")
                .join(tenant)
                .join(format!("u{owner_user_id}"))
                .join(".secret_encryption.key"))
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct KeyFileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    size: u64,
    modified: SystemTime,
}

fn key_file_stamp(meta: &std::fs::Metadata) -> Option<KeyFileStamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(KeyFileStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            modified: meta.modified().ok()?,
        })
    }
    #[cfg(not(unix))]
    {
        Some(KeyFileStamp {
            size: meta.len(),
            modified: meta.modified().ok()?,
        })
    }
}

fn key_file_cache() -> &'static Mutex<HashMap<PathBuf, (KeyFileStamp, FernetKey)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (KeyFileStamp, FernetKey)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn read_cached_or_open_key_file(key_path: &Path, file: std::fs::File) -> Result<FernetKey, String> {
    let max_bytes = crate::MAX_NATIVE_JSON_BODY_BYTES;
    let limit_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let meta = file
        .metadata()
        .map_err(|err| format!("vault key unreadable: {err}"))?;
    if meta.len() > limit_u64 {
        return Err(format!(
            "vault key unreadable: {}",
            BoundedReadError::TooLarge { limit: max_bytes }
        ));
    }
    let stamp = key_file_stamp(&meta);
    if let Some(stamp) = stamp {
        if let Ok(cache) = key_file_cache().lock() {
            if let Some((cached_stamp, cached_key)) = cache.get(key_path) {
                if *cached_stamp == stamp {
                    return Ok(cached_key.clone());
                }
            }
        }
    }
    let mut bytes = Vec::new();
    file.take(limit_u64.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("vault key unreadable: {err}"))?;
    if bytes.len() > max_bytes {
        return Err(format!(
            "vault key unreadable: {}",
            BoundedReadError::TooLarge { limit: max_bytes }
        ));
    }
    let raw = String::from_utf8(bytes).map_err(|err| format!("vault key unreadable: {err}"))?;
    let key = FernetKey::from_b64(raw.trim())?;
    if let Some(stamp) = stamp {
        if let Ok(mut cache) = key_file_cache().lock() {
            cache.insert(key_path.to_path_buf(), (stamp, key.clone()));
        }
    }
    Ok(key)
}

fn load_or_create_key_file(key_path: &Path) -> Result<FernetKey, String> {
    match open_regular_nofollow(key_path) {
        Ok(file) => return read_cached_or_open_key_file(key_path, file),
        Err(BoundedReadError::NotFound) => {}
        Err(err) => return Err(format!("vault key unreadable: {err}")),
    }
    if let Some(parent) = key_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create key parent dir: {err}"))?;
    }
    let generated = FernetKey::generate_b64()?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(key_path) {
        Ok(mut file) => {
            file.write_all(generated.as_bytes())
                .map_err(|err| format!("vault key write failed: {err}"))?;
            file.sync_all()
                .map_err(|err| format!("vault key sync failed: {err}"))?;
            let key = FernetKey::from_b64(&generated)?;
            if let Ok(meta) = file.metadata() {
                if let Some(stamp) = key_file_stamp(&meta) {
                    if let Ok(mut cache) = key_file_cache().lock() {
                        cache.insert(key_path.to_path_buf(), (stamp, key.clone()));
                    }
                }
            }
            Ok(key)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let raw = read_regular_nofollow_to_string_bounded(
                key_path,
                crate::MAX_NATIVE_JSON_BODY_BYTES,
            )
            .map_err(|e| format!("vault key unreadable: {e}"))?;
            FernetKey::from_b64(raw.trim())
        }
        Err(err) => Err(format!("vault key create failed: {err}")),
    }
}

pub(crate) fn vault_normalize_name(raw: &str) -> Result<String, String> {
    let name = raw.trim().to_ascii_lowercase();
    if name.is_empty() {
        return Err("name is required".to_owned());
    }
    let bytes = name.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        });
    if !valid {
        return Err(format!(
            "'{name}' is not a valid credential name — use lowercase letters, digits, dot/dash/underscore, 1-64 chars, starting alphanumeric."
        ));
    }
    Ok(name)
}

pub(crate) fn vault_hint(value: &str) -> String {
    let trimmed = value.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        "****".to_owned()
    } else {
        let head: String = chars[..4].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}\u{2026}{tail}")
    }
}

fn vault_meta(name: &str, row: &Map<String, Value>) -> Value {
    json!({
        "name": name,
        "hint": row.get("hint").and_then(Value::as_str).unwrap_or("****"),
        "note": row.get("note").and_then(Value::as_str).unwrap_or(""),
        "created_at": row.get("created_at").and_then(Value::as_f64).unwrap_or(0.0),
        "updated_at": row.get("updated_at").and_then(Value::as_f64).unwrap_or(0.0),
    })
}

pub(crate) enum VaultError {
    BadInput(String),
    Internal(String),
}

pub(crate) fn vault_set_entry(
    config_dir: &Path,
    name: &str,
    value: &str,
    note: Option<&str>,
) -> Result<Value, VaultError> {
    vault_set_entry_scoped(config_dir, VaultScope::default(), name, value, note)
}

pub(crate) fn vault_create_entry_unique(
    config_dir: &Path,
    name: &str,
    value: &str,
    note: Option<&str>,
) -> Result<Value, VaultError> {
    let norm = vault_normalize_name(name).map_err(VaultError::BadInput)?;
    let trimmed_val = value.trim();
    if trimmed_val.is_empty() {
        return Err(VaultError::BadInput(
            "value is required (empty credentials are not stored)".to_owned(),
        ));
    }
    if trimmed_val.len() > MAX_VAULT_VALUE_BYTES {
        return Err(VaultError::BadInput(format!(
            "value exceeds {MAX_VAULT_VALUE_BYTES} bytes"
        )));
    }
    let key = load_or_create_key_file(&config_dir.join(".credentials_vault.key"))
        .map_err(VaultError::Internal)?;
    let ct = key
        .encrypt(trimmed_val.as_bytes())
        .map_err(VaultError::Internal)?;
    let hint = vault_hint(trimmed_val);
    let now = now_seconds();
    let note_clean = note
        .map(|n| n.trim().chars().take(200).collect::<String>())
        .unwrap_or_default();
    let store_path = config_dir.join("credentials_vault.json");

    let meta = update_json_file_atomic(&store_path, Value::Null, true, |current| {
        let mut root = match current {
            Value::Null => {
                let mut m = Map::new();
                m.insert("version".to_owned(), Value::from(VAULT_STORE_VERSION));
                m.insert("entries".to_owned(), Value::Object(Map::new()));
                m
            }
            Value::Object(m) if m.get("entries").is_some_and(Value::is_object) => m,
            _ => return Err("Invalid credential vault shape".to_owned()),
        };
        let entries = root
            .get_mut("entries")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| "Invalid credential vault shape".to_owned())?;
        if entries.contains_key(&norm) {
            return Err(format!("credential '{norm}' already exists"));
        }
        let mut row_obj = Map::new();
        row_obj.insert("created_at".to_owned(), Value::from(now));
        row_obj.insert("ct".to_owned(), Value::String(ct));
        row_obj.insert("hint".to_owned(), Value::String(hint));
        row_obj.insert("note".to_owned(), Value::String(note_clean));
        row_obj.insert("updated_at".to_owned(), Value::from(now));
        let meta = vault_meta(&norm, &row_obj);
        entries.insert(norm.clone(), Value::Object(row_obj));
        Ok((Some(Value::Object(root)), meta))
    })
    .map_err(|err| match err {
        JsonFileError::Io(e) | JsonFileError::Corrupt(e) | JsonFileError::Mutator(e) => {
            VaultError::Internal(e)
        }
    })?;
    Ok(meta)
}

pub(crate) fn vault_get_entry(config_dir: &Path, name: &str) -> Result<Option<String>, VaultError> {
    let norm = vault_normalize_name(name).map_err(VaultError::BadInput)?;
    use tofu_storage_client::{CredentialFiles, VaultReadError};

    match CredentialFiles::in_config_dir(config_dir).read_vault_entry(&norm) {
        Ok(secret) => Ok(secret),
        Err(VaultReadError::Key(_)) => Ok(None),
        Err(VaultReadError::Store(error)) => Err(VaultError::Internal(error.to_string())),
    }
}

pub(crate) fn vault_delete_entry(config_dir: &Path, name: &str) -> Result<bool, VaultError> {
    let Ok(norm) = vault_normalize_name(name) else {
        return Ok(false);
    };
    let store_path = config_dir.join("credentials_vault.json");
    if !store_path.exists() {
        return Ok(false);
    }
    let deleted = update_json_file_atomic(&store_path, Value::Null, true, |current| {
        let mut root = match current {
            Value::Null => return Ok((None, false)),
            Value::Object(m) if m.get("entries").is_some_and(Value::is_object) => m,
            _ => return Err("Invalid credential vault shape".to_owned()),
        };
        let entries = root
            .get_mut("entries")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| "Invalid credential vault shape".to_owned())?;
        if entries.remove(&norm).is_none() {
            return Ok((None, false));
        }
        Ok((Some(Value::Object(root)), true))
    })
    .map_err(|err| match err {
        JsonFileError::Io(e) | JsonFileError::Corrupt(e) | JsonFileError::Mutator(e) => {
            VaultError::Internal(e)
        }
    })?;
    Ok(deleted)
}

async fn load_or_create_key_file_async(key_path: PathBuf) -> Result<FernetKey, String> {
    crate::spawn_blocking(move || load_or_create_key_file(&key_path))
        .await
        .map_err(|err| format!("vault key task panicked: {err}"))?
}

fn parse_vault_list_text(text: &str) -> Vec<Value> {
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(entries) = root.get("entries").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut keys: Vec<&String> = entries.keys().collect();
    keys.sort();
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        if let Some(row) = entries.get(key).and_then(Value::as_object) {
            out.push(vault_meta(key, row));
        }
    }
    out
}

pub(crate) fn vault_list_entries_raw(config_dir: &Path) -> Vec<Value> {
    let store_path = config_dir.join("credentials_vault.json");
    let Ok(text) =
        read_regular_nofollow_to_string_bounded(&store_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    else {
        return Vec::new();
    };
    parse_vault_list_text(&text)
}

pub(crate) fn vault_set_entry_scoped(
    config_dir: &Path,
    scope: VaultScope<'_>,
    name: &str,
    value: &str,
    note: Option<&str>,
) -> Result<Value, VaultError> {
    let (store_path, key_path) =
        vault_paths_for_scope(config_dir, scope).map_err(VaultError::BadInput)?;
    let norm = vault_normalize_name(name).map_err(VaultError::BadInput)?;
    let trimmed_val = value.trim();
    if trimmed_val.is_empty() {
        return Err(VaultError::BadInput(
            "value is required (empty credentials are not stored)".to_owned(),
        ));
    }
    if trimmed_val.len() > MAX_VAULT_VALUE_BYTES {
        return Err(VaultError::BadInput(format!(
            "value exceeds {MAX_VAULT_VALUE_BYTES} bytes"
        )));
    }
    let key = load_or_create_key_file(&key_path).map_err(VaultError::Internal)?;
    let ct = key
        .encrypt(trimmed_val.as_bytes())
        .map_err(VaultError::Internal)?;
    let hint = vault_hint(trimmed_val);
    let now = now_seconds();
    let note_clean = note.map(|n| n.trim().chars().take(200).collect::<String>());
    let meta = update_json_file_atomic(&store_path, Value::Null, true, |current| {
        let mut root = match current {
            Value::Null => {
                let mut m = Map::new();
                m.insert("version".to_owned(), Value::from(VAULT_STORE_VERSION));
                m.insert("entries".to_owned(), Value::Object(Map::new()));
                m
            }
            Value::Object(m) if m.get("entries").is_some_and(Value::is_object) => m,
            _ => return Err("Invalid credential vault shape".to_owned()),
        };
        let entries = root
            .get_mut("entries")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| "Invalid credential vault shape".to_owned())?;
        let row = entries
            .entry(norm.clone())
            .or_insert_with(|| json!({ "created_at": now }));
        let row_obj = row
            .as_object_mut()
            .ok_or_else(|| "Invalid credential vault entry".to_owned())?;
        if !row_obj.contains_key("created_at") {
            row_obj.insert("created_at".to_owned(), Value::from(now));
        }
        row_obj.insert("ct".to_owned(), Value::String(ct));
        row_obj.insert("hint".to_owned(), Value::String(hint));
        if let Some(n) = note_clean {
            row_obj.insert("note".to_owned(), Value::String(n));
        } else {
            row_obj
                .entry("note".to_owned())
                .or_insert_with(|| Value::String(String::new()));
        }
        row_obj.insert("updated_at".to_owned(), Value::from(now));
        let meta = vault_meta(&norm, row_obj);
        Ok((Some(Value::Object(root)), meta))
    })
    .map_err(|err| match err {
        JsonFileError::Io(e) | JsonFileError::Corrupt(e) | JsonFileError::Mutator(e) => {
            VaultError::Internal(e)
        }
    })?;
    Ok(meta)
}

pub(crate) async fn vault_get_entry_async(
    config_dir: PathBuf,
    name: String,
) -> Result<Option<String>, VaultError> {
    crate::spawn_blocking(move || vault_get_entry(&config_dir, &name))
        .await
        .map_err(|err| VaultError::Internal(format!("vault read task failed: {err}")))?
}

pub(crate) async fn vault_set_entry_async(
    config_dir: PathBuf,
    name: String,
    value: String,
    note: Option<String>,
) -> Result<Value, VaultError> {
    crate::spawn_blocking(move || vault_set_entry(&config_dir, &name, &value, note.as_deref()))
        .await
        .map_err(|err| VaultError::Internal(format!("vault write task failed: {err}")))?
}

pub(crate) async fn vault_delete_entry_async(
    config_dir: PathBuf,
    name: String,
) -> Result<bool, VaultError> {
    crate::spawn_blocking(move || vault_delete_entry(&config_dir, &name))
        .await
        .map_err(|err| VaultError::Internal(format!("vault delete task failed: {err}")))?
}

// ── Bound Secret Envelope (`packages/tofu-front-rs/host/src/routes/fernet.rs`) ──────────────────

pub(crate) fn secret_hint(value: &str) -> String {
    let normalized = value.trim();
    if normalized.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() <= 8 {
        return "****".to_owned();
    }
    let hidden = (chars.len() - 8).min(40);
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}{}{tail}", "*".repeat(hidden))
}

fn load_secret_envelope_key(config_dir: &Path) -> Result<FernetKey, String> {
    if let Ok(env_key) = std::env::var("TOFU_SECRET_ENCRYPTION_KEY") {
        let trimmed = env_key.trim();
        if !trimmed.is_empty() {
            return FernetKey::from_b64(trimmed)
                .map_err(|_| "TOFU_SECRET_ENCRYPTION_KEY is not a valid Fernet key".to_owned());
        }
    }
    load_or_create_key_file(&config_dir.join(".secret_encryption.key"))
}

pub(crate) fn seal_bound_secret(
    config_dir: &Path,
    value: &str,
    purpose: &str,
    owner_user_id: i64,
    record_id: &str,
) -> Result<String, String> {
    let purpose = purpose.trim();
    let record_id = record_id.trim();
    if purpose.is_empty() || purpose.len() > 128 {
        return Err("secret purpose must be 1-128 characters".to_owned());
    }
    if record_id.is_empty() || record_id.len() > 256 {
        return Err("secret record_id must be 1-256 characters".to_owned());
    }
    if owner_user_id <= 0 {
        return Err("secret owner requires a positive user_id".to_owned());
    }
    let envelope = sort_json_value(&json!({
        "owner_user_id": owner_user_id,
        "purpose": purpose,
        "record_id": record_id,
        "value": value,
        "version": 1,
    }));
    let plaintext = serde_json::to_vec(&envelope).map_err(|e| e.to_string())?;
    let key = load_secret_envelope_key(config_dir)?;
    key.encrypt(&plaintext)
}

pub(crate) fn open_bound_secret(
    config_dir: &Path,
    ciphertext: &str,
    purpose: &str,
    owner_user_id: i64,
    record_id: &str,
) -> Result<String, String> {
    let purpose = purpose.trim();
    let record_id = record_id.trim();
    if purpose.is_empty() || purpose.len() > 128 {
        return Err("secret purpose must be 1-128 characters".to_owned());
    }
    if record_id.is_empty() || record_id.len() > 256 {
        return Err("secret record_id must be 1-256 characters".to_owned());
    }
    if owner_user_id <= 0 {
        return Err("secret owner requires a positive user_id".to_owned());
    }
    let key = load_secret_envelope_key(config_dir)?;
    let raw = key
        .decrypt(ciphertext)
        .map_err(|_| "stored secret could not be decrypted".to_owned())?;
    let text =
        String::from_utf8(raw).map_err(|_| "stored secret could not be decrypted".to_owned())?;
    let envelope: Value = serde_json::from_str(&text)
        .map_err(|_| "stored secret could not be decrypted".to_owned())?;
    let Some(obj) = envelope.as_object() else {
        return Err("stored secret ownership binding is invalid".to_owned());
    };
    if obj.get("version").and_then(Value::as_i64) != Some(1)
        || obj.get("purpose").and_then(Value::as_str) != Some(purpose)
        || obj.get("owner_user_id").and_then(Value::as_i64) != Some(owner_user_id)
        || obj.get("record_id").and_then(Value::as_str) != Some(record_id)
    {
        return Err("stored secret ownership binding is invalid".to_owned());
    }
    obj.get("value")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "stored secret payload is invalid".to_owned())
}

async fn load_secret_envelope_key_scoped_async(
    config_dir: &Path,
    tenant_id: Option<&str>,
    owner_user_id: i64,
) -> Result<FernetKey, String> {
    if tenant_id.is_none() {
        if let Ok(env_key) = std::env::var("TOFU_SECRET_ENCRYPTION_KEY") {
            let trimmed = env_key.trim();
            if !trimmed.is_empty() {
                return FernetKey::from_b64(trimmed).map_err(|_| {
                    "TOFU_SECRET_ENCRYPTION_KEY is not a valid Fernet key".to_owned()
                });
            }
        }
    }
    let key_path = secret_envelope_key_path_for_scope(config_dir, tenant_id, owner_user_id)?;
    load_or_create_key_file_async(key_path).await
}

pub(crate) async fn seal_bound_secret_scoped_async(
    config_dir: &Path,
    value: &str,
    purpose: &str,
    tenant_id: Option<&str>,
    owner_user_id: i64,
    record_id: &str,
) -> Result<String, String> {
    let purpose = purpose.trim();
    let record_id = record_id.trim();
    if purpose.is_empty() || purpose.len() > 128 {
        return Err("secret purpose must be 1-128 characters".to_owned());
    }
    if record_id.is_empty() || record_id.len() > 256 {
        return Err("secret record_id must be 1-256 characters".to_owned());
    }
    if owner_user_id <= 0 {
        return Err("secret owner requires a positive user_id".to_owned());
    }
    let normalized_tenant = match tenant_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => Some(validate_vault_tenant_segment(t)?),
        None => None,
    };
    let mut env_obj = Map::new();
    env_obj.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    env_obj.insert("purpose".to_owned(), Value::String(purpose.to_owned()));
    env_obj.insert("record_id".to_owned(), Value::String(record_id.to_owned()));
    if let Some(tid) = normalized_tenant {
        env_obj.insert("tenant_id".to_owned(), Value::String(tid.to_owned()));
    }
    env_obj.insert("value".to_owned(), Value::String(value.to_owned()));
    env_obj.insert("version".to_owned(), Value::from(1));
    let envelope = sort_json_value(&Value::Object(env_obj));
    let plaintext = serde_json::to_vec(&envelope).map_err(|e| e.to_string())?;
    let key =
        load_secret_envelope_key_scoped_async(config_dir, normalized_tenant, owner_user_id).await?;
    key.encrypt(&plaintext)
}

pub(crate) async fn open_bound_secret_scoped_async(
    config_dir: &Path,
    ciphertext: &str,
    purpose: &str,
    tenant_id: Option<&str>,
    owner_user_id: i64,
    record_id: &str,
) -> Result<String, String> {
    let purpose = purpose.trim();
    let record_id = record_id.trim();
    if purpose.is_empty() || purpose.len() > 128 {
        return Err("secret purpose must be 1-128 characters".to_owned());
    }
    if record_id.is_empty() || record_id.len() > 256 {
        return Err("secret record_id must be 1-256 characters".to_owned());
    }
    if owner_user_id <= 0 {
        return Err("secret owner requires a positive user_id".to_owned());
    }
    let normalized_tenant = match tenant_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => Some(validate_vault_tenant_segment(t)?),
        None => None,
    };
    let key =
        load_secret_envelope_key_scoped_async(config_dir, normalized_tenant, owner_user_id).await?;
    let raw = key
        .decrypt(ciphertext)
        .map_err(|_| "stored secret could not be decrypted".to_owned())?;
    let text =
        String::from_utf8(raw).map_err(|_| "stored secret could not be decrypted".to_owned())?;
    let envelope: Value = serde_json::from_str(&text)
        .map_err(|_| "stored secret could not be decrypted".to_owned())?;
    let Some(obj) = envelope.as_object() else {
        return Err("stored secret ownership binding is invalid".to_owned());
    };
    let tenant_matches = obj.get("tenant_id").and_then(Value::as_str) == normalized_tenant;
    if obj.get("version").and_then(Value::as_i64) != Some(1)
        || obj.get("purpose").and_then(Value::as_str) != Some(purpose)
        || obj.get("owner_user_id").and_then(Value::as_i64) != Some(owner_user_id)
        || obj.get("record_id").and_then(Value::as_str) != Some(record_id)
        || !tenant_matches
    {
        return Err("stored secret ownership binding is invalid".to_owned());
    }
    obj.get("value")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "stored secret payload is invalid".to_owned())
}

pub(crate) async fn seal_bound_secret_async(
    config_dir: &Path,
    value: &str,
    purpose: &str,
    owner_user_id: i64,
    record_id: &str,
) -> Result<String, String> {
    seal_bound_secret_scoped_async(config_dir, value, purpose, None, owner_user_id, record_id).await
}

pub(crate) async fn open_bound_secret_async(
    config_dir: &Path,
    ciphertext: &str,
    purpose: &str,
    owner_user_id: i64,
    record_id: &str,
) -> Result<String, String> {
    open_bound_secret_scoped_async(
        config_dir,
        ciphertext,
        purpose,
        None,
        owner_user_id,
        record_id,
    )
    .await
}

/// Touch `<config_dir>/model_routing_secrets.<uid>.stamp` so secret consumers
/// detect credential secret changes atomically.
pub(crate) fn mark_model_routing_secrets_changed(config_dir: &Path, owner_user_id: i64) {
    let stamp = config_dir.join(format!("model_routing_secrets.{owner_user_id}.stamp"));
    let _ = std::fs::create_dir_all(config_dir);
    let token = format!(
        "{}:{}\n",
        now_seconds(),
        random_hex(8).unwrap_or_else(|_| "0".to_owned())
    );
    let tmp = config_dir.join(format!(
        ".model_routing_secrets.{owner_user_id}.{}.tmp",
        std::process::id()
    ));
    if std::fs::write(&tmp, token.as_bytes()).is_ok() {
        let _ = std::fs::rename(&tmp, &stamp);
    }
}

/// Async non-blocking variant of [`mark_model_routing_secrets_changed`].
pub(crate) async fn mark_model_routing_secrets_changed_async(
    config_dir: &Path,
    owner_user_id: i64,
) {
    let stamp = config_dir.join(format!("model_routing_secrets.{owner_user_id}.stamp"));
    let _ = tokio::fs::create_dir_all(config_dir).await;
    let token = format!(
        "{}:{}\n",
        now_seconds(),
        random_hex(8).unwrap_or_else(|_| "0".to_owned())
    );
    let tmp = config_dir.join(format!(
        ".model_routing_secrets.{owner_user_id}.{}.tmp",
        std::process::id()
    ));
    if tokio::fs::write(&tmp, token.as_bytes()).await.is_ok() {
        let _ = tokio::fs::rename(&tmp, &stamp).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes128_matches_nist_fips_197_vector() {
        let key: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let pt: [u8; 16] = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let expected_ct: [u8; 16] = [
            0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4,
            0xc5, 0x5a,
        ];
        let aes = Aes128::new(&key);
        let ct = aes.encrypt_block(&pt);
        assert_eq!(ct, expected_ct);
        assert_eq!(aes.decrypt_block(&ct), pt);
    }

    #[test]
    fn fernet_matches_python_cryptography_vector_byte_for_byte() {
        let key_b64 = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        let py_tok = "gAAAAABlU_EAAAECAwQFBgcICQoLDA0ODzM4PNXGmd0_sSUlhN8a1epRinysUrc6hFplQiYiegbOltQY4Gqds3xJO_4zlU5fAR3VfuQQ9oyJN1Wvb6ZgKDs=";
        let fernet = FernetKey::from_b64(key_b64).expect("valid key");
        let iv: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let rust_tok = fernet.encrypt_with_parts(b"hello tofu fernet!", 1_700_000_000, &iv);
        assert_eq!(rust_tok, py_tok);
        let decrypted = fernet.decrypt(py_tok).expect("decrypt python token");
        assert_eq!(decrypted, b"hello tofu fernet!");
    }

    #[test]
    fn pbkdf2_matches_python_hashlib_vector() {
        let salt = hex::decode("00112233445566778899aabbccddeeff").unwrap();
        let dk = pbkdf2_hmac_sha256(b"s3cr3t-pass", &salt, 1000);
        assert_eq!(
            hex::encode(dk),
            "0c24c6afebb207674a8f58f55f23be1bb4f311a9a8d4149a8a0ad70ed29db3ae"
        );
    }

    #[test]
    fn vault_round_trip_and_bound_secret_envelope() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-fernet-test-{}-{}",
            std::process::id(),
            random_hex(6).unwrap()
        ));
        let meta = vault_set_entry(&dir, "GitHub_Token", "ghp_1234567890abcdef", Some("ci"))
            .ok()
            .unwrap();
        assert_eq!(meta["name"], "github_token");
        assert_eq!(meta["hint"], "ghp_\u{2026}cdef");
        assert_eq!(
            vault_get_entry(&dir, "github_token").ok().unwrap(),
            Some("ghp_1234567890abcdef".to_owned())
        );
        assert!(vault_delete_entry(&dir, "github_token").ok().unwrap());
        assert_eq!(vault_get_entry(&dir, "github_token").ok().unwrap(), None);

        let ct = seal_bound_secret(&dir, "sk-test-1234567890", "model_routing", 7, "cred_1")
            .expect("seal");
        assert_eq!(
            open_bound_secret(&dir, &ct, "model_routing", 7, "cred_1").expect("open"),
            "sk-test-1234567890"
        );
        assert!(open_bound_secret(&dir, &ct, "model_routing", 8, "cred_1").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bounded_nofollow_key_and_vault_list_reject_symlink_fifo_and_oversized() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // Missing key file is created with valid Fernet key.
        let created_path = tmp.path().join("fresh.key");
        let created = load_or_create_key_file(&created_path).expect("create fresh key");
        assert_eq!(
            created.decrypt(&created.encrypt(b"ok").unwrap()).unwrap(),
            b"ok"
        );

        // Normal key file loads via sync and async paths.
        let valid_b64 = FernetKey::generate_b64().expect("generate key");
        let normal_key = tmp.path().join("normal.key");
        std::fs::write(&normal_key, format!("{valid_b64}\n")).expect("write key");
        assert!(load_or_create_key_file(&normal_key).is_ok());
        assert!(load_or_create_key_file_async(normal_key.clone())
            .await
            .is_ok());

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) whitespace-padded valid key is rejected.
        let oversized_key = tmp.path().join("oversized.key");
        let pad = " ".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - valid_b64.len());
        std::fs::write(&oversized_key, format!("{valid_b64}{pad}")).expect("write oversized key");
        assert!(
            load_or_create_key_file(&oversized_key).is_err(),
            "oversized key file must be rejected"
        );
        assert!(
            load_or_create_key_file_async(oversized_key).await.is_err(),
            "oversized key file must be rejected async"
        );

        // Missing vault list returns empty; normal vault list parses; oversized returns empty.
        let cfg = tmp.path().join("cfg");
        std::fs::create_dir_all(&cfg).expect("mkdir cfg");
        assert!(vault_list_entries_raw(&cfg).is_empty());
        let vault_path = cfg.join("credentials_vault.json");
        let valid_vault = r#"{"version":1,"entries":{"alpha":{"hint":"a***z","note":"n"}}}"#;
        std::fs::write(&vault_path, valid_vault).expect("write vault");
        assert_eq!(vault_list_entries_raw(&cfg).len(), 1);
        let mut oversized_vault = valid_vault.as_bytes().to_vec();
        oversized_vault.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&vault_path, &oversized_vault).expect("write oversized vault");
        assert!(
            vault_list_entries_raw(&cfg).is_empty(),
            "oversized vault must be rejected"
        );
        std::fs::remove_file(&vault_path).expect("remove oversized vault");

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            use std::time::Duration;

            let link_key = tmp.path().join("link.key");
            std::os::unix::fs::symlink(&normal_key, &link_key).expect("symlink key");
            assert!(
                load_or_create_key_file(&link_key).is_err(),
                "symlink key must be rejected"
            );
            assert!(
                load_or_create_key_file_async(link_key).await.is_err(),
                "symlink key must be rejected async"
            );

            let dangling_target = tmp.path().join("does-not-exist.key");
            let dangling_key = tmp.path().join("dangling.key");
            std::os::unix::fs::symlink(&dangling_target, &dangling_key).expect("dangling key");
            assert!(
                load_or_create_key_file(&dangling_key).is_err(),
                "dangling symlink key must be rejected"
            );
            assert!(
                !dangling_target.exists(),
                "dangling symlink target must not be created"
            );

            let fifo_key = tmp.path().join("fifo.key");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_key)
                .status()
                .expect("mkfifo key");
            assert!(status.success());
            let fifo_bg = fifo_key.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(load_or_create_key_file(&fifo_bg).is_err());
            });
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(is_err) => assert!(is_err, "FIFO key must be rejected"),
                Err(_) => {
                    let _ = open(
                        &fifo_key,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    let _ = rx.recv_timeout(Duration::from_secs(1));
                    panic!("load_or_create_key_file blocked on FIFO");
                }
            }

            let fifo_async_bg = fifo_key.clone();
            let task =
                tokio::spawn(
                    async move { load_or_create_key_file_async(fifo_async_bg).await.is_err() },
                );
            match tokio::time::timeout(Duration::from_secs(1), task).await {
                Ok(Ok(is_err)) => assert!(is_err, "FIFO key async must be rejected"),
                Ok(Err(e)) => panic!("async key task panicked: {e}"),
                Err(_) => {
                    let _ = open(
                        &fifo_key,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    panic!("load_or_create_key_file_async blocked on FIFO");
                }
            }

            let outside_vault = tmp.path().join("outside-vault.json");
            std::fs::write(&outside_vault, valid_vault).expect("write outside vault");
            std::os::unix::fs::symlink(&outside_vault, &vault_path).expect("symlink vault");
            assert!(
                vault_list_entries_raw(&cfg).is_empty(),
                "symlink vault must be rejected"
            );
            std::fs::remove_file(&vault_path).expect("remove symlink vault");

            let status = std::process::Command::new("mkfifo")
                .arg(&vault_path)
                .status()
                .expect("mkfifo vault");
            assert!(status.success());
            let cfg_bg = cfg.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(vault_list_entries_raw(&cfg_bg).is_empty());
            });
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(is_empty) => assert!(is_empty, "FIFO vault must be rejected"),
                Err(_) => {
                    let _ = open(
                        &vault_path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    let _ = rx.recv_timeout(Duration::from_secs(1));
                    panic!("vault_list_entries_raw blocked on FIFO");
                }
            }
        }
    }
}
