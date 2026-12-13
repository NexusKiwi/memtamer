//! Unity (Mono) runtime discovery, used by the Unity reader in `unity.rs`.
//!
//! Mono games ship their C# as `Managed/*.dll` and run it with
//! `mono-2.0-bdwgc.dll`. The runtime keeps the same kind of reflection data as
//! IL2CPP, reachable from one global: root domain → assemblies → image → class
//! hash table. Offsets that move between versions are read out of the DLL's
//! own one-line getters (`mono_class_get_name` is just `mov rax,[rcx+48h]`) or
//! found by shape, never by scanning for values.
//!
//! Every step from the DLL to a class's static fields is a pointer read, so
//! table entries also get a real pointer chain that Cheat Engine can follow.

use crate::mem::{Process, PtrSize};
use crate::unity::{valid_ptr, Class, Layout};
use std::collections::HashMap;

pub const DLL: &str = "mono-2.0-bdwgc.dll";

// MonoClass fields without a getter. They sit in the same struct as the decoded
// ones and have not moved in Unity's 64-bit "bdwgc" runtime.
const K_SUPERTYPES: u64 = 0x10;
const K_IDEPTH: u64 = 0x18;
const K_INSTANCE_SIZE: u64 = 0x1c;
const K_FIELDS: u64 = 0x98;
const K_RUNTIME_INFO: u64 = 0xd0;
const K_NEXT_CACHE: u64 = 0x108;
// MonoGenericClass: the class it instantiates, and the instance once created.
const G_CONTAINER: u64 = 0x00;
const G_CACHED: u64 = 0x20;
// MonoAssembly.aname.name
const A_NAME: u64 = 0x10;
// MonoInternalHashTable: three functions, then size, count, buckets.
const H_SIZE: u64 = 0x18;
const H_COUNT: u64 = 0x1c;
const H_TABLE: u64 = 0x20;

pub struct Mono {
    pub base: u64,
    pub end: u64,
    /// Address of the DLL's root-domain global.
    domain_slot: u64,
    assemblies: u64,
    a_image: u64,
    cache: u64,
    vtable_size: u64,
    vtable: u64,
    /// (flag byte, mask) telling whether a vtable has static data.
    static_flag: Option<(u64, u8)>,
    /// Image → assembly name.
    images: HashMap<u64, String>,
    /// Classes loaded when this was read (Mono loads them on first use).
    pub loaded: u64,
}

fn q(p: &Process, a: u64) -> Option<u64> {
    let mut b = [0u8; 8];
    p.read(a, &mut b).ok()?;
    Some(u64::from_le_bytes(b))
}

