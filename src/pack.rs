//! Small helpers shared by the read-only document parsers: a zip reader for
//! OOXML / EPUB packages, base64 for inline images and a few XML/LE accessors.
//!
//! Everything here is deliberately dependency-light: packages produced by Word,
//! Excel, PowerPoint and common EPUB tools use deflate only, no zip64, no
//! encryption.

use crate::error::ApiError;
use quick_xml::events::{BytesRef, BytesStart};
use quick_xml::XmlVersion;
use std::io::Read;

pub const MAX_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_TEXT: usize = 4 * 1024 * 1024;
pub const MAX_ZIP_ENTRY: usize = 32 * 1024 * 1024;
pub const MAX_IMAGE: usize = 4 * 1024 * 1024;

/// Refuse oversized files early; the parsers stream from memory anyway.
pub fn check_file(data_len: u64) -> Result<(), ApiError> {
    if data_len > MAX_BYTES {
        return Err(ApiError::new(413, "文档超过 64MB，无法预览"));
    }
    Ok(())
}

/// quick-xml reports `&amp;` / `&#65;` as a separate `Event::GeneralRef`, so a
/// Text-only reader silently drops them. Resolve the predefined and numeric
/// references into the destination string.
pub fn push_ref(out: &mut String, entity: &BytesRef) {
    if let Ok(Some(ch)) = entity.resolve_char_ref() {
        out.push(ch);
        return;
    }
    match &**entity {
        "amp" => out.push('&'),
        "lt" => out.push('<'),
        "gt" => out.push('>'),
        "quot" => out.push('"'),
        "apos" => out.push('\''),
        _ => {}
    }
}

pub fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(triple >> 18) as usize & 63] as char);
        out.push(TABLE[(triple >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(triple >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[triple as usize & 63] as char } else { '=' });
    }
    out
}

pub fn image_mime(name: &str) -> Option<&'static str> {
    let ext = name.rsplit('.').next()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" | "jpe" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "tif" | "tiff" => "image/tiff",
        _ => return None,
    })
}

pub fn attr(e: &BytesStart, name: &str) -> Option<String> {
    for item in e.attributes().with_checks(false).flatten() {
        if item.key.local_name().as_ref() == name {
            return Some(
                item.normalized_value(XmlVersion::Implicit1_0)
                    .map(|value| value.into_owned())
                    .unwrap_or_else(|_| item.value.to_string()),
            );
        }
    }
    None
}

/// Match the qualified attribute name, e.g. `r:id` (the local name alone is
/// ambiguous because OOXML elements often carry both `id` and `r:id`).
pub fn attr_q(e: &BytesStart, name: &str) -> Option<String> {
    for item in e.attributes().with_checks(false).flatten() {
        if item.key.as_ref().eq_ignore_ascii_case(name) {
            return Some(
                item.normalized_value(XmlVersion::Implicit1_0)
                    .map(|value| value.into_owned())
                    .unwrap_or_else(|_| item.value.to_string()),
            );
        }
    }
    None
}

