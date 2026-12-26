//! Minimal APK inspection: read `AndroidManifest.xml` (Android binary XML / AXML) from
//! an APK zip to recover the `package` and `split` attributes, and group APK files by
//! package so split APKs are installed together with `adb install-multiple`.
//!
//! Only what the installer needs is parsed: the string pool and the first start element
//! (`<manifest>`). No Android SDK / aapt2 dependency required.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

const RES_XML_TYPE: u16 = 0x0003;
const RES_STRING_POOL_TYPE: u16 = 0x0001;
const RES_XML_START_ELEMENT_TYPE: u16 = 0x0102;
const NO_INDEX: u32 = 0xFFFF_FFFF;
const TYPE_STRING: u8 = 0x03;
/// Guards against zip bombs / hostile uploads with a giant manifest entry.
const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ManifestInfo {
    pub package: Option<String>,
    pub split: Option<String>,
}

/// A set of APK files belonging to one package (a single APK or a split-APK set), or a
/// single APK whose manifest could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallGroup {
    pub package: Option<String>,
    pub files: Vec<PathBuf>,
}

impl InstallGroup {
    pub fn label(&self) -> String {
        self.package
            .clone()
            .unwrap_or_else(|| "<unknown package>".to_string())
    }
}

/// Group APKs by their manifest `package`, preserving first-seen order. APKs whose
/// package cannot be parsed become their own single-file group.
pub fn group_apks(apks: &[PathBuf]) -> Vec<InstallGroup> {
    let mut groups: Vec<InstallGroup> = Vec::new();
    let mut index_by_package: HashMap<String, usize> = HashMap::new();

    for apk in apks {
        match read_apk_manifest(apk).ok().and_then(|info| info.package) {
            Some(pkg) => {
                if let Some(&idx) = index_by_package.get(&pkg) {
                    groups[idx].files.push(apk.clone());
                } else {
                    index_by_package.insert(pkg.clone(), groups.len());
                    groups.push(InstallGroup {
                        package: Some(pkg),
                        files: vec![apk.clone()],
                    });
                }
            }
            None => groups.push(InstallGroup {
                package: None,
                files: vec![apk.clone()],
            }),
        }
    }
    groups
}

/// Open an APK (zip) file and parse its `AndroidManifest.xml`.
pub fn read_apk_manifest(apk_path: &Path) -> Result<ManifestInfo, String> {
    let file = File::open(apk_path).map_err(|e| format!("open {}: {e}", apk_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("{} is not a valid APK/zip: {e}", apk_path.display()))?;
    let entry = archive.by_name("AndroidManifest.xml").map_err(|e| {
        format!(
            "{} has no AndroidManifest.xml: {e}",
            apk_path.display()
        )
    })?;
    let mut data = Vec::new();
    entry
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("read AndroidManifest.xml from {}: {e}", apk_path.display()))?;
    if data.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(format!(
            "AndroidManifest.xml in {} exceeds {MAX_MANIFEST_BYTES} bytes",
            apk_path.display()
        ));
    }
    parse_manifest(&data).map_err(|e| format!("{}: {e}", apk_path.display()))
}

/// Parse binary `AndroidManifest.xml` bytes and return `package` / `split`.
pub fn parse_manifest(data: &[u8]) -> Result<ManifestInfo, String> {
    let chunk_type = u16_at(data, 0)?;
    if chunk_type != RES_XML_TYPE {
        return Err(format!(
            "not an Android binary XML document (chunk type 0x{chunk_type:04x})"
        ));
    }
    let header_size = u16_at(data, 2)? as usize;
    let total_size = u32_at(data, 4)? as usize;
    if total_size < 8 || total_size > data.len() {
        return Err(format!(
            "invalid AXML document size {total_size} ({} bytes available)",
            data.len()
        ));
    }
    let doc = &data[..total_size];

    let mut offset = if header_size >= 8 { header_size } else { 8 };
    let mut strings: Option<Vec<String>> = None;

    while offset + 8 <= doc.len() {
        let ctype = u16_at(doc, offset)?;
        let chdr = u16_at(doc, offset + 2)? as usize;
        let csize = u32_at(doc, offset + 4)? as usize;
        if csize < 8 || chdr < 8 || chdr > csize || offset + csize > doc.len() {
            return Err(format!("malformed AXML chunk at offset {offset}"));
        }
        let chunk = &doc[offset..offset + csize];
        match ctype {
            RES_STRING_POOL_TYPE => {
                strings = Some(parse_string_pool(chunk)?);
            }
            RES_XML_START_ELEMENT_TYPE => {
                let pool = strings
                    .as_ref()
                    .ok_or("AXML start element appeared before the string pool")?;
                return parse_start_element(chunk, pool);
            }
            _ => {}
        }
        offset += csize;
    }
    Err("no start element found in AndroidManifest.xml".to_string())
}

