//! Source archives as miniwdl writes and reads them with Python's `zipfile`,
//! `tarfile` and `shutil.unpack_archive`: zip files with the files stored
//! uncompressed and dated 1980-01-01, tar files in the PAX format with no
//! owners or times, and zip files from anywhere (stored or deflated) to unpack.

/// The CRC-32 of zip files.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = Crc32::default();
    crc.update(data);
    crc.value()
}

/// A CRC-32 of data that comes a piece at a time.
struct Crc32(u32);

impl Default for Crc32 {
    fn default() -> Crc32 {
        Crc32(!0)
    }
}

impl Crc32 {
    fn update(&mut self, data: &[u8]) {
        static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
        let table = TABLE.get_or_init(|| {
            let mut table = [0u32; 256];
            for (i, entry) in table.iter_mut().enumerate() {
                let mut c = i as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        0xedb8_8320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                }
                *entry = c;
            }
            table
        });
        let mut crc = self.0;
        for &b in data {
            crc = table[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
        }
        self.0 = crc;
    }

    fn value(&self) -> u32 {
        !self.0
    }
}

/// A file name as zip files encode it: ASCII, or else UTF-8 with the flag
/// that says so.
fn zip_name(name: &str) -> (&[u8], u16) {
    (name.as_bytes(), if name.is_ascii() { 0 } else { 0x800 })
}