pub fn le_u16(data: &[u8], at: usize) -> Option<u16> {
    let slice = data.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

pub fn le_u32(data: &[u8], at: usize) -> Option<u32> {
    let slice = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Just enough of a zip reader for OOXML / EPUB packages: the central
/// directory is located through the end-of-central-directory record and
/// entries are inflated on demand.
pub struct Zip<'a> {
    data: &'a [u8],
}

impl<'a> Zip<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    /// Read one entry by name (case-insensitive, forward slashes).
    pub fn entry(&self, name: &str) -> Option<Vec<u8>> {
        let (count, offset) = self.directory()?;
        let mut pos = offset;
        for _ in 0..count {
            if le_u32(self.data, pos)? != 0x0201_4b50 {
                return None;
            }
            let method = le_u16(self.data, pos + 10)?;
            let compressed = le_u32(self.data, pos + 20)? as usize;
            let uncompressed = le_u32(self.data, pos + 24)? as usize;
            let name_len = le_u16(self.data, pos + 28)? as usize;
            let extra_len = le_u16(self.data, pos + 30)? as usize;
            let comment_len = le_u16(self.data, pos + 32)? as usize;
            let local = le_u32(self.data, pos + 42)? as usize;
            let entry_name = self.data.get(pos + 46..pos + 46 + name_len)?;
            let is_target = entry_name.eq_ignore_ascii_case(name.as_bytes());
            pos += 46 + name_len + extra_len + comment_len;
            if !is_target {
                continue;
            }
            if uncompressed > MAX_ZIP_ENTRY || compressed > MAX_ZIP_ENTRY {
                return None;
            }
            if le_u32(self.data, local)? != 0x0403_4b50 {
                return None;
            }
            let local_name = le_u16(self.data, local + 26)? as usize;
            let local_extra = le_u16(self.data, local + 28)? as usize;
            let start = local + 30 + local_name + local_extra;
            let raw = self.data.get(start..start + compressed)?;
            return match method {
                0 => Some(raw.to_vec()),
                8 => {
                    let mut out = Vec::with_capacity(uncompressed.min(MAX_ZIP_ENTRY));
                    let mut decoder = flate2::read::DeflateDecoder::new(raw);
                    decoder
                        .by_ref()
                        .take(MAX_ZIP_ENTRY as u64 + 1)
                        .read_to_end(&mut out)
                        .ok()?;
                    (out.len() <= MAX_ZIP_ENTRY).then_some(out)
                }
                _ => None,
            };
        }
        None
    }

    /// All entry names, in central-directory order. Used when a package has no
    /// reliable index (PowerPoint slides) and names must be numbered manually.
    pub fn names(&self) -> Vec<String> {
        let mut names = Vec::new();
        let Some((count, offset)) = self.directory() else { return names };
        let mut pos = offset;
        for _ in 0..count {
            let Some(signature) = le_u32(self.data, pos) else { break };
            if signature != 0x0201_4b50 {
                break;
            }
            let Some(name_len) = le_u16(self.data, pos + 28) else { break };
            let Some(extra_len) = le_u16(self.data, pos + 30) else { break };
            let Some(comment_len) = le_u16(self.data, pos + 32) else { break };
            if let Some(raw) = self
                .data
                .get(pos + 46..pos + 46 + name_len as usize)
            {
                names.push(String::from_utf8_lossy(raw).to_string());
            }
            pos += 46 + name_len as usize + extra_len as usize + comment_len as usize;
        }
        names
    }

    fn directory(&self) -> Option<(usize, usize)> {
        let end = self.data.len();
        if end < 22 {
            return None;
        }
        let floor = end.saturating_sub(65_557);
        let mut pos = end - 22;
        loop {
            if le_u32(self.data, pos) == Some(0x0605_4b50) {
                let count = le_u16(self.data, pos + 10)? as usize;
                let offset = le_u32(self.data, pos + 16)? as usize;
                return Some((count, offset));
            }
            if pos == floor {
                return None;
            }
            pos -= 1;
        }
    }
}

/// Id -> target for an OOXML / OPF relationships part. External targets keep
/// their URL; they are never opened.
pub fn relationships(xml: &[u8]) -> std::collections::HashMap<String, String> {
    use quick_xml::events::Event;
    use quick_xml::Reader;
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut map = std::collections::HashMap::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "Relationship" {
                    let id = attr(&e, "Id").unwrap_or_default();
                    let target = attr(&e, "Target").unwrap_or_default();
                    if !id.is_empty() && !target.is_empty() {
                        map.insert(id, target);
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    map
}

/// Resolve `href` (as written in OPF / XHTML) against `base` (a zip folder).
/// Returns a normalized forward-slash entry path.
pub fn resolve_entry(base: &str, href: &str) -> Option<String> {
    let href = href.split(['#', '?']).next().unwrap_or("");
    if href.is_empty() {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(href)
        .decode_utf8_lossy()
        .replace('\\', "/");
    let mut parts: Vec<&str> = if decoded.starts_with('/') {
        Vec::new()
    } else {
        base.split('/').filter(|part| !part.is_empty()).collect()
    };
    for segment in decoded.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Parent folder of a zip entry path (`a/b/c.xml` -> `a/b`).
pub fn entry_dir(name: &str) -> &str {
    name.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}