fn parse_string_pool(chunk: &[u8]) -> Result<Vec<String>, String> {
    if chunk.len() < 28 {
        return Err("truncated string pool header".to_string());
    }
    let header_size = u16_at(chunk, 2)? as usize;
    let string_count = u32_at(chunk, 8)? as usize;
    let flags = u32_at(chunk, 16)?;
    let strings_start = u32_at(chunk, 20)? as usize;

    if header_size < 28 || header_size > chunk.len() {
        return Err("invalid string pool header size".to_string());
    }
    let is_utf8 = flags & 0x100 != 0;
    let offsets_bytes = string_count
        .checked_mul(4)
        .ok_or("string pool too large")?;
    let offsets_end = header_size
        .checked_add(offsets_bytes)
        .ok_or("string pool too large")?;
    if offsets_end > chunk.len() {
        return Err("string pool offsets out of bounds".to_string());
    }

    let mut strings = Vec::with_capacity(string_count);
    for i in 0..string_count {
        let rel = u32_at(chunk, header_size + i * 4)? as usize;
        let mut pos = strings_start
            .checked_add(rel)
            .ok_or("string offset overflow")?;
        if pos >= chunk.len() {
            return Err(format!("string {i} offset is out of bounds"));
        }
        if is_utf8 {
            // First length = UTF-16 code units, second length = UTF-8 byte count.
            let (_utf16_len, used) = read_len8(chunk, pos)?;
            pos += used;
            let (byte_len, used) = read_len8(chunk, pos)?;
            pos += used;
            let end = pos.checked_add(byte_len).ok_or("string length overflow")?;
            if end > chunk.len() {
                return Err(format!("string {i} data is out of bounds"));
            }
            strings.push(String::from_utf8_lossy(&chunk[pos..end]).into_owned());
        } else {
            let (utf16_len, used) = read_len16(chunk, pos)?;
            pos += used;
            let byte_len = utf16_len.checked_mul(2).ok_or("string length overflow")?;
            let end = pos.checked_add(byte_len).ok_or("string length overflow")?;
            if end > chunk.len() {
                return Err(format!("string {i} data is out of bounds"));
            }
            let units: Vec<u16> = chunk[pos..end]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            strings.push(String::from_utf16_lossy(&units));
        }
    }
    Ok(strings)
}

