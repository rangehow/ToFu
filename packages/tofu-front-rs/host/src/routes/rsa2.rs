//! Pure safe-Rust RSA PKCS#1 v1.5 + SHA-256 (Alipay `RSA2`) signature
//! verification and signing with zero extra Cargo dependencies.
//!
//! Supports PEM-encoded SPKI (`BEGIN PUBLIC KEY`), PKCS#1 public
//! (`BEGIN RSA PUBLIC KEY`), PKCS#8 private (`BEGIN PRIVATE KEY`), and
//! PKCS#1 private (`BEGIN RSA PRIVATE KEY`) keys.

use sha2::{Digest, Sha256};

/// DER DigestInfo prefix for SHA-256 per RFC 8017 §9.2.
const SHA256_DIGEST_INFO_PREFIX: [u8; 19] = [
    0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05,
    0x00, 0x04, 0x20,
];

/// OID 1.2.840.113549.1.1.1 (rsaEncryption).
const RSA_OID: [u8; 9] = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

// ── Minimal base64 (standard, RFC 4648) ───────────────────────────────

pub(crate) fn base64_decode_strict(input: &str) -> Result<Vec<u8>, String> {
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return Err("invalid base64 length".to_owned());
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let a = b64_val(chunk[0]).ok_or_else(|| "invalid base64 byte".to_owned())?;
        let b = b64_val(chunk[1]).ok_or_else(|| "invalid base64 byte".to_owned())?;
        let pad_c = chunk[2] == b'=';
        let pad_d = chunk[3] == b'=';
        if (pad_c || pad_d) && !is_last {
            return Err("invalid base64 padding".to_owned());
        }
        if pad_c && !pad_d {
            return Err("invalid base64 padding".to_owned());
        }
        out.push((a << 2) | (b >> 4));
        if !pad_c {
            let c = b64_val(chunk[2]).ok_or_else(|| "invalid base64 byte".to_owned())?;
            out.push((b << 4) | (c >> 2));
            if !pad_d {
                let d = b64_val(chunk[3]).ok_or_else(|| "invalid base64 byte".to_owned())?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

pub(crate) fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = if chunk.len() > 1 {
            chunk[1] as usize
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            chunk[2] as usize
        } else {
            0
        };
        out.push(TABLE[b0 >> 2] as char);
        out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[b2 & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn pem_to_der(pem: &str) -> Result<Vec<u8>, String> {
    let mut body = String::new();
    let mut in_block = false;
    let mut saw_header = false;
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("-----BEGIN ") && trimmed.ends_with("-----") {
            in_block = true;
            saw_header = true;
            continue;
        }
        if trimmed.starts_with("-----END ") && trimmed.ends_with("-----") {
            break;
        }
        if in_block {
            body.push_str(trimmed);
        }
    }
    if !saw_header {
        // Also accept bare base64 DER if no PEM markers were supplied.
        let cleaned: String = pem.chars().filter(|c| !c.is_whitespace()).collect();
        return base64_decode_strict(&cleaned);
    }
    base64_decode_strict(&body)
}

// ── Minimal ASN.1 DER reader ──────────────────────────────────────────

struct DerReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> DerReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_tlv(&mut self) -> Result<(u8, &'a [u8]), String> {
        if self.pos >= self.data.len() {
            return Err("unexpected EOF in DER".to_owned());
        }
        let tag = self.data[self.pos];
        self.pos += 1;
        if self.pos >= self.data.len() {
            return Err("unexpected EOF in DER length".to_owned());
        }
        let first_len = self.data[self.pos];
        self.pos += 1;
        let len = if first_len & 0x80 == 0 {
            first_len as usize
        } else {
            let num_bytes = (first_len & 0x7f) as usize;
            if num_bytes == 0 || num_bytes > 4 || self.pos + num_bytes > self.data.len() {
                return Err("invalid DER length".to_owned());
            }
            let mut l = 0usize;
            for &b in &self.data[self.pos..self.pos + num_bytes] {
                l = (l << 8) | (b as usize);
            }
            self.pos += num_bytes;
            l
        };
        if self.pos + len > self.data.len() {
            return Err("DER value truncated".to_owned());
        }
        let slice = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok((tag, slice))
    }

    fn read_sequence(&mut self) -> Result<DerReader<'a>, String> {
        let (tag, body) = self.read_tlv()?;
        if tag != 0x30 {
            return Err(format!("expected DER SEQUENCE (0x30), got 0x{tag:02x}"));
        }
        Ok(DerReader::new(body))
    }

    fn read_integer_be(&mut self) -> Result<&'a [u8], String> {
        let (tag, body) = self.read_tlv()?;
        if tag != 0x02 || body.is_empty() {
            return Err("expected DER INTEGER".to_owned());
        }
        let mut s = body;
        while s.len() > 1 && s[0] == 0 {
            s = &s[1..];
        }
        Ok(s)
    }

    fn read_oid(&mut self) -> Result<&'a [u8], String> {
        let (tag, body) = self.read_tlv()?;
        if tag != 0x06 {
            return Err("expected DER OID".to_owned());
        }
        Ok(body)
    }

    fn read_bit_string(&mut self) -> Result<&'a [u8], String> {
        let (tag, body) = self.read_tlv()?;
        if tag != 0x03 || body.is_empty() || body[0] != 0 {
            return Err("expected DER BIT STRING".to_owned());
        }
        Ok(&body[1..])
    }

    fn read_octet_string(&mut self) -> Result<&'a [u8], String> {
        let (tag, body) = self.read_tlv()?;
        if tag != 0x04 {
            return Err("expected DER OCTET STRING".to_owned());
        }
        Ok(body)
    }
}

