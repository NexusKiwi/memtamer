//! Minimal PE loader: maps an .exe/.dll from disk the way Windows would
//! (sections at their virtual addresses from the preferred image base), so
//! AOB scans and code checks can run without the game.

pub struct Image {
    /// File name, e.g. "AbioticFactor-Win64-Shipping.exe".
    pub name: String,
    pub base: u64,
    pub mem: Vec<u8>,
    pub bits: u32,
}

fn u16_at(b: &[u8], o: usize) -> Result<u16, String> {
    b.get(o..o + 2).map(|s| u16::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| "truncated PE".into())
}
fn u32_at(b: &[u8], o: usize) -> Result<u32, String> {
    b.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| "truncated PE".into())
}
fn u64_at(b: &[u8], o: usize) -> Result<u64, String> {
    b.get(o..o + 8).map(|s| u64::from_le_bytes(s.try_into().unwrap())).ok_or_else(|| "truncated PE".into())
}

pub fn load(path: &std::path::Path) -> Result<Image, String> {
    let f = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if f.get(..2) != Some(b"MZ") {
        return Err("not a PE file (no MZ header)".into());
    }
    let pe = u32_at(&f, 0x3C)? as usize;
    if f.get(pe..pe + 4) != Some(b"PE\0\0") {
        return Err("not a PE file (no PE signature)".into());
    }
    let coff = pe + 4;
    let nsec = u16_at(&f, coff + 2)? as usize;
    let opt_size = u16_at(&f, coff + 16)? as usize;
    let opt = coff + 20;
    let (bits, base) = match u16_at(&f, opt)? {
        0x20B => (64, u64_at(&f, opt + 24)?),
        0x10B => (32, u32_at(&f, opt + 28)? as u64),
        m => return Err(format!("unknown PE optional header magic {m:#X}")),
    };
    let size_of_image = u32_at(&f, opt + 56)? as usize;
    let size_of_headers = (u32_at(&f, opt + 60)? as usize).min(f.len());
    let mut mem = vec![0u8; size_of_image];
    let h = size_of_headers.min(mem.len());
    mem[..h].copy_from_slice(&f[..h]);
    let sec = opt + opt_size;
    for k in 0..nsec {
        let s = sec + k * 40;
        let vsize = u32_at(&f, s + 8)? as usize;
        let va = u32_at(&f, s + 12)? as usize;
        let raw_size = u32_at(&f, s + 16)? as usize;
        let raw_ptr = u32_at(&f, s + 20)? as usize;
        let n = raw_size.min(vsize.max(raw_size)).min(f.len().saturating_sub(raw_ptr)).min(mem.len().saturating_sub(va));
        mem[va..va + n].copy_from_slice(&f[raw_ptr..raw_ptr + n]);
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(Image { name, base, mem, bits })
}

/// All offsets in `hay` where `pat` matches (wildcards = None), up to `limit`.
pub fn find(hay: &[u8], pat: &[Option<u8>], limit: usize) -> Vec<usize> {
    let mut out = Vec::new();
    if pat.is_empty() || pat.len() > hay.len() {
        return out;
    }
    // Anchor on the first fixed byte to skip quickly.
    let (anchor_i, anchor) = match pat.iter().enumerate().find_map(|(i, b)| b.map(|b| (i, b))) {
        Some(x) => x,
        None => return (0..=hay.len() - pat.len()).take(limit).collect(),
    };
    let last = hay.len() - pat.len();
    let mut i = 0;
    while i <= last {
        match hay[i + anchor_i..=last + anchor_i].iter().position(|&b| b == anchor) {
            None => break,
            Some(p) => i += p,
        }
        if pat.iter().zip(&hay[i..]).all(|(p, h)| p.is_none_or(|b| b == *h)) {
            out.push(i);
            if out.len() >= limit {
                break;
            }
        }
        i += 1;
    }
    out
}
