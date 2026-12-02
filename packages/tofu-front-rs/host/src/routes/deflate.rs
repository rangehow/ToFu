//! Pure safe-Rust RFC 1951 DEFLATE, RFC 1952 gzip, and RFC 1950 zlib decoder
//! with bounded output cap (`unsafe_code = "forbid"`, zero new Cargo crates).
//!
//! Used by `routes/paper.rs` for retained `document.synctex.gz` and PDF
//! `FlateDecode` stream decompression on `/api/v4/paper/builds/{doc}/{build}/{location,location/inverse,layout}`.

const MAX_BITS: usize = 15;

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u32,
    bits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
        }
    }

    fn ensure(&mut self, n: u32) -> Result<(), String> {
        while self.bits < n {
            if self.pos >= self.data.len() {
                return Err("unexpected EOF in deflate stream".to_owned());
            }
            self.buf |= u32::from(self.data[self.pos]) << self.bits;
            self.pos += 1;
            self.bits += 8;
        }
        Ok(())
    }

    fn read_bits(&mut self, n: u32) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        self.ensure(n)?;
        let val = self.buf & ((1u32 << n) - 1);
        self.buf >>= n;
        self.bits -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop_bits = self.bits & 7;
        self.buf >>= drop_bits;
        self.bits -= drop_bits;
    }

    fn read_u16_le(&mut self) -> Result<u16, String> {
        self.align_byte();
        let lo = self.read_bits(8)? as u16;
        let hi = self.read_bits(8)? as u16;
        Ok(lo | (hi << 8))
    }

    fn read_aligned_bytes(&mut self, len: usize) -> Result<Vec<u8>, String> {
        self.align_byte();
        let mut out = Vec::with_capacity(len);
        while out.len() < len && self.bits >= 8 {
            out.push((self.buf & 0xff) as u8);
            self.buf >>= 8;
            self.bits -= 8;
        }
        let rem = len - out.len();
        if rem > 0 {
            if self.pos + rem > self.data.len() {
                return Err("unexpected EOF in stored deflate block".to_owned());
            }
            out.extend_from_slice(&self.data[self.pos..self.pos + rem]);
            self.pos += rem;
        }
        Ok(out)
    }
}

struct Huffman {
    counts: [u16; MAX_BITS + 1],
    symbols: Vec<u16>,
}