fn parse_rsa_public_key(pem: &str) -> Result<(BigUint, BigUint, usize), String> {
    let der = pem_to_der(pem)?;
    let mut outer = DerReader::new(&der).read_sequence()?;
    let peek = outer.data.get(outer.pos).copied();
    let (n_bytes, e_bytes) = if peek == Some(0x30) {
        // SPKI: SEQUENCE { AlgorithmIdentifier, BIT STRING { RSAPublicKey } }
        let mut alg = outer.read_sequence()?;
        let oid = alg.read_oid()?;
        if oid != RSA_OID {
            return Err("public key is not RSA".to_owned());
        }
        let inner_bytes = outer.read_bit_string()?;
        let mut pub_seq = DerReader::new(inner_bytes).read_sequence()?;
        (pub_seq.read_integer_be()?, pub_seq.read_integer_be()?)
    } else {
        // PKCS#1 RSAPublicKey: SEQUENCE { n, e }
        (outer.read_integer_be()?, outer.read_integer_be()?)
    };
    if n_bytes.len() < 64 {
        return Err("RSA modulus too short".to_owned());
    }
    Ok((
        BigUint::from_be_bytes(n_bytes),
        BigUint::from_be_bytes(e_bytes),
        n_bytes.len(),
    ))
}

fn parse_rsa_private_key(pem: &str) -> Result<(BigUint, BigUint, usize), String> {
    let der = pem_to_der(pem)?;
    let mut outer = DerReader::new(&der).read_sequence()?;
    let _version = outer.read_integer_be()?;
    let peek = outer.data.get(outer.pos).copied();
    let (n_bytes, d_bytes) = if peek == Some(0x30) {
        // PKCS#8 PrivateKeyInfo: SEQUENCE { version, AlgorithmIdentifier, OCTET STRING { RSAPrivateKey } }
        let mut alg = outer.read_sequence()?;
        let oid = alg.read_oid()?;
        if oid != RSA_OID {
            return Err("private key is not RSA".to_owned());
        }
        let inner = outer.read_octet_string()?;
        let mut priv_seq = DerReader::new(inner).read_sequence()?;
        let _inner_ver = priv_seq.read_integer_be()?;
        let n = priv_seq.read_integer_be()?;
        let _e = priv_seq.read_integer_be()?;
        let d = priv_seq.read_integer_be()?;
        (n, d)
    } else {
        // PKCS#1 RSAPrivateKey: SEQUENCE { version, n, e, d, ... }
        let n = outer.read_integer_be()?;
        let _e = outer.read_integer_be()?;
        let d = outer.read_integer_be()?;
        (n, d)
    };
    if n_bytes.len() < 64 {
        return Err("RSA modulus too short".to_owned());
    }
    Ok((
        BigUint::from_be_bytes(n_bytes),
        BigUint::from_be_bytes(d_bytes),
        n_bytes.len(),
    ))
}

