//! ELF PT_INTERP detection: decides whether a bridge binary needs the
//! loader shim inside a Flatpak sandbox. A dynamically linked ELF
//! carries a PT_INTERP program header naming its interpreter;
//! statically linked and static-PIE binaries do not. Unknown or
//! truncated input yields `None` and the caller defaults to the shim,
//! which also works for static binaries.

const PT_INTERP: u32 = 3;
const ET_HEADER_LEN: usize = 16;

fn read_u16(bytes: &[u8], offset: usize, little_endian: bool) -> Option<u16> {
    let pair = bytes.get(offset..offset.checked_add(2)?)?;
    let raw = [pair[0], pair[1]];
    Some(if little_endian {
        u16::from_le_bytes(raw)
    } else {
        u16::from_be_bytes(raw)
    })
}

fn read_u32_at(bytes: &[u8], offset: usize, little_endian: bool) -> Option<u32> {
    let quad = bytes.get(offset..offset.checked_add(4)?)?;
    let raw = [quad[0], quad[1], quad[2], quad[3]];
    Some(if little_endian {
        u32::from_le_bytes(raw)
    } else {
        u32::from_be_bytes(raw)
    })
}

fn read_u64_at(bytes: &[u8], offset: usize, little_endian: bool) -> Option<u64> {
    let oct = bytes.get(offset..offset.checked_add(8)?)?;
    let mut raw = [0u8; 8];
    raw.copy_from_slice(oct);
    Some(if little_endian {
        u64::from_le_bytes(raw)
    } else {
        u64::from_be_bytes(raw)
    })
}

/// True iff the ELF carries a PT_INTERP header (dynamic), false iff it
/// parses cleanly without one (static / static-PIE), `None` when the
/// input is not a parseable ELF.
pub(crate) fn is_dynamically_linked(bytes: &[u8]) -> Option<bool> {
    if bytes.len() < ET_HEADER_LEN || bytes[0..4] != [0x7f, b'E', b'L', b'F'] {
        return None;
    }
    let little_endian = match bytes[5] {
        1 => true,
        2 => false,
        _ => return None,
    };
    match bytes[4] {
        2 => has_interp_64(bytes, little_endian),
        1 => has_interp_32(bytes, little_endian),
        _ => None,
    }
}

fn has_interp_64(bytes: &[u8], little_endian: bool) -> Option<bool> {
    let phoff = usize::try_from(read_u64_at(bytes, 32, little_endian)?).ok()?;
    let phentsize = usize::from(read_u16(bytes, 54, little_endian)?);
    let phnum = usize::from(read_u16(bytes, 56, little_endian)?);
    scan_program_headers(bytes, phoff, phentsize, phnum, little_endian)
}

fn has_interp_32(bytes: &[u8], little_endian: bool) -> Option<bool> {
    let phoff = usize::try_from(read_u32_at(bytes, 28, little_endian)?).ok()?;
    let phentsize = usize::from(read_u16(bytes, 42, little_endian)?);
    let phnum = usize::from(read_u16(bytes, 44, little_endian)?);
    scan_program_headers(bytes, phoff, phentsize, phnum, little_endian)
}