impl Huffman {
    fn from_lengths(lengths: &[u8]) -> Result<Self, String> {
        let mut counts = [0u16; MAX_BITS + 1];
        for &len in lengths {
            let l = usize::from(len);
            if l > MAX_BITS {
                return Err("huffman code length exceeds 15".to_owned());
            }
            if l > 0 {
                counts[l] = counts[l]
                    .checked_add(1)
                    .ok_or_else(|| "huffman table overflow".to_owned())?;
            }
        }
        let mut offsets = [0u16; MAX_BITS + 1];
        let mut total = 0u16;
        for bits in 1..=MAX_BITS {
            offsets[bits] = total;
            total = total
                .checked_add(counts[bits])
                .ok_or_else(|| "huffman symbol count overflow".to_owned())?;
        }
        let mut symbols = vec![0u16; usize::from(total)];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 {
                let l = usize::from(len);
                let idx = usize::from(offsets[l]);
                symbols[idx] = sym as u16;
                offsets[l] += 1;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16, String> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..=MAX_BITS {
            code |= reader.read_bits(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                let sym_idx = (index + (code - first)) as usize;
                return self
                    .symbols
                    .get(sym_idx)
                    .copied()
                    .ok_or_else(|| "invalid huffman symbol".to_owned());
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("invalid huffman code".to_owned())
    }
}

fn fixed_tables() -> (Huffman, Huffman) {
    let mut lit_lengths = [0u8; 288];
    for len in &mut lit_lengths[0..144] {
        *len = 8;
    }
    for len in &mut lit_lengths[144..256] {
        *len = 9;
    }
    for len in &mut lit_lengths[256..280] {
        *len = 7;
    }
    for len in &mut lit_lengths[280..288] {
        *len = 8;
    }
    let dist_lengths = [5u8; 32];
    (
        Huffman::from_lengths(&lit_lengths).expect("fixed lit table"),
        Huffman::from_lengths(&dist_lengths).expect("fixed dist table"),
    )
}

fn read_dynamic_tables(reader: &mut BitReader<'_>) -> Result<(Huffman, Huffman), String> {
    let hlit = (reader.read_bits(5)? + 257) as usize;
    let hdist = (reader.read_bits(5)? + 1) as usize;
    let hclen = (reader.read_bits(4)? + 4) as usize;
    if hlit > 286 || hdist > 30 {
        return Err("invalid dynamic huffman header".to_owned());
    }
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut code_lengths = [0u8; 19];
    for &idx in ORDER.iter().take(hclen) {
        code_lengths[idx] = reader.read_bits(3)? as u8;
    }
    let code_tree = Huffman::from_lengths(&code_lengths)?;
    let total = hlit + hdist;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = code_tree.decode(reader)?;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let prev = *lengths
                    .last()
                    .ok_or_else(|| "repeat code with no previous length".to_owned())?;
                let repeat = (reader.read_bits(2)? + 3) as usize;
                for _ in 0..repeat {
                    if lengths.len() >= total {
                        return Err("huffman length repeat overflow".to_owned());
                    }
                    lengths.push(prev);
                }
            }
            17 => {
                let repeat = (reader.read_bits(3)? + 3) as usize;
                for _ in 0..repeat {
                    if lengths.len() >= total {
                        return Err("huffman zero repeat overflow".to_owned());
                    }
                    lengths.push(0);
                }
            }
            18 => {
                let repeat = (reader.read_bits(7)? + 11) as usize;
                for _ in 0..repeat {
                    if lengths.len() >= total {
                        return Err("huffman zero repeat overflow".to_owned());
                    }
                    lengths.push(0);
                }
            }
            _ => return Err("invalid code length symbol".to_owned()),
        }
    }
    let lit = Huffman::from_lengths(&lengths[..hlit])?;
    let dist = Huffman::from_lengths(&lengths[hlit..])?;
    Ok((lit, dist))
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u32; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn inflate_raw_internal(data: &[u8], max_output: usize) -> Result<(Vec<u8>, usize), String> {
    let mut reader = BitReader::new(data);
    let mut out = Vec::new();
    loop {
        let bfinal = reader.read_bits(1)?;
        let btype = reader.read_bits(2)?;
        match btype {
            0 => {
                let len = reader.read_u16_le()?;
                let nlen = reader.read_u16_le()?;
                if len != !nlen {
                    return Err("stored deflate block length mismatch".to_owned());
                }
                let len = usize::from(len);
                if out.len().saturating_add(len) > max_output {
                    return Err("deflate output limit exceeded".to_owned());
                }
                let chunk = reader.read_aligned_bytes(len)?;
                out.extend_from_slice(&chunk);
            }
            1 | 2 => {
                let (lit_tree, dist_tree) = if btype == 1 {
                    fixed_tables()
                } else {
                    read_dynamic_tables(&mut reader)?
                };
                loop {
                    let sym = lit_tree.decode(&mut reader)?;
                    if sym < 256 {
                        if out.len() >= max_output {
                            return Err("deflate output limit exceeded".to_owned());
                        }
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let len_idx = usize::from(sym - 257);
                        if len_idx >= LEN_BASE.len() {
                            return Err("invalid deflate length symbol".to_owned());
                        }
                        let length = usize::from(LEN_BASE[len_idx])
                            + reader.read_bits(LEN_EXTRA[len_idx])? as usize;
                        let dist_sym = usize::from(dist_tree.decode(&mut reader)?);
                        if dist_sym >= DIST_BASE.len() {
                            return Err("invalid deflate distance symbol".to_owned());
                        }
                        let dist = usize::from(DIST_BASE[dist_sym])
                            + reader.read_bits(DIST_EXTRA[dist_sym])? as usize;
                        if dist == 0 || dist > out.len() {
                            return Err("invalid deflate back-reference distance".to_owned());
                        }
                        if out.len().saturating_add(length) > max_output {
                            return Err("deflate output limit exceeded".to_owned());
                        }
                        for _ in 0..length {
                            let b = out[out.len() - dist];
                            out.push(b);
                        }
                    }
                }
            }
            _ => return Err("reserved deflate block type".to_owned()),
        }
        if bfinal != 0 {
            break;
        }
    }
    reader.align_byte();
    let consumed = reader.pos - (reader.bits as usize / 8);
    Ok((out, consumed))
}

pub(crate) fn inflate_raw(data: &[u8], max_output: usize) -> Result<Vec<u8>, String> {
    let (out, _consumed) = inflate_raw_internal(data, max_output)?;
    Ok(out)
}

pub(crate) fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320u32 & mask);
        }
    }
    !crc
}