/// A zip file of these files, in this order, as Python's `zipfile` writes
/// each one with `ZipFile.open(ZipInfo(name), "w")`: stored, dated
/// 1980-01-01 00:00, made on Unix with permissions 0600.
pub fn write_zip(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    // (1980-01-01 00:00:00)
    const DOSDATE: u16 = 1 << 5 | 1;
    const DOSTIME: u16 = 0;
    const VERSION: u8 = 20;
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let (name, flags) = zip_name(name);
        let crc = crc32(data);
        let size = data.len() as u32;
        let offset = out.len() as u32;
        out.extend(b"PK\x03\x04");
        out.extend([VERSION, 0]);
        for v in [flags, 0, DOSTIME, DOSDATE] {
            out.extend(v.to_le_bytes());
        }
        for v in [crc, size, size] {
            out.extend(v.to_le_bytes());
        }
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(name);
        out.extend(data);

        central.extend(b"PK\x01\x02");
        // made by version 2.0 on Unix (3), needing version 2.0
        central.extend([VERSION, 3, VERSION, 0]);
        for v in [flags, 0, DOSTIME, DOSDATE] {
            central.extend(v.to_le_bytes());
        }
        for v in [crc, size, size] {
            central.extend(v.to_le_bytes());
        }
        // name, extra field and comment lengths, disk, internal attributes
        for v in [name.len() as u16, 0, 0, 0, 0] {
            central.extend(v.to_le_bytes());
        }
        central.extend((0o600u32 << 16).to_le_bytes());
        central.extend(offset.to_le_bytes());
        central.extend(name);
    }
    let central_offset = out.len() as u32;
    let count = files.len() as u16;
    out.extend(&central);
    out.extend(b"PK\x05\x06");
    for v in [0, 0, count, count] {
        out.extend(v.to_le_bytes());
    }
    out.extend((central.len() as u32).to_le_bytes());
    out.extend(central_offset.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

const BLOCK: usize = 512;
const RECORD: usize = 20 * BLOCK;

/// A string field of a tar header: encoded, cut to the length, padded with
/// NULs (`tarfile.stn`).
fn tar_str(out: &mut Vec<u8>, s: &[u8], len: usize) {
    let s = &s[..s.len().min(len)];
    out.extend(s);
    out.extend(std::iter::repeat_n(0u8, len - s.len()));
}

/// A number field of a tar header: octal digits and a NUL (`tarfile.itn`).
fn tar_num(out: &mut Vec<u8>, n: u64, len: usize) {
    out.extend(format!("{n:0width$o}", width = len - 1).as_bytes());
    out.push(0);
}

/// A ustar header (`TarInfo._create_header`), for a regular file or a PAX
/// extended header (type `x`), with no owner, time or device.
fn tar_header(name: &[u8], mode: u64, size: u64, kind: u8) -> Vec<u8> {
    let mut h = Vec::with_capacity(BLOCK);
    tar_str(&mut h, name, 100);
    tar_num(&mut h, mode, 8);
    tar_num(&mut h, 0, 8); // uid
    tar_num(&mut h, 0, 8); // gid
    tar_num(&mut h, size, 12);
    tar_num(&mut h, 0, 12); // mtime
    h.extend(b"        "); // checksum, below
    h.push(kind);
    tar_str(&mut h, b"", 100); // linkname
    h.extend(b"ustar\x0000");
    tar_str(&mut h, b"", 32); // uname
    tar_str(&mut h, b"", 32); // gname
    tar_str(&mut h, b"", 8); // devmajor
    tar_str(&mut h, b"", 8); // devminor
    tar_str(&mut h, b"", 155); // prefix
    h.resize(BLOCK, 0);
    let sum: u32 = 256
        + h[..148]
            .iter()
            .chain(&h[156..])
            .map(|&b| u32::from(b))
            .sum::<u32>();
    h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    h
}

/// Data padded with NULs to whole blocks.
fn tar_payload(out: &mut Vec<u8>, data: &[u8]) {
    out.extend(data);
    let rem = data.len() % BLOCK;
    if rem > 0 {
        out.extend(std::iter::repeat_n(0u8, BLOCK - rem));
    }
}

/// A tar file of these files, in this order, as Python's `tarfile` writes each
/// one with `TarFile.addfile(TarInfo(name))` in its default PAX format: mode
/// 0644, owned by 0:0 with no names, time 0, with a PAX header for a name
/// that's long or not ASCII.
pub fn write_tar(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, data) in files {
        if !name.is_ascii() || name.chars().count() > 100 {
            // `TarInfo._create_pax_generic_header`, for the path
            let value = name.as_bytes();
            let l = "path".len() + value.len() + 3;
            // (the record's length includes the digits of its length)
            let mut p = 0;
            loop {
                let n = l + p.to_string().len();
                if n == p {
                    break;
                }
                p = n;
            }
            let mut records = format!("{p} path=").into_bytes();
            records.extend(value);
            records.push(b'\n');
            out.extend(tar_header(b"././@PaxHeader", 0, records.len() as u64, b'x'));
            tar_payload(&mut out, &records);
        }
        let ascii: Vec<u8> = name
            .chars()
            .map(|c| if c.is_ascii() { c as u8 } else { b'?' })
            .collect();
        out.extend(tar_header(&ascii, 0o644, data.len() as u64, b'0'));
        tar_payload(&mut out, data);
    }
    out.extend([0u8; 2 * BLOCK]);
    let rem = out.len() % RECORD;
    if rem > 0 {
        out.extend(std::iter::repeat_n(0u8, RECORD - rem));
    }
    out
}

/// A file or directory in a zip file: its name, and where its contents are.
pub struct ZipEntry<'a> {
    pub name: String,
    flags: u16,
    method: u16,
    crc: u32,
    compressed: usize,
    /// Where its local header is in `archive`.
    offset: usize,
    archive: &'a [u8],
}