fn scan_program_headers(
    bytes: &[u8],
    phoff: usize,
    phentsize: usize,
    phnum: usize,
    little_endian: bool,
) -> Option<bool> {
    // 0xffff (PN_XNUM) defers the real count to a section header;
    // refuse to guess and let the caller default to the shim.
    if phnum == 0 || phnum == 0xffff || phentsize < 4 {
        return None;
    }
    for index in 0..phnum {
        let offset = phoff.checked_add(index.checked_mul(phentsize)?)?;
        if read_u32_at(bytes, offset, little_endian)? == PT_INTERP {
            return Some(true);
        }
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::{PT_INTERP, is_dynamically_linked};

    fn elf64(little_endian: bool, ph_types: &[u32]) -> Vec<u8> {
        let mut bytes = vec![0u8; 64 + ph_types.len() * 56];
        bytes[0..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2;
        bytes[5] = if little_endian { 1 } else { 2 };
        let put_u16 = |bytes: &mut [u8], off: usize, val: u16| {
            let raw = if little_endian {
                val.to_le_bytes()
            } else {
                val.to_be_bytes()
            };
            bytes[off..off + 2].copy_from_slice(&raw);
        };
        let put_u64 = |bytes: &mut [u8], off: usize, val: u64| {
            let raw = if little_endian {
                val.to_le_bytes()
            } else {
                val.to_be_bytes()
            };
            bytes[off..off + 8].copy_from_slice(&raw);
        };
        let put_u32 = |bytes: &mut [u8], off: usize, val: u32| {
            let raw = if little_endian {
                val.to_le_bytes()
            } else {
                val.to_be_bytes()
            };
            bytes[off..off + 4].copy_from_slice(&raw);
        };
        put_u64(&mut bytes, 32, 64);
        put_u16(&mut bytes, 54, 56);
        put_u16(
            &mut bytes,
            56,
            u16::try_from(ph_types.len()).expect("few phdrs"),
        );
        for (index, ty) in ph_types.iter().enumerate() {
            put_u32(&mut bytes, 64 + index * 56, *ty);
        }
        bytes
    }

    fn elf32(little_endian: bool, ph_types: &[u32]) -> Vec<u8> {
        let mut bytes = vec![0u8; 52 + ph_types.len() * 32];
        bytes[0..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 1;
        bytes[5] = if little_endian { 1 } else { 2 };
        let put_u32 = |bytes: &mut [u8], off: usize, val: u32| {
            let raw = if little_endian {
                val.to_le_bytes()
            } else {
                val.to_be_bytes()
            };
            bytes[off..off + 4].copy_from_slice(&raw);
        };
        let put_u16 = |bytes: &mut [u8], off: usize, val: u16| {
            let raw = if little_endian {
                val.to_le_bytes()
            } else {
                val.to_be_bytes()
            };
            bytes[off..off + 2].copy_from_slice(&raw);
        };
        put_u32(&mut bytes, 28, 52);
        put_u16(&mut bytes, 42, 32);
        put_u16(
            &mut bytes,
            44,
            u16::try_from(ph_types.len()).expect("few phdrs"),
        );
        for (index, ty) in ph_types.iter().enumerate() {
            put_u32(&mut bytes, 52 + index * 32, *ty);
        }
        bytes
    }

    const PT_LOAD: u32 = 1;

    #[test]
    fn elf64_dynamic_when_interp_present() {
        let bytes = elf64(true, &[PT_LOAD, PT_INTERP, PT_LOAD]);
        assert_eq!(is_dynamically_linked(&bytes), Some(true));
    }

    #[test]
    fn elf64_static_when_no_interp() {
        let bytes = elf64(true, &[PT_LOAD, PT_LOAD]);
        assert_eq!(is_dynamically_linked(&bytes), Some(false));
    }

    #[test]
    fn elf64_big_endian_dynamic() {
        let bytes = elf64(false, &[PT_INTERP]);
        assert_eq!(is_dynamically_linked(&bytes), Some(true));
    }

    #[test]
    fn elf32_dynamic_and_static() {
        assert_eq!(
            is_dynamically_linked(&elf32(true, &[PT_LOAD, PT_INTERP])),
            Some(true)
        );
        assert_eq!(is_dynamically_linked(&elf32(true, &[PT_LOAD])), Some(false));
        assert_eq!(
            is_dynamically_linked(&elf32(false, &[PT_LOAD])),
            Some(false)
        );
    }

    #[test]
    fn non_elf_is_unknown() {
        assert_eq!(is_dynamically_linked(b"#!/bin/sh\nexit 0\n"), None);
        assert_eq!(is_dynamically_linked(&[]), None);
        assert_eq!(is_dynamically_linked(b"\x7fELF"), None);
    }

    #[test]
    fn truncated_program_headers_are_unknown() {
        let mut bytes = elf64(true, &[PT_LOAD, PT_LOAD]);
        bytes.truncate(64 + 10);
        assert_eq!(is_dynamically_linked(&bytes), None);
    }

    #[test]
    fn zero_program_headers_are_unknown() {
        let bytes = elf64(true, &[]);
        assert_eq!(is_dynamically_linked(&bytes), None);
    }
}