pub(crate) fn gunzip_bytes(data: &[u8], max_output: usize) -> Result<Vec<u8>, String> {
    if data.len() < 18 || data[0] != 0x1f || data[1] != 0x8b || data[2] != 8 {
        return Err("not a valid gzip stream".to_owned());
    }
    let flg = data[3];
    let mut idx = 10usize;
    if (flg & 0x04) != 0 {
        if idx + 2 > data.len() {
            return Err("truncated gzip FEXTRA".to_owned());
        }
        let xlen = u16::from_le_bytes([data[idx], data[idx + 1]]) as usize;
        idx += 2 + xlen;
    }
    if (flg & 0x08) != 0 {
        while idx < data.len() && data[idx] != 0 {
            idx += 1;
        }
        idx += 1;
    }
    if (flg & 0x10) != 0 {
        while idx < data.len() && data[idx] != 0 {
            idx += 1;
        }
        idx += 1;
    }
    if (flg & 0x02) != 0 {
        idx += 2;
    }
    if idx + 8 > data.len() {
        return Err("truncated gzip header".to_owned());
    }
    let (out, consumed) = inflate_raw_internal(&data[idx..], max_output)?;
    let trailer_idx = idx + consumed;
    if trailer_idx + 8 > data.len() {
        return Err("truncated gzip trailer".to_owned());
    }
    let expected_crc = u32::from_le_bytes([
        data[trailer_idx],
        data[trailer_idx + 1],
        data[trailer_idx + 2],
        data[trailer_idx + 3],
    ]);
    let expected_isize = u32::from_le_bytes([
        data[trailer_idx + 4],
        data[trailer_idx + 5],
        data[trailer_idx + 6],
        data[trailer_idx + 7],
    ]);
    if crc32_ieee(&out) != expected_crc || (out.len() as u32) != expected_isize {
        return Err("gzip checksum mismatch".to_owned());
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) fn zlib_decompress(data: &[u8], max_output: usize) -> Result<Vec<u8>, String> {
    if data.len() < 6 {
        return Err("truncated zlib stream".to_owned());
    }
    let cmf = data[0];
    let flg = data[1];
    if (cmf & 0x0f) != 8 || ((u16::from(cmf) << 8) | u16::from(flg)) % 31 != 0 {
        return Err("invalid zlib header".to_owned());
    }
    let mut idx = 2usize;
    if (flg & 0x20) != 0 {
        if data.len() < 10 {
            return Err("truncated zlib dict header".to_owned());
        }
        idx = 6;
    }
    let (out, _consumed) = inflate_raw_internal(&data[idx..], max_output)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gunzip_and_zlib_match_python_vectors() {
        let expected = b"SyncTeX Version:1\nInput:1:main.tex\n".repeat(12);
        let gz = hex::decode(
            "1f8b0800ebad0f6b02ff0baecc4b0e498d50084b2d2acecccfb332e4f2cc2b282db132b4ca4dccccd32b49ade00a1e5532b04a00ddda0eefa4010000",
        )
        .unwrap();
        let zl = hex::decode(
            "789c0baecc4b0e498d50084b2d2acecccfb332e4f2cc2b282db132b4ca4dccccd32b49ade00a1e5532b04a0029c59091",
        )
        .unwrap();
        assert_eq!(gunzip_bytes(&gz, 1024 * 1024).unwrap(), expected);
        assert_eq!(zlib_decompress(&zl, 1024 * 1024).unwrap(), expected);
    }
}