// ── Minimal base-2^32 unsigned BigUint (safe Rust) ────────────────────

#[derive(Clone, Debug, Eq, PartialEq)]
struct BigUint {
    /// Little-endian 32-bit limbs, no trailing zeros.
    limbs: Vec<u32>,
}

impl BigUint {
    fn zero() -> Self {
        Self { limbs: Vec::new() }
    }

    fn one() -> Self {
        Self { limbs: vec![1] }
    }

    fn normalize(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    fn from_be_bytes(bytes: &[u8]) -> Self {
        let mut limbs = Vec::with_capacity(bytes.len().div_ceil(4));
        let mut idx = bytes.len();
        while idx > 0 {
            let start = idx.saturating_sub(4);
            let mut word = 0u32;
            for &b in &bytes[start..idx] {
                word = (word << 8) | (b as u32);
            }
            limbs.push(word);
            idx = start;
        }
        let mut out = Self { limbs };
        out.normalize();
        out
    }

    fn to_be_bytes_padded(&self, width: usize) -> Vec<u8> {
        let mut out = vec![0u8; width];
        let mut pos = width;
        for &limb in &self.limbs {
            for shift in [0u32, 8, 16, 24] {
                if pos == 0 {
                    return out;
                }
                pos -= 1;
                out[pos] = ((limb >> shift) & 0xff) as u8;
            }
        }
        out
    }

    fn bit_len(&self) -> usize {
        let Some(&top) = self.limbs.last() else {
            return 0;
        };
        (self.limbs.len() - 1) * 32 + (32 - top.leading_zeros() as usize)
    }

    fn bit(&self, i: usize) -> bool {
        let limb_idx = i / 32;
        if limb_idx >= self.limbs.len() {
            return false;
        }
        ((self.limbs[limb_idx] >> (i % 32)) & 1) != 0
    }

    fn cmp_mag(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match self.limbs.len().cmp(&other.limbs.len()) {
            Ordering::Equal => {
                for i in (0..self.limbs.len()).rev() {
                    match self.limbs[i].cmp(&other.limbs[i]) {
                        Ordering::Equal => continue,
                        ord => return ord,
                    }
                }
                Ordering::Equal
            }
            ord => ord,
        }
    }

    fn sub_in_place(&mut self, other: &Self) {
        let mut borrow: u64 = 0;
        for i in 0..self.limbs.len() {
            let a = self.limbs[i] as u64;
            let b = other.limbs.get(i).copied().unwrap_or(0) as u64 + borrow;
            if a >= b {
                self.limbs[i] = (a - b) as u32;
                borrow = 0;
            } else {
                self.limbs[i] = ((1u64 << 32) + a - b) as u32;
                borrow = 1;
            }
        }
        self.normalize();
    }

    fn shl1_in_place(&mut self) {
        let mut carry = 0u32;
        for limb in &mut self.limbs {
            let next_carry = *limb >> 31;
            *limb = (*limb << 1) | carry;
            carry = next_carry;
        }
        if carry != 0 {
            self.limbs.push(carry);
        }
    }

    fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::zero();
        }
        let mut res = vec![0u32; self.limbs.len() + other.limbs.len()];
        for (i, &a) in self.limbs.iter().enumerate() {
            let mut carry: u64 = 0;
            let a64 = a as u64;
            for (j, &b) in other.limbs.iter().enumerate() {
                let prod = a64 * (b as u64) + (res[i + j] as u64) + carry;
                res[i + j] = prod as u32;
                carry = prod >> 32;
            }
            res[i + other.limbs.len()] = carry as u32;
        }
        let mut out = Self { limbs: res };
        out.normalize();
        out
    }

    fn rem(&self, modulus: &Self) -> Self {
        if self.cmp_mag(modulus) == std::cmp::Ordering::Less {
            return self.clone();
        }
        let mut r = Self::zero();
        let bits = self.bit_len();
        for i in (0..bits).rev() {
            r.shl1_in_place();
            if self.bit(i) {
                if r.limbs.is_empty() {
                    r.limbs.push(1);
                } else {
                    r.limbs[0] |= 1;
                }
            }
            if r.cmp_mag(modulus) != std::cmp::Ordering::Less {
                r.sub_in_place(modulus);
            }
        }
        r
    }

    fn modpow(&self, exp: &Self, modulus: &Self) -> Self {
        let mut result = Self::one().rem(modulus);
        let mut base = self.rem(modulus);
        let bits = exp.bit_len();
        for i in 0..bits {
            if exp.bit(i) {
                result = result.mul(&base).rem(modulus);
            }
            base = base.mul(&base).rem(modulus);
        }
        result
    }
}