impl ZipEntry<'_> {
    /// Write the contents to `out`, decompressed, as Python's `zipfile` reads
    /// them (stored or deflated): a piece at a time, so that a large file
    /// isn't all in memory.
    pub fn extract(&self, out: &mut dyn std::io::Write) -> Result<(), String> {
        let (data, name, offset) = (self.archive, &self.name, self.offset);
        if data.get(offset..offset + 4) != Some(b"PK\x03\x04") {
            return Err(format!("bad local header for {name}"));
        }
        let start =
            offset + 30 + u16_at(data, offset + 26)? as usize + u16_at(data, offset + 28)? as usize;
        let body = data
            .get(start..start + self.compressed)
            .ok_or("truncated zip file")?;
        if self.flags & 1 != 0 {
            return Err(format!("{name} is encrypted"));
        }
        let mut crc = Crc32::default();
        let mut write = |piece: &[u8]| {
            crc.update(piece);
            out.write_all(piece).map_err(|e| e.to_string())
        };
        match self.method {
            0 => write(body)?,
            8 => inflate_to(body, &mut write)?,
            method => return Err(format!("compression method {method} not supported")),
        }
        if crc.value() != self.crc {
            return Err(format!("Bad CRC-32 for file {name:?}"));
        }
        Ok(())
    }

    /// The contents, decompressed.
    #[cfg(test)]
    fn contents(&self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        self.extract(&mut out)?;
        Ok(out)
    }
}

fn u16_at(data: &[u8], at: usize) -> Result<u16, String> {
    data.get(at..at + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or_else(|| "truncated zip file".to_string())
}

fn u32_at(data: &[u8], at: usize) -> Result<u32, String> {
    data.get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| "truncated zip file".to_string())
}

/// The code page zip file names are in unless flagged as UTF-8: CP437's
/// characters above ASCII.
const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

/// The files and directories a zip file lists, as Python's `zipfile` does on
/// opening one. Their contents are read by [`ZipEntry::extract`].
pub fn read_zip(data: &[u8]) -> Result<Vec<ZipEntry<'_>>, String> {
    // the end of central directory record, with a comment of up to 64 KiB
    let min = data.len().saturating_sub(22 + 0xffff);
    let end = (min..=data.len().saturating_sub(22))
        .rev()
        .find(|&i| data[i..].starts_with(b"PK\x05\x06"))
        .ok_or("not a zip file")?;
    let count = u16_at(data, end + 10)? as usize;
    let mut at = u32_at(data, end + 16)? as usize;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if data.get(at..at + 4) != Some(b"PK\x01\x02") {
            return Err("bad central directory".into());
        }
        let flags = u16_at(data, at + 8)?;
        let method = u16_at(data, at + 10)?;
        let crc = u32_at(data, at + 16)?;
        let compressed = u32_at(data, at + 20)? as usize;
        let name_len = u16_at(data, at + 28)? as usize;
        let extra_len = u16_at(data, at + 30)? as usize;
        let comment_len = u16_at(data, at + 32)? as usize;
        let offset = u32_at(data, at + 42)? as usize;
        let raw = data
            .get(at + 46..at + 46 + name_len)
            .ok_or("truncated zip file")?;
        let name = if flags & 0x800 != 0 {
            String::from_utf8(raw.to_vec()).map_err(|e| e.to_string())?
        } else {
            raw.iter()
                .map(|&b| {
                    if b < 0x80 {
                        b as char
                    } else {
                        CP437_HIGH.chars().nth(usize::from(b - 0x80)).unwrap_or('?')
                    }
                })
                .collect()
        };
        at += 46 + name_len + extra_len + comment_len;

        entries.push(ZipEntry {
            name,
            flags,
            method,
            crc,
            compressed,
            offset,
            archive: data,
        });
    }
    Ok(entries)
}