fn parse_start_element(chunk: &[u8], strings: &[String]) -> Result<ManifestInfo, String> {
    // ResXMLTree_node: 16 bytes (header 8 + lineNumber 4 + comment 4)
    // ResXMLTree_attrExt: 20 bytes starting at offset 16
    if chunk.len() < 36 {
        return Err("truncated AXML start element".to_string());
    }
    let name_idx = u32_at(chunk, 20)? as usize;
    let element_name = strings
        .get(name_idx)
        .ok_or("start element name index out of range")?;
    if element_name != "manifest" {
        return Err(format!(
            "first element is <{element_name}>, expected <manifest>"
        ));
    }

    let attr_start = u16_at(chunk, 24)? as usize;
    let attr_size = u16_at(chunk, 26)? as usize;
    let attr_count = u16_at(chunk, 28)? as usize;
    if attr_size < 20 {
        return Err(format!("invalid AXML attribute size {attr_size}"));
    }
    // attributeStart is relative to the start of ResXMLTree_attrExt (offset 16).
    let attrs_base = 16usize
        .checked_add(attr_start)
        .ok_or("attribute offset overflow")?;

    let mut info = ManifestInfo::default();
    for i in 0..attr_count {
        let attr_off = attrs_base
            .checked_add(i.checked_mul(attr_size).ok_or("attribute offset overflow")?)
            .ok_or("attribute offset overflow")?;
        if attr_off + 20 > chunk.len() {
            return Err(format!("attribute {i} is out of bounds"));
        }
        let ns = u32_at(chunk, attr_off)?;
        let attr_name_idx = u32_at(chunk, attr_off + 4)? as usize;
        let raw_value = u32_at(chunk, attr_off + 8)?;
        let data_type = chunk[attr_off + 15];
        let data = u32_at(chunk, attr_off + 16)?;

        // `package` and `split` are un-namespaced attributes on <manifest>.
        if ns != NO_INDEX {
            continue;
        }
        let Some(attr_name) = strings.get(attr_name_idx) else {
            continue;
        };
        let value_idx = if raw_value != NO_INDEX {
            Some(raw_value as usize)
        } else if data_type == TYPE_STRING {
            Some(data as usize)
        } else {
            None
        };
        let Some(value) = value_idx.and_then(|idx| strings.get(idx)) else {
            continue;
        };
        match attr_name.as_str() {
            "package" => info.package = Some(value.clone()),
            "split" => info.split = Some(value.clone()),
            _ => {}
        }
    }

    match info.package.as_deref() {
        Some(pkg) if !pkg.is_empty() => Ok(info),
        _ => Err("manifest element has no package attribute".to_string()),
    }
}

fn read_len8(data: &[u8], pos: usize) -> Result<(usize, usize), String> {
    let first = *data
        .get(pos)
        .ok_or("truncated string length in string pool")?;
    if first & 0x80 != 0 {
        let second = *data
            .get(pos + 1)
            .ok_or("truncated string length in string pool")?;
        Ok((
            (((first & 0x7f) as usize) << 8) | second as usize,
            2,
        ))
    } else {
        Ok((first as usize, 1))
    }
}

fn read_len16(data: &[u8], pos: usize) -> Result<(usize, usize), String> {
    let first = u16_at(data, pos).map_err(|_| "truncated string length in string pool")?;
    if first & 0x8000 != 0 {
        let second =
            u16_at(data, pos + 2).map_err(|_| "truncated string length in string pool")?;
        Ok(((((first & 0x7fff) as usize) << 16) | second as usize, 4))
    } else {
        Ok((first as usize, 2))
    }
}