fn emsa_pkcs1_v15_sha256(message: &[u8], em_len: usize) -> Result<Vec<u8>, String> {
    let digest = Sha256::digest(message);
    let t_len = SHA256_DIGEST_INFO_PREFIX.len() + digest.len();
    if em_len < t_len + 11 {
        return Err("intended encoded message length too short".to_owned());
    }
    let ps_len = em_len - t_len - 3;
    let mut em = Vec::with_capacity(em_len);
    em.push(0x00);
    em.push(0x01);
    em.resize(2 + ps_len, 0xff);
    em.push(0x00);
    em.extend_from_slice(&SHA256_DIGEST_INFO_PREFIX);
    em.extend_from_slice(&digest);
    Ok(em)
}

/// Verify an Alipay `RSA2` (RSASSA-PKCS1-v1_5 + SHA-256) Base64 signature.
pub(crate) fn verify_rsa2_pkcs1v15_sha256(
    sign_b64: &str,
    message: &[u8],
    public_key_pem: &str,
) -> bool {
    let Ok((n, e, k)) = parse_rsa_public_key(public_key_pem) else {
        return false;
    };
    let Ok(sig_bytes) = base64_decode_strict(sign_b64) else {
        return false;
    };
    if sig_bytes.len() != k {
        return false;
    }
    let s = BigUint::from_be_bytes(&sig_bytes);
    if s.cmp_mag(&n) != std::cmp::Ordering::Less {
        return false;
    }
    let m = s.modpow(&e, &n);
    let em = m.to_be_bytes_padded(k);
    let Ok(expected) = emsa_pkcs1_v15_sha256(message, k) else {
        return false;
    };
    // Constant-time comparison.
    if em.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in em.iter().zip(expected.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Sign a payload with Alipay `RSA2` (RSASSA-PKCS1-v1_5 + SHA-256) and return Base64.
pub(crate) fn sign_rsa2_pkcs1v15_sha256(
    message: &[u8],
    private_key_pem: &str,
) -> Result<String, String> {
    let (n, d, k) = parse_rsa_private_key(private_key_pem)?;
    let em = emsa_pkcs1_v15_sha256(message, k)?;
    let m = BigUint::from_be_bytes(&em);
    let s = m.modpow(&d, &n);
    let sig = s.to_be_bytes_padded(k);
    Ok(base64_encode(&sig))
}