/// Unpack a zip file into a directory as `shutil.unpack_archive` does: leaving
/// out absolute names and names with `..` in them (without reading them), and
/// writing each of the others as it's decompressed.
pub fn unpack_zip(data: &[u8], dir: &str) -> Result<(), String> {
    use std::io::Write;
    let entries = read_zip(data)?;
    for (i, entry) in entries.iter().enumerate() {
        let name = &entry.name;
        if name.starts_with('/') || name.contains("..") {
            continue;
        }
        let mut target = std::path::PathBuf::from(dir);
        for part in name.split('/') {
            target.push(part);
        }
        if name.ends_with('/') {
            std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            continue;
        }
        let parent = target.parent().unwrap_or(&target);
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        // (a name in the zip file twice opens as its last entry)
        let entry = entries[i..]
            .iter()
            .rev()
            .find(|e| e.name == *name)
            .unwrap_or(entry);
        let file = std::fs::File::create(&target).map_err(|e| e.to_string())?;
        let mut file = std::io::BufWriter::new(file);
        entry.extract(&mut file)?;
        file.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Reads a DEFLATE stream (RFC 1951) bit by bit.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
    nbits: u32,
}

impl Bits<'_> {
    fn need(&mut self, n: u32) -> Result<(), String> {
        while self.nbits < n {
            let byte = *self.data.get(self.pos).ok_or("truncated deflate data")?;
            self.pos += 1;
            self.bit |= u32::from(byte) << self.nbits;
            self.nbits += 8;
        }
        Ok(())
    }

    fn bits(&mut self, n: u32) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        self.need(n)?;
        let v = self.bit & ((1u32 << n) - 1);
        self.bit >>= n;
        self.nbits -= n;
        Ok(v)
    }

    /// A symbol in a canonical Huffman code.
    fn decode(&mut self, h: &Huffman) -> Result<usize, String> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= self.bits(1)? as i32;
            let count = i32::from(h.counts[len]);
            if code - count < first {
                return Ok(h.symbols[(index + (code - first)) as usize].into());
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err("bad deflate code".into())
    }
}

/// A canonical Huffman code: how many codes of each length, and the symbols in
/// code order.
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Huffman {
        let mut counts = [0u16; 16];
        for &l in lengths {
            counts[usize::from(l)] += 1;
        }
        counts[0] = 0;
        let mut offsets = [0u16; 16];
        for len in 1..15 {
            offsets[len + 1] = offsets[len] + counts[len];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (sym, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbols[usize::from(offsets[usize::from(l)])] = sym as u16;
                offsets[usize::from(l)] += 1;
            }
        }
        Huffman { counts, symbols }
    }
}

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// What DEFLATE data decompresses to, written out as it grows: only the end
/// of it, which later data can copy from, is kept.
struct Inflated<'a> {
    buf: Vec<u8>,
    write: &'a mut dyn FnMut(&[u8]) -> Result<(), String>,
}

/// How far back DEFLATE data can copy from.
const WINDOW: usize = 32768;
/// How much decompressed data is held before the start of it is written out.
const HELD: usize = 4 * WINDOW;

impl Inflated<'_> {
    fn push(&mut self, byte: u8) -> Result<(), String> {
        self.buf.push(byte);
        self.written()
    }

    fn extend(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.buf.extend(bytes);
        self.written()
    }

    /// Repeat `len` bytes from `back` bytes before the end (which can overlap
    /// the bytes being added).
    fn repeat(&mut self, back: usize, len: usize) -> Result<(), String> {
        if back > self.buf.len() {
            return Err("bad deflate distance".into());
        }
        let start = self.buf.len() - back;
        for k in 0..len {
            self.buf.push(self.buf[start + k]);
        }
        self.written()
    }

    /// Write out all but the window, once there's much more than that.
    fn written(&mut self) -> Result<(), String> {
        if self.buf.len() >= HELD {
            let ready = self.buf.len() - WINDOW;
            (self.write)(&self.buf[..ready])?;
            self.buf.drain(..ready);
        }
        Ok(())
    }
}

/// Decompress raw DEFLATE data (as zip files' method 8 holds it).
#[cfg(test)]
pub fn inflate(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    inflate_to(data, &mut |piece| {
        out.extend(piece);
        Ok(())
    })?;
    Ok(out)
}

