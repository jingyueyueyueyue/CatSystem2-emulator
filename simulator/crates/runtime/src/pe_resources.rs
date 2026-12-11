use blowfish::{
    BlowfishLE,
    cipher::{BlockDecrypt, KeyInit},
};
use cs2_formats::discover_archive_name_seed;
use std::borrow::Cow;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::{RuntimeError, RuntimeResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Section {
    name: [u8; 8],
    pub(crate) virtual_address: u32,
    virtual_size: u32,
    raw_address: u32,
    raw_size: u32,
    characteristics: u32,
}

impl Section {
    pub(crate) fn executable(self) -> bool {
        self.characteristics & 0x2000_0000 != 0
    }

    pub(crate) fn is_readable_data(self) -> bool {
        // IMAGE_SCN_MEM_READ | IMAGE_SCN_CNT_INITIALIZED_DATA
        self.characteristics & 0x6000_00e0 == 0x4000_0040
    }

    pub(crate) fn is_flat_text_code(self) -> bool {
        // IMAGE_SCN_MEM_READ | IMAGE_SCN_CNT_CODE, without MEM_EXECUTE.
        self.characteristics & 0x6000_00e0 == 0x4000_0020
            && self.name == *b".text\0\0\0"
            && self.virtual_address != 0
            && self.raw_address == self.virtual_address
            && self.raw_size != 0
            && self.raw_size == self.virtual_size
    }

    pub(crate) fn file_bytes_from(self, data: &[u8], rva: u32) -> Option<&[u8]> {
        let start = rva.checked_sub(self.virtual_address)?;
        let size = if self.virtual_size == 0 {
            self.raw_size
        } else {
            self.raw_size.min(self.virtual_size)
        };
        if start >= size {
            return None;
        }
        let start = usize::try_from(self.raw_address.checked_add(start)?).ok()?;
        let end = usize::try_from(self.raw_address.checked_add(size)?).ok()?;
        data.get(start..end)
    }
}

#[derive(Debug, Clone, Copy)]
struct ResourceDirectoryEntry {
    name: u32,
    offset: u32,
}

pub fn archive_name_seed(path: &Path) -> RuntimeResult<Option<u32>> {
    let io = |source| RuntimeError::Io { path: path.to_path_buf(), source };
    let file = File::open(path).map_err(io)?;
    let length = file.metadata().map_err(io)?.len();
    archive_name_seed_from_source(PeSource::File { reader: BufReader::new(file), path, length, position: 0 })
}

pub(crate) fn archive_name_seed_from_pe(bytes: &[u8]) -> RuntimeResult<Option<u32>> {
    archive_name_seed_from_source(PeSource::Bytes(bytes))
}

fn archive_name_seed_from_source(mut source: PeSource<'_>) -> RuntimeResult<Option<u32>> {
    let Some(directory) = ResourceDirectory::read(&mut source)? else { return Ok(None); };
    let key = match directory.bytes(&mut source, b"KEY_CODE", b"KEY")? {
        Some(key) => {
            let mut key = key.into_owned();
            key.iter_mut().for_each(|byte| *byte ^= 0xcd);
            key
        }
        None => b"windmill".to_vec(),
    };
    let (encrypted_vcode, legacy) = match directory.bytes(&mut source, b"V_CODE2", b"DATA")? {
        Some(code) => (code, false),
        None => match directory.bytes(&mut source, b"V_CODE", b"DATA")? {
            Some(code) => (code, true),
            None => return Ok(None),
        },
    };
    let vcode = decrypt_vcode(encrypted_vcode.into_owned(), &key)?;
    let seed = discover_archive_name_seed(
        (!legacy).then_some(vcode.as_slice()),
        legacy.then_some(vcode.as_slice()),
        None,
    )
    .map_err(|error| RuntimeError::Archive(format!("invalid PE version resource: {error}")))?;
    Ok(Some(seed.value))
}

fn decrypt_vcode(mut output: Vec<u8>, key: &[u8]) -> RuntimeResult<Vec<u8>> {
    let cipher = BlowfishLE::new_from_slice(key)
        .map_err(|error| RuntimeError::Archive(format!("invalid PE resource key: {error}")))?;
    if output.len() % 8 != 0 {
        return Err(RuntimeError::Archive(
            "V_CODE resource is not block aligned".to_string(),
        ));
    }
    for block in output.chunks_exact_mut(8) {
        cipher.decrypt_block(block.into());
    }
    while output.last() == Some(&0) {
        output.pop();
    }
    Ok(output)
}

enum PeSource<'a> {
    Bytes(&'a [u8]),
    File { reader: BufReader<File>, path: &'a Path, length: u64, position: u64 },
}

impl<'a> PeSource<'a> {
    fn read(&mut self, offset: usize, length: usize, truncated: &'static str) -> RuntimeResult<Cow<'a, [u8]>> {
        let truncated = || RuntimeError::Archive(truncated.into());
        let end = offset.checked_add(length).ok_or_else(truncated)?;
        match self {
            Self::Bytes(bytes) => bytes.get(offset..end).map(Cow::Borrowed).ok_or_else(truncated),
            Self::File { reader, path, length: file_length, position } => {
                if end as u64 > *file_length { return Err(truncated()); }
                let offset = offset as u64;
                let io = |source| RuntimeError::Io { path: path.to_path_buf(), source };
                match (i64::try_from(offset), i64::try_from(*position)) {
                    (Ok(target), Ok(current)) => reader.seek_relative(target - current).map_err(io)?,
                    _ => { reader.seek(SeekFrom::Start(offset)).map_err(io)?; }
                }
                let mut bytes = Vec::new();
                bytes.try_reserve_exact(length)
                    .map_err(|_| RuntimeError::Archive("PE resource allocation failed".into()))?;
                bytes.resize(length, 0);
                reader.read_exact(&mut bytes).map_err(io)?;
                *position = end as u64;
                Ok(Cow::Owned(bytes))
            }
        }
    }
}

struct ResourceDirectory {
    sections: Vec<Section>,
    base: usize,
    types: Vec<ResourceDirectoryEntry>,
}

impl ResourceDirectory {
    fn read(source: &mut PeSource<'_>) -> RuntimeResult<Option<Self>> {
        if source.read(0, 2, "PE DOS signature is invalid")?.as_ref() != b"MZ" {
            return Err(RuntimeError::Archive("PE DOS signature is invalid".into()));
        }
        let dos_offset = source.read(0x3c, 4, "PE header offset is truncated")?;
        let pe_offset = u32_at(&dos_offset, 0)? as usize;
        let coff_offset = pe_offset.checked_add(4)
            .ok_or_else(|| RuntimeError::Archive("PE header offset is too large".into()))?;
        if source.read(pe_offset, 4, "PE signature is invalid")?.as_ref() != b"PE\0\0" {
            return Err(RuntimeError::Archive("PE signature is invalid".into()));
        }
        let coff = source.read(coff_offset, 20, "PE COFF header is truncated")?;
        let optional = coff_offset.checked_add(20)
            .ok_or_else(|| RuntimeError::Archive("PE COFF header offset overflows".into()))?;
        let section_count = usize::from(u16_at(&coff, 2)?);
        let section_offset = optional.checked_add(usize::from(u16_at(&coff, 16)?))
            .ok_or_else(|| RuntimeError::Archive("PE section table is truncated".into()))?;
        let sections = parse_section_table(&source.read(section_offset, section_count * 40, "PE section table is truncated")?)?;
        let magic = source.read(optional, 2, "PE field is truncated")?;
        let directory_offset = match u16_at(&magic, 0)? {
            0x10b => 96,
            0x20b => 112,
            _ => return Err(RuntimeError::Archive("unsupported PE optional header".into())),
        };
        let resource_entry = optional.checked_add(directory_offset + 8 * 2)
            .ok_or_else(|| RuntimeError::Archive("PE field is truncated".into()))?;
        let rva = u32_at(&source.read(resource_entry, 4, "PE field is truncated")?, 0)?;
        let Some(base) = rva_to_offset(&sections, rva) else { return Ok(None); };
        let types = directory_entries(source, base)?;
        Ok(Some(Self { sections, base, types }))
    }

    fn bytes<'a>(
        &self, source: &mut PeSource<'a>, type_name: &[u8], item_name: &[u8],
    ) -> RuntimeResult<Option<Cow<'a, [u8]>>> {
        let Some(type_directory) = find_named_directory(source, &self.types, self.base, type_name)?
            else { return Ok(None); };
        let items = directory_entries(source, type_directory)?;
        let Some(item_directory) = find_named_directory(source, &items, self.base, item_name)?
            else { return Ok(None); };
        let languages = directory_entries(source, item_directory)?;
        let Some(entry) = languages.first() else { return Ok(None); };
        if entry.offset & 0x8000_0000 != 0 {
            return Err(RuntimeError::Archive("PE language resource unexpectedly references a directory".into()));
        }
        let entry_offset = self.base.checked_add(entry.offset as usize)
            .ok_or_else(|| RuntimeError::Archive("PE resource data entry is truncated".into()))?;
        let entry = source.read(entry_offset, 16, "PE resource data entry is truncated")?;
        let data_rva = u32_at(&entry, 0)?;
        let length = u32_at(&entry, 4)? as usize;
        let offset = rva_to_offset(&self.sections, data_rva)
            .ok_or_else(|| RuntimeError::Archive("PE resource points outside file sections".into()))?;
        if offset.checked_add(length).is_none() {
            return Err(RuntimeError::Archive("PE resource range overflows".into()));
        }
        source.read(offset, length, "PE resource payload is truncated").map(Some)
    }
}

fn coff_header_offset(data: &[u8]) -> RuntimeResult<usize> {
    if data.get(..2) != Some(b"MZ") {
        return Err(RuntimeError::Archive(
            "PE DOS signature is invalid".to_string(),
        ));
    }
    let pe_offset = usize::try_from(u32_at(
        data.get(0x3c..0x40)
            .ok_or_else(|| RuntimeError::Archive("PE header offset is truncated".to_string()))?,
        0,
    )?)
    .map_err(|_| RuntimeError::Archive("PE header offset is too large".to_string()))?;
    let coff = pe_offset
        .checked_add(4)
        .ok_or_else(|| RuntimeError::Archive("PE header offset is too large".to_string()))?;
    if data.get(pe_offset..coff) != Some(b"PE\0\0") {
        return Err(RuntimeError::Archive("PE signature is invalid".to_string()));
    }
    Ok(coff)
}

pub(crate) fn x86_image_layout(data: &[u8]) -> Option<(u32, u32)> {
    let coff = coff_header_offset(data).ok()?;
    let optional_offset = coff.checked_add(20)?;
    let header = data.get(coff..optional_offset)?;
    let optional_length = usize::from(u16_at(header, 16).ok()?);
    let optional = data.get(optional_offset..optional_offset.checked_add(optional_length)?)?;
    if u16_at(header, 0).ok()? != 0x014c || u16_at(optional, 0).ok()? != 0x010b {
        return None;
    }
    Some((u32_at(optional, 28).ok()?, u32_at(optional, 16).ok()?))
}

pub(crate) fn x86_data_directory(data: &[u8], index: usize) -> Option<(u32, u32)> {
    let coff = coff_header_offset(data).ok()?;
    let optional_offset = coff.checked_add(20)?;
    let header = data.get(coff..optional_offset)?;
    let optional_length = usize::from(u16_at(header, 16).ok()?);
    let optional = data.get(optional_offset..optional_offset.checked_add(optional_length)?)?;
    if u16_at(optional, 0).ok()? != 0x010b
        || index >= usize::try_from(u32_at(optional, 92).ok()?).ok()?
    {
        return None;
    }
    let entry = index.checked_mul(8)?.checked_add(96)?;
    Some((u32_at(optional, entry).ok()?, u32_at(optional, entry + 4).ok()?))
}

pub(crate) fn parse_sections(data: &[u8]) -> RuntimeResult<Vec<Section>> {
    let coff = coff_header_offset(data)?;
    let optional = coff
        .checked_add(20)
        .ok_or_else(|| RuntimeError::Archive("PE COFF header offset overflows".to_string()))?;
    let header = data
        .get(coff..optional)
        .ok_or_else(|| RuntimeError::Archive("PE COFF header is truncated".to_string()))?;
    let section_count = usize::from(u16_at(header, 2)?);
    let optional_length = usize::from(u16_at(header, 16)?);
    let section_table = optional
        .checked_add(optional_length)
        .and_then(|start| data.get(start..start.checked_add(section_count * 40)?))
        .ok_or_else(|| RuntimeError::Archive("PE section table is truncated".to_string()))?;
    parse_section_table(section_table)
}

fn parse_section_table(table: &[u8]) -> RuntimeResult<Vec<Section>> {
    table.chunks_exact(40).map(|section| {
        Ok(Section {
            name: section[..8].try_into().unwrap(),
            virtual_size: u32_at(section, 8)?,
            virtual_address: u32_at(section, 12)?,
            raw_size: u32_at(section, 16)?,
            raw_address: u32_at(section, 20)?,
            characteristics: u32_at(section, 36)?,
        })
    }).collect()
}

fn rva_to_offset(sections: &[Section], rva: u32) -> Option<usize> {
    sections.iter().find_map(|section| {
        let length = section.virtual_size.max(section.raw_size);
        if rva < section.virtual_address
            || rva - section.virtual_address >= length
            || rva - section.virtual_address >= section.raw_size
        {
            return None;
        }
        usize::try_from(section.raw_address.checked_add(rva - section.virtual_address)?).ok()
    })
}

fn find_named_directory(
    source: &mut PeSource<'_>,
    entries: &[ResourceDirectoryEntry],
    resource_base: usize,
    wanted: &[u8],
) -> RuntimeResult<Option<usize>> {
    for entry in entries {
        if entry.name & 0x8000_0000 == 0 { continue; }
        let name_offset = (entry.name & 0x7fff_ffff) as usize;
        let name = resource_base.checked_add(name_offset)
            .ok_or_else(|| RuntimeError::Archive("PE resource name overflows".into()))?;
        let length = usize::from(u16_at(&source.read(name, 2, "PE field is truncated")?, 0)?);
        let start = name.checked_add(2)
            .ok_or_else(|| RuntimeError::Archive("PE resource name is truncated".into()))?;
        let bytes = source.read(start, length * 2, "PE resource name is truncated")?;
        if length == wanted.len() && bytes.chunks_exact(2).zip(wanted)
            .all(|(pair, &ascii)| pair == [ascii, 0])
        {
            if entry.offset & 0x8000_0000 == 0 {
                return Err(RuntimeError::Archive("PE named resource does not reference a directory".into()));
            }
            return resource_base.checked_add((entry.offset & 0x7fff_ffff) as usize).map(Some)
                .ok_or_else(|| RuntimeError::Archive("PE resource directory overflows".into()));
        }
    }
    Ok(None)
}

fn directory_entries(source: &mut PeSource<'_>, directory: usize) -> RuntimeResult<Vec<ResourceDirectoryEntry>> {
    let header = source.read(directory, 16, "PE resource directory is truncated")?;
    let count = usize::from(u16_at(&header, 12)?) + usize::from(u16_at(&header, 14)?);
    let start = directory.checked_add(16)
        .ok_or_else(|| RuntimeError::Archive("PE resource entries are truncated".into()))?;
    let entries = source.read(start, count * 8, "PE resource entries are truncated")?;
    entries.chunks_exact(8).map(|entry| Ok(ResourceDirectoryEntry {
        name: u32_at(entry, 0)?,
        offset: u32_at(entry, 4)?,
    })).collect()
}

fn u16_at(data: &[u8], offset: usize) -> RuntimeResult<u16> {
    let bytes = data
        .get(offset..offset + 2)
        .ok_or_else(|| RuntimeError::Archive("PE field is truncated".to_string()))?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn u32_at(data: &[u8], offset: usize) -> RuntimeResult<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| RuntimeError::Archive("PE field is truncated".to_string()))?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use blowfish::cipher::BlockEncrypt;

    #[test]
    fn bounded_archive_seed_reads_match_pe_bytes() {
        fn dword(data: &mut [u8], offset: usize, value: u32) {
            data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }

        const OPTIONAL: usize = 0x58;
        const RESOURCE: usize = 0x400;
        const RAW_DATA: usize = 0x800;
        let mut bytes = vec![0; RAW_DATA + 16];
        bytes[..2].copy_from_slice(b"MZ");
        dword(&mut bytes, 0x3c, 0x40);
        bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
        bytes[0x46] = 2;
        bytes[0x54] = 0xe0;
        bytes[OPTIONAL..OPTIONAL + 2].copy_from_slice(&0x10b_u16.to_le_bytes());
        dword(&mut bytes, OPTIONAL + 112, 0x1000);
        let mut section = OPTIONAL + 0xe0;
        for (raw, rva) in [(RESOURCE, 0x1000), (RAW_DATA, 0x2000)] {
            dword(&mut bytes, section + 8, 0x200);
            dword(&mut bytes, section + 12, rva);
            dword(&mut bytes, section + 16, 0x200);
            dword(&mut bytes, section + 20, raw as u32);
            section += 40;
        }
        let resource = &mut bytes[RESOURCE..RAW_DATA];
        resource[12] = 1;
        dword(resource, 16, 0x8000_0080);
        dword(resource, 20, 0x8000_0020);
        resource[0x20 + 12] = 1;
        dword(resource, 0x30, 0x8000_00a0);
        dword(resource, 0x34, 0x8000_0040);
        resource[0x40 + 14] = 1;
        dword(resource, 0x50, 0x411);
        dword(resource, 0x54, 0x60);
        dword(resource, 0x60, 0x2000);
        dword(resource, 0x64, 16);
        for (offset, name) in [(0x80, b"V_CODE2".as_slice()), (0xa0, b"DATA".as_slice())] {
            resource[offset] = name.len() as u8;
            for (index, &byte) in name.iter().enumerate() {
                resource[offset + 2 + index * 2] = byte;
            }
        }
        let clear = b"cs2 V_CODE";
        bytes[RAW_DATA..RAW_DATA + clear.len()].copy_from_slice(clear);
        let cipher = BlowfishLE::new_from_slice(b"windmill").unwrap();
        for block in bytes[RAW_DATA..].chunks_exact_mut(8) {
            cipher.encrypt_block(block.into());
        }
        let expected = discover_archive_name_seed(Some(clear), None, None).unwrap().value;
        assert_eq!(archive_name_seed_from_pe(&bytes).unwrap(), Some(expected));

        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("cs2-pe-seed-{}-{stamp}.exe", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let result = archive_name_seed(&path);
        std::fs::remove_file(path).unwrap();
        assert_eq!(result.unwrap(), Some(expected));
    }

    #[test]
    fn decrypts_archive_name_seeds_from_local_runtime_resources() {
        let Some(root) = std::env::var_os("CS2_SAMPLE_ROOT").map(std::path::PathBuf::from) else {
            return;
        };
        let catalog = root.join("games");
        let root = if catalog.is_dir() { catalog } else { root };
        for (relative, expected) in [
            ("cs2_full_v401/system/cs2_open.exe", 0x1658_0a97),
            (
                "\u{725b}\u{987f}\u{4e0e}\u{82f9}\u{679c}\u{6811}/cs2.exe",
                0x1cf6_43b4,
            ),
            (
                "[170526][NEKO WORKs] \u{30cd}\u{30b3}\u{3071}\u{3089} vol.3 steam\u{7248} (files)/nekopara_vol3/NEKOPARAvol3.exe",
                0x0f6b_b0ae,
            ),
            (
                "ISLAND/ISLAND.exe",
                0x0878_7c5d,
            ),
            ("Yukikoi Melt/YukikoiMelt.exe", 0x23a8_93a2),
            (
                "\u{679c}\u{3064}\u{308b}\u{3053}\u{3068}\u{306a}\u{304d}\u{672a}\u{6765}\u{3088}\u{308a}/Hatsumira.exe",
                0xe113_742d,
            ),
        ] {
            let path = root.join(relative);
            if path.is_file() {
                assert_eq!(archive_name_seed(&path).unwrap(), Some(expected));
                assert_eq!(archive_name_seed_from_pe(&std::fs::read(path).unwrap()).unwrap(), Some(expected));
            }
        }
    }
}