fn d(p: &Process, a: u64) -> Option<u32> {
    let mut b = [0u8; 4];
    p.read(a, &mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

fn text(p: &Process, a: u64) -> Option<String> {
    if a < 0x10000 {
        return None;
    }
    // Byte-wise tail so a string near the end of a mapping still reads.
    let mut b = [0u8; 128];
    if p.read(a, &mut b).is_err() && p.read(a, &mut b[..32]).is_err() {
        return None;
    }
    let end = b.iter().position(|&c| c == 0)?;
    let s = std::str::from_utf8(&b[..end]).ok()?;
    (!s.is_empty() && s.chars().all(|c| c.is_ascii_graphic() || c == ' ')).then(|| s.to_string())
}

/// Exported functions of a loaded 64-bit PE module.
fn exports(p: &Process, base: u64) -> Option<HashMap<String, u64>> {
    let pe = base + d(p, base + 0x3c)? as u64;
    let ex = base + d(p, pe + 0x88)? as u64;
    let n = d(p, ex + 0x18)?.min(1 << 16) as usize;
    let at = |o: u64| d(p, ex + o).map(|v| base + v as u64);
    let (funcs, names, ords) = (at(0x1c)?, at(0x20)?, at(0x24)?);
    let mut nb = vec![0u8; n * 4];
    let mut ob = vec![0u8; n * 2];
    p.read(names, &mut nb).ok()?;
    p.read(ords, &mut ob).ok()?;
    let mut out = HashMap::new();
    for i in 0..n {
        let name = u32::from_le_bytes(nb[i * 4..i * 4 + 4].try_into().unwrap()) as u64;
        let ord = u16::from_le_bytes([ob[i * 2], ob[i * 2 + 1]]) as u64;
        if let (Some(s), Some(f)) = (text(p, base + name), d(p, funcs + ord * 4)) {
            out.insert(s, base + f as u64);
        }
    }
    Some(out)
}

/// Offset read by a one-line getter: `mov rax,[rcx+X]; ret` or `lea rax,[rcx+X]; ret`.
pub fn getter_offset(code: &[u8]) -> Option<u64> {
    match code {
        [0x48, 0x8b, 0x01, 0xc3, ..] => Some(0),
        [0x48, 0x8b | 0x8d, 0x41, o, 0xc3, ..] if *o < 0x80 => Some(*o as u64),
        [0x48, 0x8b | 0x8d, 0x81, a, b, c, e, 0xc3, ..] => Some(u32::from_le_bytes([*a, *b, *c, *e]) as u64),
        _ => None,
    }
}

/// `mono_vtable_get_static_field_data`: (vtable_size offset, vtable offset, flag).
/// `test byte [rcx+F],M; jne; xor eax,eax; ret; mov rax,[rcx];
///  movsxd rax,[rax+S]; mov rax,[rcx+rax*8+V]; ret`
type StaticLayout = (u64, u64, Option<(u64, u8)>);
pub fn static_data_offsets(code: &[u8]) -> Option<StaticLayout> {
    let flag = match code {
        [0xf6, 0x41, o, m, ..] => Some((*o as u64, *m)),
        _ => None,
    };
    let i = code.windows(3).position(|w| w[0] == 0x48 && w[1] == 0x63 && w[2] & 0xc0 == 0x40)?;
    let size = *code.get(i + 3)? as u64;
    let rest = &code[i + 4..];
    let j = rest.windows(3).position(|w| w == [0x48, 0x8b, 0x44])?;
    Some((size, *rest.get(j + 4)? as u64, flag))
}

impl Mono {
    /// Find the runtime and its layout, then every loaded class.
    pub fn attach(p: &Process) -> Result<(Mono, Layout, Vec<Class>), String> {
        let base = p.module_base(DLL).ok_or("Not a Unity game (no GameAssembly.dll or mono-2.0-bdwgc.dll)")?;
        if p.ptr != PtrSize::P64 {
            return Err("32-bit Unity Mono games aren't supported".into());
        }
        let hdr = || Some(base + d(p, base + 0x3c)? as u64);
        let end = base + hdr().and_then(|pe| d(p, pe + 0x50)).ok_or("can't read the Mono DLL's header")? as u64;
        let ex = exports(p, base).ok_or("can't read the Mono DLL's exports")?;
        let code = |name: &str| -> Option<[u8; 48]> {
            let mut b = [0u8; 48];
            p.read(*ex.get(name)?, &mut b).ok()?;
            Some(b)
        };
        let getter = |name: &str, default: u64| code(name).and_then(|c| getter_offset(&c)).unwrap_or(default);

        // mov rax,[rip+X]; ret
        let root = code("mono_get_root_domain").ok_or("the Mono DLL has no mono_get_root_domain")?;
        if root[..3] != [0x48, 0x8b, 0x05] {
            return Err("unsupported Mono runtime (root domain not found)".into());
        }
        let rel = i32::from_le_bytes(root[3..7].try_into().unwrap()) as i64;
        let domain_slot = (ex["mono_get_root_domain"] as i64 + 7 + rel) as u64;
        let domain = q(p, domain_slot).filter(|v| valid_ptr(*v)).ok_or("the Mono runtime is still starting")?;

        let (vtable_size, vtable, static_flag) =
            code("mono_vtable_get_static_field_data").and_then(|c| static_data_offsets(&c)).unwrap_or((0x5c, 0x40, None));
        let layout = Layout {
            name: getter("mono_class_get_name", 0x48),
            ns: getter("mono_class_get_namespace", 0x50),
            image: getter("mono_class_get_image", 0x40),
            element: getter("mono_class_get_element_class", 0x00),
            byval: getter("mono_class_get_type", 0xb8),
            parent: Some(getter("mono_class_get_parent", 0x30)),
            fields: K_FIELDS,
            statics: 0,
            fi_name: 0x08,
            fi_type: 0x00,
        };
        let mut me = Mono {
            base,
            end,
            domain_slot,
            assemblies: 0,
            a_image: getter("mono_assembly_get_image", 0x60),
            cache: 0,
            vtable_size,
            vtable,
            static_flag,
            images: HashMap::new(),
            loaded: 0,
        };
        // domain_assemblies: a linked list of assemblies, mscorlib among them.
        me.assemblies = (0x40..0x300)
            .step_by(8)
            .find(|&o| me.assembly_list(p, domain + o).iter().any(|(n, _)| n == "mscorlib"))
            .ok_or("no .NET assemblies loaded yet")?;
        let asms = me.assembly_list(p, domain + me.assemblies);
        // class_cache: a hash table whose three functions live in the DLL.
        let img = asms.iter().find(|(n, _)| n == "mscorlib").map(|(_, i)| *i).unwrap_or(0);
        me.cache = (0x200..0x900)
            .step_by(8)
            .find(|&o| {
                let h = img + o;
                (0..3).all(|i| q(p, h + i * 8).is_some_and(|f| (base..end).contains(&f)))
                    && d(p, h + H_SIZE).is_some_and(|n| (1..1 << 20).contains(&n))
                    && d(p, h + H_COUNT).is_some_and(|n| n > 0)
                    && me.bucket_classes(p, h, &layout).iter().any(|(_, _, k)| q(p, k + layout.image) == Some(img))
            })
            .ok_or("can't find Mono's class list; unsupported Unity version?")?;

        let mut classes = Vec::new();
        for (ai, (aname, img)) in asms.iter().enumerate() {
            me.images.insert(*img, aname.clone());
            me.loaded += d(p, img + me.cache + H_COUNT).unwrap_or(0) as u64;
            for (b, depth, k) in me.bucket_classes(p, img + me.cache, &layout) {
                let Some(name) = q(p, k + layout.name).and_then(|a| text(p, a)) else { continue };
                let ns = q(p, k + layout.ns).and_then(|a| text(p, a)).unwrap_or_default();
                // Pointer chain from the DLL to this class, see `unity::Chain`.
                let mut route = vec![me.assemblies];
                route.extend(std::iter::repeat_n(8, ai));
                route.extend([0, me.a_image, me.cache + H_TABLE, b * 8]);
                route.extend(std::iter::repeat_n(K_NEXT_CACHE, depth as usize));
                classes.push(Class { addr: k, ns, name, slot: None, route, image: aname.clone() });
            }
        }
        if classes.len() < 20 {
            return Err(format!("only {} Mono classes loaded so far", classes.len()));
        }
        Ok((me, layout, classes))
    }

    /// Classes loaded right now; grows while playing.
    pub fn count_loaded(&self, p: &Process) -> u64 {
        let Some(domain) = q(p, self.domain_slot) else { return self.loaded };
        self.assembly_list(p, domain + self.assemblies).iter().map(|(_, i)| d(p, i + self.cache + H_COUNT).unwrap_or(0) as u64).sum()
    }

    /// (assembly name, image) for the GSList whose head pointer is at `head`.
    fn assembly_list(&self, p: &Process, head: u64) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        let mut node = q(p, head).unwrap_or(0);
        while valid_ptr(node) && out.len() < 4096 {
            let Some(a) = q(p, node).filter(|a| valid_ptr(*a)) else { break };
            let Some(name) = q(p, a + A_NAME).and_then(|n| text(p, n)) else { break };
            let Some(img) = q(p, a + self.a_image).filter(|i| valid_ptr(*i)) else { break };
            out.push((name, img));
            node = q(p, node + 8).unwrap_or(0);
        }
        out
    }

    /// (bucket, position in the bucket, class) for every class in a hash table.
    fn bucket_classes(&self, p: &Process, h: u64, l: &Layout) -> Vec<(u64, u64, u64)> {
        let mut out = Vec::new();
        let n = d(p, h + H_SIZE).unwrap_or(0).min(1 << 20) as usize;
        let Some(t) = q(p, h + H_TABLE).filter(|t| valid_ptr(*t)) else { return out };
        let mut buf = vec![0u8; n * 8];
        if p.read(t, &mut buf).is_err() {
            return out;
        }
        for (b, c) in buf.chunks_exact(8).enumerate() {
            let mut k = u64::from_le_bytes(c.try_into().unwrap());
            let mut depth = 0;
            while valid_ptr(k) && depth < 1000 && self.is_class(p, k, l) {
                out.push((b as u64, depth, k));
                depth += 1;
                k = q(p, k + K_NEXT_CACHE).unwrap_or(0);
            }
        }
        out
    }

    /// Is there a MonoClass here? Its supertypes table ends with itself.
    pub fn is_class(&self, p: &Process, k: u64, l: &Layout) -> bool {
        if !valid_ptr(k) || !q(p, k + l.image).is_some_and(valid_ptr) {
            return false;
        }
        let Some(depth) = d(p, k + K_IDEPTH).map(|v| (v & 0xffff) as u64) else { return false };
        // Classes not set up yet have no table; their own type still names them.
        match q(p, k + K_SUPERTYPES) {
            Some(0) => q(p, k + l.byval) == Some(k),
            Some(s) if depth > 0 => q(p, s + (depth - 1) * 8) == Some(k),
            _ => false,
        }
    }

    pub fn image_name(&self, img: u64) -> String {
        self.images.get(&img).cloned().unwrap_or_default()
    }

    /// Objects point at a vtable, which points at the class.
    pub fn vtable_class(&self, p: &Process, vt: u64) -> Option<u64> {
        let k = q(p, vt).filter(|k| valid_ptr(*k))?;
        self.vtables(p, k).iter().any(|(_, v)| *v == vt).then_some(k)
    }

    /// (chain offset in the runtime info, vtable) per domain that uses the class.
    pub fn vtables(&self, p: &Process, k: u64) -> Vec<(u64, u64)> {
        let Some(ri) = q(p, k + K_RUNTIME_INFO).filter(|r| valid_ptr(*r)) else { return Vec::new() };
        let max = (d(p, ri).unwrap_or(0) & 0xffff).min(16) as u64;
        (0..=max)
            .map(|i| 8 + i * 8)
            .filter_map(|o| q(p, ri + o).filter(|v| valid_ptr(*v) && q(p, *v) == Some(k)).map(|v| (o, v)))
            .collect()
    }

    /// Static data of a class, and the chain offsets from the class to its slot.
    pub fn statics(&self, p: &Process, k: u64) -> Option<(u64, [u64; 3])> {
        let n = d(p, k + self.vtable_size).filter(|n| *n < 1 << 16)? as u64;
        let slot = self.vtable + n * 8;
        self.vtables(p, k).into_iter().find_map(|(o, vt)| {
            if let Some((f, m)) = self.static_flag {
                let mut b = [0u8; 1];
                p.read(vt + f, &mut b).ok()?;
                if b[0] & m == 0 {
                    return None;
                }
            }
            let data = q(p, vt + slot).filter(|a| valid_ptr(*a))?;
            Some((data, [K_RUNTIME_INFO, o, slot]))
        })
    }

    /// Class behind a MonoType's data pointer.
    pub fn type_class(&self, p: &Process, data: u64, generic: bool, l: &Layout) -> Option<u64> {
        if !generic {
            return Some(data).filter(|k| self.is_class(p, *k, l));
        }
        [G_CACHED, G_CONTAINER].iter().find_map(|o| q(p, data + o).filter(|k| self.is_class(p, *k, l)))
    }

    /// Inline size of a struct (without the object header).
    pub fn struct_size(&self, p: &Process, k: u64) -> Option<u64> {
        d(p, k + K_INSTANCE_SIZE).and_then(|s| s.checked_sub(0x10)).filter(|s| (1..1 << 20).contains(s)).map(u64::from)
    }

    pub fn chain_base(&self) -> String {
        format!("\"{DLL}\"+{:X}", self.domain_slot - self.base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_getters() {
        assert_eq!(getter_offset(&[0x48, 0x8b, 0x41, 0x48, 0xc3, 0xcc]), Some(0x48));
        assert_eq!(getter_offset(&[0x48, 0x8b, 0x01, 0xc3, 0xcc]), Some(0));
        assert_eq!(getter_offset(&[0x48, 0x8d, 0x81, 0xb8, 0, 0, 0, 0xc3]), Some(0xb8));
        assert_eq!(getter_offset(&[0x40, 0x53, 0x48, 0x83, 0xec, 0x20]), None);
    }

    #[test]
    fn decodes_static_data_getter() {
        // Unity 6000.0.23f1
        let code = [
            0xf6, 0x41, 0x30, 0x04, 0x75, 0x03, 0x33, 0xc0, 0xc3, 0x48, 0x8b, 0x01, 0x48, 0x63, 0x40, 0x5c, 0x48, 0x8b, 0x44, 0xc1, 0x48, 0xc3,
        ];
        assert_eq!(static_data_offsets(&code), Some((0x5c, 0x48, Some((0x30, 4)))));
        assert_eq!(static_data_offsets(&[0xcc; 24]), None);
    }
}