/// Decompress raw DEFLATE data, passing what it decompresses to to `write` a
/// piece at a time.
pub fn inflate_to(
    data: &[u8],
    write: &mut dyn FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut out = Inflated {
        buf: Vec::new(),
        write,
    };
    let mut bits = Bits {
        data,
        pos: 0,
        bit: 0,
        nbits: 0,
    };
    loop {
        let last = bits.bits(1)? == 1;
        match bits.bits(2)? {
            0 => {
                // stored: skip to a byte boundary
                bits.bit = 0;
                bits.nbits = 0;
                let len = u16_at(data, bits.pos)?;
                let nlen = u16_at(data, bits.pos + 2)?;
                if len != !nlen {
                    return Err("bad stored block length".into());
                }
                let start = bits.pos + 4;
                let block = data
                    .get(start..start + usize::from(len))
                    .ok_or("truncated deflate data")?;
                out.extend(block)?;
                bits.pos = start + usize::from(len);
            }
            1 => {
                let mut lengths = [0u8; 288];
                lengths[..144].fill(8);
                lengths[144..256].fill(9);
                lengths[256..280].fill(7);
                lengths[280..].fill(8);
                let lit = Huffman::new(&lengths);
                let dist = Huffman::new(&[5u8; 30]);
                inflate_block(&mut bits, &mut out, &lit, &dist)?;
            }
            2 => {
                let hlit = bits.bits(5)? as usize + 257;
                let hdist = bits.bits(5)? as usize + 1;
                let hclen = bits.bits(4)? as usize + 4;
                const ORDER: [usize; 19] = [
                    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                ];
                let mut code_lengths = [0u8; 19];
                for &i in &ORDER[..hclen] {
                    code_lengths[i] = bits.bits(3)? as u8;
                }
                let code = Huffman::new(&code_lengths);
                let mut lengths = vec![0u8; hlit + hdist];
                let mut i = 0;
                while i < hlit + hdist {
                    let sym = bits.decode(&code)?;
                    let (value, repeat) = match sym {
                        0..=15 => (sym as u8, 1),
                        16 => {
                            let prev = *lengths[..i].last().ok_or("bad deflate repeat")?;
                            (prev, 3 + bits.bits(2)? as usize)
                        }
                        17 => (0, 3 + bits.bits(3)? as usize),
                        _ => (0, 11 + bits.bits(7)? as usize),
                    };
                    if i + repeat > lengths.len() {
                        return Err("bad deflate code lengths".into());
                    }
                    lengths[i..i + repeat].fill(value);
                    i += repeat;
                }
                let lit = Huffman::new(&lengths[..hlit]);
                let dist = Huffman::new(&lengths[hlit..]);
                inflate_block(&mut bits, &mut out, &lit, &dist)?;
            }
            _ => return Err("bad deflate block type".into()),
        }
        if last {
            return (out.write)(&out.buf);
        }
    }
}

