//! Windows programs and libraries (PE files: .exe, .dll, .sys...): their headers, version
//! resource and Authenticode signature block, read as bytes. Nothing here loads or runs the
//! file: it is never handed to the Windows loader.

use crate::documents::cert::{der, x509};

fn u16_at(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(i..i.checked_add(2)?)?.try_into().ok()?))
}

fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(i..i.checked_add(4)?)?.try_into().ok()?))
}

/// What the card shows about a PE file.
#[derive(Clone, Debug, Default)]
pub struct Pe {
    /// "64-bit (x64)", "32-bit (x86)", "ARM64".
    pub machine: String,
    /// "Windows app", "Console app", "Driver", "DLL"...
    pub kind: String,
    pub dll: bool,
    pub dotnet: bool,
    /// Seconds since 1970 from the header, when it looks like a real date (reproducible
    /// builds put a hash there instead).
    pub built: Option<i64>,
    pub file_version: String,
    pub product_version: String,
    /// The version resource's strings: CompanyName, FileDescription, ProductName...
    pub strings: Vec<(String, String)>,
    /// The embedded Authenticode signature (PKCS#7), if any: its file range.
    pub signature: Option<std::ops::Range<usize>>,
}

impl Pe {
    pub fn string(&self, key: &str) -> &str {
        self.strings.iter().find(|s| s.0.eq_ignore_ascii_case(key)).map_or("", |s| s.1.trim())
    }
}

struct Section {
    va: u32,
    size: u32,
    raw: u32,
    raw_size: u32,
}

fn rva_to_offset(sections: &[Section], rva: u32) -> Option<usize> {
    sections.iter().find(|s| rva >= s.va && rva - s.va < s.size.max(s.raw_size)).and_then(|s| {
        let off = rva - s.va;
        (off < s.raw_size).then(|| s.raw.checked_add(off).map(|o| o as usize)).flatten()
    })
}

/// True if the bytes start like a PE file.
pub fn is_pe(b: &[u8]) -> bool {
    b.starts_with(b"MZ")
        && u32_at(b, 0x3C)
            .and_then(|o| {
                let o = o as usize;
                b.get(o..o.checked_add(4)?)
            })
            .is_some_and(|s| s == b"PE\0\0")
}

pub fn parse(b: &[u8]) -> Option<Pe> {
    if !b.starts_with(b"MZ") {
        return None;
    }
    let pe = u32_at(b, 0x3C)? as usize;
    if b.get(pe..pe.checked_add(4)?)? != b"PE\0\0" {
        return None;
    }
    let coff = pe.checked_add(4)?;
    let machine = u16_at(b, coff)?;
    let nsect = u16_at(b, coff.checked_add(2)?)? as usize;
    let stamp = u32_at(b, coff.checked_add(4)?)?;
    let opt_size = u16_at(b, coff.checked_add(16)?)? as usize;
    let chars = u16_at(b, coff.checked_add(18)?)?;
    let opt = coff.checked_add(20)?;
    let magic = u16_at(b, opt)?;
    let (dirs_at, ndirs_at) = match magic {
        0x10B => (opt.checked_add(96)?, opt.checked_add(92)?),
        0x20B => (opt.checked_add(112)?, opt.checked_add(108)?),
        _ => return None,
    };
    let subsystem = u16_at(b, opt.checked_add(68)?).unwrap_or(0);
    let ndirs = u32_at(b, ndirs_at).unwrap_or(0).min(16) as usize;
    let dir = |i: usize| -> Option<(u32, u32)> {
        if i >= ndirs {
            return None;
        }
        let base = dirs_at.checked_add(8 * i)?;
        let (a, s) = (u32_at(b, base)?, u32_at(b, base.checked_add(4)?)?);
        (a != 0 && s != 0).then_some((a, s))
    };
    let sects_at = opt.checked_add(opt_size)?;
    let sections: Vec<Section> = (0..nsect.min(96))
        .filter_map(|i| {
            let s = sects_at.checked_add(40 * i)?;
            Some(Section {
                size: u32_at(b, s.checked_add(8)?)?,
                va: u32_at(b, s.checked_add(12)?)?,
                raw_size: u32_at(b, s.checked_add(16)?)?,
                raw: u32_at(b, s.checked_add(20)?)?,
            })
        })
        .collect();

    let mut out = Pe {
        machine: match machine {
            0x8664 => "64-bit (x64)",
            0x14C => "32-bit (x86)",
            0xAA64 => "64-bit (ARM64)",
            0x1C4 => "32-bit (ARM)",
            0x200 => "64-bit (Itanium)",
            0xA641 => "64-bit (ARM64EC)",
            _ => "Unknown processor",
        }
        .to_string(),
        dll: chars & 0x2000 != 0,
        dotnet: dir(14).is_some(),
        ..Pe::default()
    };
    out.kind = match (subsystem, out.dll) {
        (1, _) => "Driver or native system file",
        (10..=13, _) => "UEFI program",
        (_, true) => "Library (DLL)",
        (2, _) => "Windows app",
        (3, _) => "Console app",
        (9, _) => "Windows CE app",
        _ => "Program",
    }
    .to_string();
    // A real build date: after 1995 and not in the future (reproducible builds store a hash).
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(i64::MAX, |d| d.as_secs() as i64);
    out.built = Some(stamp as i64).filter(|&s| s > 788_918_400 && s <= now.saturating_add(86_400));

    // The security directory holds a file offset, not an RVA.
    if let Some((off, size)) = dir(4) {
        let (off, size) = (off as usize, size as usize);
        if let (Some(len), Some(kind)) = (u32_at(b, off), off.checked_add(6).and_then(|p| u16_at(b, p))) {
            let end = off.checked_add((len as usize).min(size));
            if kind == 2 && end.is_some_and(|e| e <= b.len() && off.checked_add(8).is_some_and(|s| e > s)) {
                out.signature = Some(off + 8..end.unwrap_or(0));
            }
        }
    }
    if let Some((rva, _)) = dir(2) {
        if let Some(res) = rva_to_offset(&sections, rva) {
            if let Some((data_rva, size)) = version_resource(b, res) {
                if let Some(at) = rva_to_offset(&sections, data_rva) {
                    if let Some(v) = b.get(at..at.saturating_add(size as usize).min(b.len())) {
                        read_version(v, &mut out);
                    }
                }
            }
        }
    }
    Some(out)
}