fn u16_at(data: &[u8], offset: usize) -> Result<u16, String> {
    let bytes = data
        .get(offset..offset + 2)
        .ok_or_else(|| format!("unexpected end of AXML data at offset {offset}"))?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn u32_at(data: &[u8], offset: usize) -> Result<u32, String> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| format!("unexpected end of AXML data at offset {offset}"))?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Build a string pool chunk (UTF-8 or UTF-16) for tests.
    fn string_pool(strings: &[&str], utf8: bool) -> Vec<u8> {
        let mut data = Vec::new();
        let mut offsets = Vec::new();
        for s in strings {
            offsets.push(data.len() as u32);
            let units: Vec<u16> = s.encode_utf16().collect();
            if utf8 {
                assert!(units.len() < 0x80, "test strings stay in short-length form");
                assert!(s.len() < 0x80);
                data.push(units.len() as u8);
                data.push(s.len() as u8);
                data.extend_from_slice(s.as_bytes());
                data.push(0);
            } else {
                data.extend_from_slice(&(units.len() as u16).to_le_bytes());
                for u in units {
                    data.extend_from_slice(&u.to_le_bytes());
                }
                data.extend_from_slice(&0u16.to_le_bytes());
            }
        }
        while data.len() % 4 != 0 {
            data.push(0);
        }
        let header_size: usize = 28;
        let strings_start = header_size + offsets.len() * 4;
        let size = strings_start + data.len();
        let mut out = Vec::new();
        out.extend_from_slice(&RES_STRING_POOL_TYPE.to_le_bytes());
        out.extend_from_slice(&(header_size as u16).to_le_bytes());
        out.extend_from_slice(&(size as u32).to_le_bytes());
        out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // styleCount
        out.extend_from_slice(&(if utf8 { 0x100u32 } else { 0 }).to_le_bytes());
        out.extend_from_slice(&(strings_start as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // stylesStart
        for o in &offsets {
            out.extend_from_slice(&o.to_le_bytes());
        }
        out.extend_from_slice(&data);
        out
    }

    /// Build a start-element chunk with un-namespaced string attributes.
    /// `attrs` are `(ns, name_string_index, value_string_index)`.
    fn start_element(name_idx: u32, attrs: &[(u32, u32, u32)]) -> Vec<u8> {
        let size = 36 + 20 * attrs.len();
        let mut out = Vec::new();
        out.extend_from_slice(&RES_XML_START_ELEMENT_TYPE.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes()); // headerSize
        out.extend_from_slice(&(size as u32).to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // lineNumber
        out.extend_from_slice(&NO_INDEX.to_le_bytes()); // comment
        out.extend_from_slice(&NO_INDEX.to_le_bytes()); // attrExt.ns
        out.extend_from_slice(&name_idx.to_le_bytes()); // attrExt.name
        out.extend_from_slice(&20u16.to_le_bytes()); // attributeStart (relative to attrExt)
        out.extend_from_slice(&20u16.to_le_bytes()); // attributeSize
        out.extend_from_slice(&(attrs.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // idIndex
        out.extend_from_slice(&0u16.to_le_bytes()); // classIndex
        out.extend_from_slice(&0u16.to_le_bytes()); // styleIndex
        for (ns, name, value) in attrs {
            out.extend_from_slice(&ns.to_le_bytes());
            out.extend_from_slice(&name.to_le_bytes());
            out.extend_from_slice(&value.to_le_bytes()); // rawValue
            out.extend_from_slice(&8u16.to_le_bytes()); // typedValue.size
            out.push(0); // res0
            out.push(TYPE_STRING);
            out.extend_from_slice(&value.to_le_bytes()); // typedValue.data
        }
        out
    }

    fn document(pool: Vec<u8>, element: Vec<u8>) -> Vec<u8> {
        let total = 8 + pool.len() + element.len();
        let mut out = Vec::new();
        out.extend_from_slice(&RES_XML_TYPE.to_le_bytes());
        out.extend_from_slice(&8u16.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&pool);
        out.extend_from_slice(&element);
        out
    }

    fn sample_manifest(utf8: bool, with_ns_noise: bool) -> Vec<u8> {
        // 0 package, 1 com.example.hello, 2 manifest, 3 split, 4 config.arm64_v8a,
        // 5 android, 6 noise
        let strings = [
            "package",
            "com.example.hello",
            "manifest",
            "split",
            "config.arm64_v8a",
            "android",
            "noise",
        ];
        let mut attrs = vec![
            (NO_INDEX, 0, 1),
            (NO_INDEX, 3, 4),
            // namespaced `package` must be ignored (first one wins anyway, make it decoy-free)
            (6, 0, 1),
        ];
        if !with_ns_noise {
            attrs.pop();
        }
        let pool = string_pool(&strings, utf8);
        let elem = start_element(2, &attrs);
        document(pool, elem)
    }

    #[test]
    fn parses_utf8_manifest() {
        let info = parse_manifest(&sample_manifest(true, false)).unwrap();
        assert_eq!(info.package.as_deref(), Some("com.example.hello"));
        assert_eq!(info.split.as_deref(), Some("config.arm64_v8a"));
    }

    #[test]
    fn parses_utf16_manifest_with_long_strings() {
        let long_pkg = "com.example.".to_string() + &"x".repeat(200);
        let strings = ["package", long_pkg.as_str(), "manifest"];
        let pool = string_pool(&strings, false);
        let elem = start_element(2, &[(NO_INDEX, 0, 1)]);
        let doc = document(pool, elem);
        let info = parse_manifest(&doc).unwrap();
        assert_eq!(info.package.as_deref(), Some(long_pkg.as_str()));
        assert_eq!(info.split, None);
    }

    #[test]
    fn ignores_namespaced_attributes() {
        let info = parse_manifest(&sample_manifest(true, true)).unwrap();
        assert_eq!(info.package.as_deref(), Some("com.example.hello"));
    }

    #[test]
    fn manifest_without_package_is_error() {
        let pool = string_pool(&["manifest", "split", "config"], false);
        let elem = start_element(0, &[(NO_INDEX, 1, 2)]);
        let err = parse_manifest(&document(pool, elem)).unwrap_err();
        assert!(err.contains("no package attribute"), "{err}");
    }

    #[test]
    fn wrong_root_element_is_error() {
        let pool = string_pool(&["application", "package", "com.example"], true);
        let elem = start_element(0, &[(NO_INDEX, 1, 2)]);
        let err = parse_manifest(&document(pool, elem)).unwrap_err();
        assert!(err.contains("expected <manifest>"), "{err}");
    }

    #[test]
    fn malformed_inputs_error_without_panicking() {
        assert!(parse_manifest(&[]).is_err());
        assert!(parse_manifest(b"not axml at all").is_err());
        // Truncated versions of a valid document.
        let valid = sample_manifest(true, false);
        for cut in [1, 4, 7, 8, 12, 20, 40, valid.len() - 1] {
            assert!(parse_manifest(&valid[..cut]).is_err(), "cut at {cut}");
        }
        // Root says size is large.
        let mut huge = valid.clone();
        huge[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_manifest(&huge).is_err());
        // Zero-sized string pool chunk.
        let mut zero_chunk = valid.clone();
        zero_chunk[8 + 4..8 + 8].copy_from_slice(&0u32.to_le_bytes());
        assert!(parse_manifest(&zero_chunk).is_err());
    }

    fn write_apk(path: &Path, manifest: &[u8]) {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file("AndroidManifest.xml", opts).unwrap();
        writer.write_all(manifest).unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn reads_manifest_from_apk_zip_and_groups_splits() {
        let dir = tempfile::tempdir().unwrap();
        let hello_base = dir.path().join("hello-base.apk");
        let hello_split = dir.path().join("hello-split.apk");
        let other = dir.path().join("other.apk");
        let broken = dir.path().join("broken.apk");

        let hello_manifest = {
            let strings = ["package", "com.example.hello", "manifest"];
            document(
                string_pool(&strings, true),
                start_element(2, &[(NO_INDEX, 0, 1)]),
            )
        };
        let split_manifest = {
            let strings = ["package", "com.example.hello", "manifest", "split", "config.en"];
            document(
                string_pool(&strings, true),
                start_element(2, &[(NO_INDEX, 0, 1), (NO_INDEX, 3, 4)]),
            )
        };
        let other_manifest = {
            let strings = ["package", "com.example.other", "manifest"];
            document(
                string_pool(&strings, false),
                start_element(2, &[(NO_INDEX, 0, 1)]),
            )
        };

        write_apk(&hello_base, &hello_manifest);
        write_apk(&hello_split, &split_manifest);
        write_apk(&other, &other_manifest);
        std::fs::write(&broken, b"not a zip").unwrap();

        let info = read_apk_manifest(&hello_split).unwrap();
        assert_eq!(info.package.as_deref(), Some("com.example.hello"));
        assert_eq!(info.split.as_deref(), Some("config.en"));

        let groups = group_apks(&[
            hello_base.clone(),
            hello_split.clone(),
            other.clone(),
            broken.clone(),
            dir.path().join("missing.apk"),
        ]);
        assert_eq!(groups.len(), 4);

        assert_eq!(groups[0].package.as_deref(), Some("com.example.hello"));
        assert_eq!(groups[0].files, vec![hello_base, hello_split]);
        assert_eq!(groups[1].package.as_deref(), Some("com.example.other"));
        assert_eq!(groups[1].files, vec![other]);
        assert_eq!(groups[2].package, None);
        assert_eq!(groups[2].files, vec![broken]);
        assert_eq!(groups[3].package, None);
        assert_eq!(groups[3].files.len(), 1);
    }
}