fn inflate_block(
    bits: &mut Bits,
    out: &mut Inflated,
    lit: &Huffman,
    dist: &Huffman,
) -> Result<(), String> {
    loop {
        let sym = bits.decode(lit)?;
        match sym {
            0..=255 => out.push(sym as u8)?,
            256 => return Ok(()),
            257..=285 => {
                let i = sym - 257;
                let len = usize::from(LENGTH_BASE[i]) + bits.bits(LENGTH_EXTRA[i].into())? as usize;
                let d = bits.decode(dist)?;
                if d >= 30 {
                    return Err("bad deflate distance".into());
                }
                let back = usize::from(DIST_BASE[d]) + bits.bits(DIST_EXTRA[d].into())? as usize;
                out.repeat(back, len)?;
            }
            _ => return Err("bad deflate symbol".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn zip_round_trip() {
        let files = vec![
            ("MANIFEST.json".to_string(), b"{}".to_vec()),
            ("sub/caf\u{e9}.wdl".to_string(), b"version 1.0\n".to_vec()),
        ];
        let zip = write_zip(&files);
        let entries = read_zip(&zip).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].name, "sub/caf\u{e9}.wdl");
        assert_eq!(entries[1].contents().unwrap(), b"version 1.0\n");
    }

    #[test]
    fn unpacks_as_python_does() {
        let dir = std::env::temp_dir().join(format!("ugc-unzip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let files = |last: &[u8]| {
            vec![
                ("MANIFEST.json".to_string(), b"{}".to_vec()),
                ("twice.txt".to_string(), b"first".to_vec()),
                ("../outside.txt".to_string(), b"OUTSIDE".to_vec()),
                ("/absolute.txt".to_string(), b"absolute".to_vec()),
                ("empty/dir/".to_string(), Vec::new()),
                ("sub/twice.txt".to_string(), b"sub".to_vec()),
                ("twice.txt".to_string(), b"second".to_vec()),
                ("last.txt".to_string(), last.to_vec()),
            ]
        };
        // an entry that isn't unpacked isn't read either, so that it's
        // damaged doesn't matter
        let mut zip = write_zip(&files(b"last"));
        let at = zip.windows(7).position(|w| w == b"OUTSIDE").unwrap();
        zip[at] = b'o';
        assert!(read_zip(&zip).unwrap()[2].contents().is_err());
        let to = dir.join("ok");
        unpack_zip(&zip, to.to_str().unwrap()).unwrap();
        let read = |name: &str| std::fs::read_to_string(to.join(name)).unwrap();
        assert_eq!(read("MANIFEST.json"), "{}");
        assert_eq!(read("twice.txt"), "second");
        assert_eq!(read("sub/twice.txt"), "sub");
        assert_eq!(read("last.txt"), "last");
        assert!(to.join("empty/dir").is_dir());
        assert!(!dir.join("outside.txt").exists());
        assert!(!to.join("absolute.txt").exists());

        // one that is unpacked and damaged fails, after the ones before it
        let mut zip = write_zip(&files(b"LAST"));
        let at = zip.windows(4).position(|w| w == b"LAST").unwrap();
        zip[at] = b'l';
        let to = dir.join("damaged");
        assert_eq!(
            unpack_zip(&zip, to.to_str().unwrap()).unwrap_err(),
            "Bad CRC-32 for file \"last.txt\""
        );
        assert!(to.join("sub/twice.txt").is_file());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Writes DEFLATE data with the fixed codes: bits from the least
    /// significant of each byte, a code's own bits from its most significant.
    #[derive(Default)]
    struct Deflated {
        bytes: Vec<u8>,
        used: u32,
    }

    impl Deflated {
        fn bits(&mut self, value: u32, n: u32) {
            for i in 0..n {
                if self.used.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                *self.bytes.last_mut().unwrap() |= (((value >> i) & 1) as u8) << (self.used % 8);
                self.used += 1;
            }
        }

        fn code(&mut self, code: u32, n: u32) {
            for i in (0..n).rev() {
                self.bits((code >> i) & 1, 1);
            }
        }

        fn literal(&mut self, byte: u8) {
            match byte {
                0..=143 => self.code(0x30 + u32::from(byte), 8),
                _ => self.code(0x190 + u32::from(byte) - 144, 9),
            }
        }

        /// 258 bytes again, from `back` bytes back (24577 or more).
        fn repeat_258(&mut self, back: u32) {
            self.code(0xc0 + 285 - 280, 8);
            self.code(29, 5);
            self.bits(back - 24577, 13);
        }
    }

    #[test]
    fn inflates_a_piece_at_a_time() {
        // more than is held at once, most of it copied from as far back as
        // can be, across the pieces already written out
        let mut deflated = Deflated::default();
        deflated.bits(1, 1);
        deflated.bits(1, 2);
        let mut expected: Vec<u8> = (0..WINDOW).map(|i| (i * 7 / 5) as u8).collect();
        for &byte in &expected {
            deflated.literal(byte);
        }
        for i in 0..2000u32 {
            let back = [32768, 24577, 30000][i as usize % 3];
            deflated.repeat_258(back);
            let start = expected.len() - back as usize;
            for k in 0..258 {
                expected.push(expected[start + k]);
            }
        }
        deflated.code(0, 7);
        assert!(expected.len() > 4 * HELD);

        let mut pieces: Vec<usize> = Vec::new();
        let mut out: Vec<u8> = Vec::new();
        inflate_to(&deflated.bytes, &mut |piece| {
            pieces.push(piece.len());
            out.extend(piece);
            Ok(())
        })
        .unwrap();
        assert!(out == expected);
        assert!(pieces.len() > 4, "{pieces:?}");
        assert!(pieces.iter().all(|&n| n <= HELD + 258), "{pieces:?}");

        // too far back for what there is
        let mut deflated = Deflated::default();
        deflated.bits(1, 1);
        deflated.bits(1, 2);
        deflated.literal(b'a');
        deflated.repeat_258(24577);
        deflated.code(0, 7);
        assert_eq!(
            inflate(&deflated.bytes).unwrap_err(),
            "bad deflate distance"
        );
    }

    #[test]
    fn tar_layout() {
        let tar = write_tar(&[("a.txt".to_string(), b"hello".to_vec())]);
        assert_eq!(tar.len(), RECORD);
        assert_eq!(&tar[..5], b"a.txt");
        assert_eq!(&tar[100..108], b"0000644\0");
        assert_eq!(&tar[124..136], b"00000000005\0");
        assert_eq!(&tar[257..265], b"ustar\x0000");
        assert_eq!(&tar[BLOCK..BLOCK + 5], b"hello");
        let long = "d/".repeat(60) + "x";
        let tar = write_tar(&[(long.clone(), Vec::new())]);
        assert_eq!(&tar[..14], b"././@PaxHeader");
        assert_eq!(tar[156], b'x');
        let record = format!("{} path={long}\n", long.len() + 10);
        assert_eq!(&tar[BLOCK..BLOCK + record.len()], record.as_bytes());
    }

    #[test]
    fn inflates() {
        // vectors from Python's zlib.compressobj(9, zlib.DEFLATED, -15)
        let fixed = [
            0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0xb9, 0x00,
        ];
        assert_eq!(inflate(&fixed).unwrap(), b"hello hello hello hello\n");
        let dynamic = [
            0x55, 0x8c, 0x31, 0x0e, 0x83, 0x30, 0x10, 0x04, 0x7b, 0xbf, 0x62, 0x4b, 0x68, 0x22,
            0xe8, 0x1d, 0x7f, 0x22, 0x0f, 0x88, 0x2c, 0x6c, 0x81, 0x15, 0xe3, 0x8b, 0xec, 0x03,
            0x0a, 0xcb, 0xbc, 0x9d, 0x53, 0x52, 0x51, 0xee, 0x68, 0x66, 0x77, 0x9f, 0x4b, 0xa0,
            0x84, 0xf1, 0x31, 0x28, 0xc5, 0xb6, 0x7c, 0xb0, 0xf8, 0x18, 0x09, 0x55, 0x01, 0x21,
            0x7d, 0x37, 0x46, 0xc5, 0x8b, 0x73, 0x48, 0x33, 0x8e, 0x85, 0xd0, 0x04, 0x4f, 0xb4,
            0xae, 0x36, 0x39, 0x68, 0xad, 0xe1, 0x27, 0x81, 0xff, 0xe2, 0xac, 0x22, 0x34, 0x18,
            0x63, 0xc4, 0xa1, 0x8d, 0x6f, 0xad, 0x6c, 0x3c, 0x91, 0xbd, 0x75, 0xef, 0xf2, 0x23,
            0x5d, 0x61, 0x27, 0xb0, 0xeb, 0x7b, 0xf9, 0x6c, 0xea, 0x02,
        ];
        assert_eq!(
            String::from_utf8(inflate(&dynamic).unwrap()).unwrap(),
            concat!(
                "version 1.0\n\ntask hello {\n  input { String who }\n",
                "  command <<< echo hello ~{who} >>>\n",
                "  output { String out = read_string(stdout()) }\n}\n"
            )
        );
        // a stored block
        let stored = [0x01, 0x03, 0x00, 0xfc, 0xff, b'a', b'b', b'c'];
        assert_eq!(inflate(&stored).unwrap(), b"abc");
        assert!(inflate(&[0x07]).is_err());
    }
}