/// The RVA and size of the first RT_VERSION resource: type 16, then its first name and first
/// language.
fn version_resource(b: &[u8], root: usize) -> Option<(u32, u32)> {
    let entries = |dir: usize| -> Option<Vec<(u32, u32)>> {
        let n = u16_at(b, dir.checked_add(12)?)? as usize + u16_at(b, dir.checked_add(14)?)? as usize;
        let base = dir.checked_add(16)?;
        Some(
            (0..n.min(4096))
                .filter_map(|i| {
                    let e = base.checked_add(8 * i)?;
                    Some((u32_at(b, e)?, u32_at(b, e.checked_add(4)?)?))
                })
                .collect(),
        )
    };
    let sub = |e: u32| (e & 0x8000_0000 != 0).then(|| root.checked_add((e & 0x7FFF_FFFF) as usize)).flatten();
    let ty = entries(root)?.into_iter().find(|e| e.0 == 16)?;
    let names = sub(ty.1)?;
    let name = *entries(names)?.first()?;
    let langs = sub(name.1)?;
    let lang = *entries(langs)?.first()?;
    if lang.1 & 0x8000_0000 != 0 {
        return None;
    }
    let data = root.checked_add(lang.1 as usize)?;
    Some((u32_at(b, data)?, u32_at(b, data.checked_add(4)?)?))
}

/// One VS_VERSIONINFO-style block: its key, value bytes and children, and its total length.
struct Block<'a> {
    key: String,
    value: &'a [u8],
    text: bool,
    children: &'a [u8],
}

fn block(b: &[u8]) -> Option<(Block<'_>, usize)> {
    let len = (u16_at(b, 0)? as usize).min(b.len());
    if len < 6 {
        return None;
    }
    let value_len = u16_at(b, 2)? as usize;
    let text = u16_at(b, 4)? == 1;
    let mut i = 6;
    let mut key = Vec::new();
    while i + 2 <= len && key.len() < 256 {
        let Some(c) = u16_at(b, i) else { break };
        i += 2;
        if c == 0 {
            break;
        }
        key.push(c);
    }
    let align = |x: usize| x.saturating_add(3) & !3;
    let v_start = align(i).min(len);
    let v_bytes = if text { value_len.saturating_mul(2) } else { value_len };
    let v_end = v_start.saturating_add(v_bytes).min(len);
    let value = b.get(v_start..v_end)?;
    let c_start = align(v_end).min(len);
    Some((Block { key: String::from_utf16_lossy(&key), value, text, children: &b[c_start..len] }, align(len).max(1)))
}

fn blocks(b: &[u8]) -> impl Iterator<Item = Block<'_>> {
    let mut rest = b;
    std::iter::from_fn(move || {
        let (blk, used) = block(rest)?;
        rest = rest.get(used..).unwrap_or_default();
        Some(blk)
    })
    .take(256)
}

fn version(ms: u32, ls: u32) -> String {
    format!("{}.{}.{}.{}", ms >> 16, ms & 0xFFFF, ls >> 16, ls & 0xFFFF)
}

fn read_version(v: &[u8], out: &mut Pe) {
    let Some((root, _)) = block(v) else { return };
    let fixed = root.value;
    if u32_at(fixed, 0) == Some(0xFEEF_04BD) {
        if let (Some(a), Some(b), Some(c), Some(d)) = (u32_at(fixed, 8), u32_at(fixed, 12), u32_at(fixed, 16), u32_at(fixed, 20)) {
            out.file_version = version(a, b);
            out.product_version = version(c, d);
        }
    }
    for child in blocks(root.children).filter(|c| c.key == "StringFileInfo") {
        // Prefer US English, then the first table.
        let tables: Vec<Block> = blocks(child.children).collect();
        let table = tables.iter().find(|t| t.key.to_ascii_lowercase().starts_with("0409")).or(tables.first());
        for s in table.into_iter().flat_map(|t| blocks(t.children)) {
            let text = if s.text {
                let units: Vec<u16> = s.value.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
                String::from_utf16_lossy(&units)
            } else {
                String::new()
            };
            if !text.trim().is_empty() {
                out.strings.push((s.key, text));
            }
        }
    }
}

/// The signer's certificate from a PKCS#7 signature block (Authenticode, or an installer's
/// DigitalSignature stream).
pub fn signer(pkcs7: &[u8]) -> Option<x509::Cert> {
    let (t, _) = der::read(pkcs7)?;
    x509::signed_data(&t)?.signer_cert()
}
