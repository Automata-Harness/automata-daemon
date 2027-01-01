//! Content-addressed attachment blob store for one session.
//!
//! Bytes are stored under their Blake3 digest; messages and events carry only
//! the small digest reference and metadata, never base64 payloads. Names are
//! display-only and sanitised; stored paths are generated from the digest so a
//! pasted filename cannot escape the store.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use replen_base::replen_proto::serde_json::{self, Value, json};

/// Maximum bytes accepted for one attachment.
pub const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;

/// Maximum distinct attachments kept per session.
pub const MAX_ATTACHMENTS_PER_SESSION: usize = 128;

/// Maximum total stored bytes per session.
pub const MAX_ATTACHMENT_TOTAL_BYTES: u64 = 256 * 1024 * 1024;

/// Broad attachment kind used by the composer and provider routing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentKind {
    /// Raster image (PNG, JPEG, GIF, `WebP`).
    Image,
    /// Video container (`MP4`, `WebM`).
    Video,
    /// Plain text or source file.
    Text,
    /// Any other binary file.
    File,
}

impl AttachmentKind {
    /// Stable spelling stored in metadata and shown on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Text => "text",
            Self::File => "file",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "image" => Some(Self::Image),
            "video" => Some(Self::Video),
            "text" => Some(Self::Text),
            "file" => Some(Self::File),
            _ => None,
        }
    }
}

/// Metadata for one stored attachment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentRecord {
    /// Blake3 digest in lowercase hex; also the blob filename.
    pub id: String,
    /// Sanitised display filename.
    pub name: String,
    /// Sniffed MIME type.
    pub mime: String,
    /// Broad kind for routing.
    pub kind: AttachmentKind,
    /// Byte length.
    pub bytes: u64,
    /// Image width in pixels, when sniffed from the bytes.
    pub width: Option<u32>,
    /// Image height in pixels, when sniffed from the bytes.
    pub height: Option<u32>,
    /// Video duration in milliseconds, when parsed from the container.
    pub duration_ms: Option<u64>,
    /// Creation time in milliseconds since the Unix epoch.
    pub created_at_ms: i64,
}

/// Content-addressed store rooted at one directory.
#[derive(Clone, Debug)]
pub struct AttachmentStore {
    root: PathBuf,
}

impl AttachmentStore {
    /// Open or create a store rooted at root.
    ///
    /// # Errors
    /// Returns a message when the root directory cannot be created.
    pub fn open(root: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(&root).map_err(|error| format!("{}: {error}", root.display()))?;
        for entry in fs::read_dir(&root).map_err(|error| format!("{}: {error}", root.display()))? {
            let entry = entry.map_err(|error| format!("{}: {error}", root.display()))?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("tmp") {
                fs::remove_file(&path).map_err(|error| format!("{}: {error}", path.display()))?;
            }
        }
        Ok(Self { root })
    }

    /// Root directory of this store.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn blob_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.blob"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    /// Store bytes, deduplicating identical content by digest.
    ///
    /// # Errors
    /// Returns a message for empty/oversize payloads or storage failures.
    pub fn put(
        &self,
        bytes: &[u8],
        filename: &str,
        now_ms: i64,
    ) -> Result<AttachmentRecord, String> {
        if bytes.is_empty() {
            return Err(String::from("attachment must not be empty"));
        }
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "attachment is {} bytes, above the {MAX_ATTACHMENT_BYTES} byte limit",
                bytes.len()
            ));
        }
        let id = blake3::hash(bytes).to_hex().to_string();
        let blob = self.blob_path(&id);
        if !blob.exists() {
            let existing = self.list()?;
            if existing.len() >= MAX_ATTACHMENTS_PER_SESSION {
                return Err(format!(
                    "attachment quota exceeded: at most {MAX_ATTACHMENTS_PER_SESSION} attachments per session"
                ));
            }
            let total = existing.iter().map(|record| record.bytes).sum::<u64>();
            let added = bytes.len() as u64;
            if total.saturating_add(added) > MAX_ATTACHMENT_TOTAL_BYTES {
                return Err(format!(
                    "attachment quota exceeded: {total}+{added} bytes exceeds {MAX_ATTACHMENT_TOTAL_BYTES} per session"
                ));
            }
            let temp = self.root.join(format!("{id}.blob.tmp"));
            let mut file =
                fs::File::create(&temp).map_err(|error| format!("{}: {error}", temp.display()))?;
            file.write_all(bytes)
                .map_err(|error| format!("{}: {error}", temp.display()))?;
            file.sync_all()
                .map_err(|error| format!("{}: {error}", temp.display()))?;
            fs::rename(&temp, &blob).map_err(|error| format!("{}: {error}", blob.display()))?;
        }
        fs::set_permissions(&blob, fs::Permissions::from_mode(0o444))
            .map_err(|error| format!("{}: {error}", blob.display()))?;
        let (mime, kind) = sniff(bytes);
        let (width, height) = if kind == AttachmentKind::Image {
            image_dimensions(&mime, bytes)
                .map_or((None, None), |(width, height)| (Some(width), Some(height)))
        } else {
            (None, None)
        };
        let duration_ms = if kind == AttachmentKind::Video {
            video_duration_ms(bytes)
        } else {
            None
        };
        let record = AttachmentRecord {
            id,
            name: sanitize_name(filename),
            mime,
            kind,
            bytes: bytes.len() as u64,
            width,
            height,
            duration_ms,
            created_at_ms: now_ms,
        };
        let meta = self.meta_path(&record.id);
        if !meta.exists() {
            let body = json!({
                "version": 1,
                "id": record.id,
                "name": record.name,
                "mime": record.mime,
                "kind": record.kind.as_str(),
                "bytes": record.bytes,
                "width": record.width,
                "height": record.height,
                "duration_ms": record.duration_ms,
                "created_at_ms": record.created_at_ms,
            });
            let temp = self.root.join(format!("{}.json.tmp", record.id));
            fs::write(&temp, body.to_string())
                .map_err(|error| format!("{}: {error}", temp.display()))?;
            fs::rename(&temp, &meta).map_err(|error| format!("{}: {error}", meta.display()))?;
        }
        Ok(record)
    }

    /// Read and verify the blob for an id.
    ///
    /// # Errors
    /// Returns a message when the blob is missing or its digest changed.
    pub fn get(&self, id: &str) -> Result<Vec<u8>, String> {
        validate_id(id)?;
        let bytes =
            fs::read(self.blob_path(id)).map_err(|error| format!("attachment {id}: {error}"))?;
        let digest = blake3::hash(&bytes).to_hex().to_string();
        if digest != id {
            return Err(format!(
                "attachment {id}: digest mismatch (stored bytes changed)"
            ));
        }
        Ok(bytes)
    }

    /// Read metadata for an id.
    ///
    /// # Errors
    /// Returns a message when metadata is missing or malformed.
    pub fn metadata(&self, id: &str) -> Result<AttachmentRecord, String> {
        validate_id(id)?;
        let text = fs::read_to_string(self.meta_path(id))
            .map_err(|error| format!("attachment {id}: {error}"))?;
        let value: Value = serde_json::from_str(&text)
            .map_err(|error| format!("attachment {id}: malformed metadata: {error}"))?;
        let kind = value
            .get("kind")
            .and_then(Value::as_str)
            .and_then(AttachmentKind::parse)
            .ok_or_else(|| format!("attachment {id}: missing kind"))?;
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("attachment")
            .to_owned();
        let mime = value
            .get("mime")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream")
            .to_owned();
        Ok(AttachmentRecord {
            id: id.to_owned(),
            name,
            mime,
            kind,
            bytes: value.get("bytes").and_then(Value::as_u64).unwrap_or(0),
            width: value
                .get("width")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok()),
            height: value
                .get("height")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok()),
            duration_ms: value.get("duration_ms").and_then(Value::as_u64),
            created_at_ms: value
                .get("created_at_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        })
    }

    /// List stored attachments, newest first.
    ///
    /// # Errors
    /// Returns a message when the directory cannot be read or metadata is malformed.
    pub fn list(&self) -> Result<Vec<AttachmentRecord>, String> {
        let mut out = Vec::new();
        for entry in
            fs::read_dir(&self.root).map_err(|error| format!("{}: {error}", self.root.display()))?
        {
            let entry = entry.map_err(|error| format!("{}: {error}", self.root.display()))?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if let Ok(record) = self.metadata(id) {
                out.push(record);
            }
        }
        out.sort_by(|a, b| {
            b.created_at_ms
                .cmp(&a.created_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }
}

impl AttachmentStore {
    fn upload_part(&self, upload_id: &str) -> PathBuf {
        self.root.join(format!(".upload-{upload_id}.part"))
    }

    fn upload_meta(&self, upload_id: &str) -> PathBuf {
        self.root.join(format!(".upload-{upload_id}.json"))
    }

    /// Begin or resume a chunked upload session and return the bytes already
    /// staged at the requested offset.
    ///
    /// # Errors
    /// Returns a message for an invalid upload id or storage failure.
    pub fn upload_begin(&self, upload_id: &str, filename: &str) -> Result<u64, String> {
        validate_upload_id(upload_id)?;
        let part = self.upload_part(upload_id);
        let meta = self.upload_meta(upload_id);
        if part.exists() && meta.exists() {
            return Ok(fs::metadata(&part)
                .map_err(|error| format!("{}: {error}", part.display()))?
                .len());
        }
        let body = json!({"version": 1, "name": sanitize_name(filename)});
        fs::write(&meta, body.to_string())
            .map_err(|error| format!("{}: {error}", meta.display()))?;
        fs::write(&part, b"").map_err(|error| format!("{}: {error}", part.display()))?;
        Ok(0)
    }

    /// Append one chunk at the exact current offset of a resumable upload.
    ///
    /// # Errors
    /// Returns a message when the id, offset, size or write fails.
    pub fn upload_chunk(&self, upload_id: &str, offset: u64, bytes: &[u8]) -> Result<u64, String> {
        validate_upload_id(upload_id)?;
        if bytes.is_empty() {
            return Err(String::from("upload chunk must not be empty"));
        }
        let part = self.upload_part(upload_id);
        if !part.exists() || !self.upload_meta(upload_id).exists() {
            return Err(format!("upload {upload_id} has not been started"));
        }
        let current = fs::metadata(&part)
            .map_err(|error| format!("{}: {error}", part.display()))?
            .len();
        if offset != current {
            return Err(format!(
                "upload {upload_id} offset {offset} does not match staged length {current}"
            ));
        }
        let next = current
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| String::from("upload size overflow"))?;
        if next > MAX_ATTACHMENT_BYTES as u64 {
            return Err(format!(
                "upload exceeds the {MAX_ATTACHMENT_BYTES} byte limit"
            ));
        }
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&part)
            .map_err(|error| format!("{}: {error}", part.display()))?;
        file.write_all(bytes)
            .map_err(|error| format!("{}: {error}", part.display()))?;
        file.sync_all()
            .map_err(|error| format!("{}: {error}", part.display()))?;
        Ok(next)
    }

    /// Finish a chunked upload, verifying the digest before publishing the blob.
    ///
    /// # Errors
    /// Returns a message when the upload is missing, the digest mismatches or
    /// the store refuses the bytes.
    pub fn upload_commit(
        &self,
        upload_id: &str,
        expected_id: Option<&str>,
        now_ms: i64,
    ) -> Result<AttachmentRecord, String> {
        validate_upload_id(upload_id)?;
        let part = self.upload_part(upload_id);
        let meta_path = self.upload_meta(upload_id);
        if !part.exists() || !meta_path.exists() {
            return Err(format!("upload {upload_id} has not been started"));
        }
        let meta: Value = serde_json::from_str(
            &fs::read_to_string(&meta_path)
                .map_err(|error| format!("{}: {error}", meta_path.display()))?,
        )
        .map_err(|error| format!("{}: {error}", meta_path.display()))?;
        let name = meta
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("attachment");
        let bytes = fs::read(&part).map_err(|error| format!("{}: {error}", part.display()))?;
        if let Some(expected) = expected_id {
            let actual = blake3::hash(&bytes).to_hex().to_string();
            if actual != expected {
                return Err(format!(
                    "upload {upload_id} digest mismatch: expected {expected}, got {actual}"
                ));
            }
        }
        let record = self.put(&bytes, name, now_ms)?;
        let _ = fs::remove_file(&part);
        let _ = fs::remove_file(&meta_path);
        Ok(record)
    }

    /// Discard a chunked upload session.
    ///
    /// # Errors
    /// Returns a message when an existing part cannot be removed.
    pub fn upload_abort(&self, upload_id: &str) -> Result<(), String> {
        validate_upload_id(upload_id)?;
        for path in [self.upload_part(upload_id), self.upload_meta(upload_id)] {
            if let Err(error) = fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                return Err(format!("{}: {error}", path.display()));
            }
        }
        Ok(())
    }
    /// Remove stored blobs and metadata whose id is not in keep, plus stale
    /// upload staging files. Returns the removed attachment ids in order.
    ///
    /// # Errors
    /// Returns a message when the store cannot be read or a file cannot be
    /// removed.
    pub fn garbage_collect(
        &self,
        keep: &std::collections::BTreeSet<String>,
    ) -> Result<Vec<String>, String> {
        let mut removed = Vec::new();
        for entry in
            fs::read_dir(&self.root).map_err(|error| format!("{}: {error}", self.root.display()))?
        {
            let entry = entry.map_err(|error| format!("{}: {error}", self.root.display()))?;
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.starts_with(".upload-") {
                fs::remove_file(&path).map_err(|error| format!("{}: {error}", path.display()))?;
                continue;
            }
            let (id, is_meta) = if let Some(id) = name.strip_suffix(".json") {
                (id, true)
            } else if let Some(id) = name.strip_suffix(".blob") {
                (id, false)
            } else {
                continue;
            };
            if keep.contains(id) {
                continue;
            }
            fs::remove_file(&path).map_err(|error| format!("{}: {error}", path.display()))?;
            if !is_meta && !removed.iter().any(|existing| existing == id) {
                removed.push(id.to_owned());
            }
        }
        removed.sort();
        Ok(removed)
    }
}

fn validate_upload_id(upload_id: &str) -> Result<(), String> {
    if !upload_id.is_empty()
        && upload_id.len() <= 64
        && upload_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        Ok(())
    } else {
        Err(format!("attachment upload id {upload_id:?} is invalid"))
    }
}

/// Encode bytes as standard base64 text for JSON transport.
#[must_use]
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let value = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((value >> 18) & 63) as usize] as char);
        out.push(TABLE[((value >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((value >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(value & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Decode standard base64 text from JSON transport.
///
/// # Errors
/// Returns a message when the text is not valid base64.
pub fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let bytes: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !bytes.len().is_multiple_of(4) {
        return Err(String::from("base64 data length must be a multiple of 4"));
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let value = |c: u8| -> Result<u32, String> {
            match c {
                b'A'..=b'Z' => Ok(u32::from(c - b'A')),
                b'a'..=b'z' => Ok(u32::from(c - b'a') + 26),
                b'0'..=b'9' => Ok(u32::from(c - b'0') + 52),
                b'+' => Ok(62),
                b'/' => Ok(63),
                _ => Err(String::from("invalid base64 character")),
            }
        };
        let a = value(chunk[0])?;
        let b = value(chunk[1])?;
        let c = if chunk[2] == b'=' {
            0
        } else {
            value(chunk[2])?
        };
        let d = if chunk[3] == b'=' {
            0
        } else {
            value(chunk[3])?
        };
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((triple >> 16) & 0xff) as u8);
        if chunk[2] != b'=' {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if chunk[3] != b'=' {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

fn validate_id(id: &str) -> Result<(), String> {
    if id.len() == 64 && id.chars().all(|ch| ch.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(format!("attachment id {id:?} is not a blake3 hex digest"))
    }
}

fn sanitize_name(filename: &str) -> String {
    let base = Path::new(filename)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("attachment");
    let mut clean: String = base
        .chars()
        .map(|ch| {
            if ch.is_control() || ch == '\0' {
                '_'
            } else {
                ch
            }
        })
        .take(120)
        .collect();
    clean = clean.trim().trim_matches('.').to_string();
    if clean.is_empty() {
        String::from("attachment")
    } else {
        clean
    }
}

fn sniff(bytes: &[u8]) -> (String, AttachmentKind) {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return (String::from("image/png"), AttachmentKind::Image);
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return (String::from("image/jpeg"), AttachmentKind::Image);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return (String::from("image/gif"), AttachmentKind::Image);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return (String::from("image/webp"), AttachmentKind::Image);
    }
    if bytes.starts_with(b"%PDF-") {
        return (String::from("application/pdf"), AttachmentKind::File);
    }
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return (String::from("video/mp4"), AttachmentKind::Video);
    }
    if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return (String::from("video/webm"), AttachmentKind::Video);
    }
    if !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok() {
        return (
            String::from("text/plain; charset=utf-8"),
            AttachmentKind::Text,
        );
    }
    (
        String::from("application/octet-stream"),
        AttachmentKind::File,
    )
}

fn image_dimensions(mime: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    match mime {
        "image/png" => {
            if bytes.len() >= 24 {
                let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
                let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
                return (width > 0 && height > 0).then_some((width, height));
            }
            None
        }
        "image/gif" => {
            if bytes.len() >= 10 {
                let width = u32::from(u16::from_le_bytes(bytes[6..8].try_into().ok()?));
                let height = u32::from(u16::from_le_bytes(bytes[8..10].try_into().ok()?));
                return (width > 0 && height > 0).then_some((width, height));
            }
            None
        }
        "image/jpeg" => jpeg_dimensions(bytes),
        "image/webp" => webp_dimensions(bytes),
        _ => None,
    }
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] != 0xd8 {
        return None;
    }
    let mut index = 2usize;
    while index + 3 < bytes.len() {
        if bytes[index] != 0xff {
            index += 1;
            continue;
        }
        while index < bytes.len() && bytes[index] == 0xff {
            index += 1;
        }
        let marker = *bytes.get(index)?;
        index += 1;
        if marker == 0xd8 || marker == 0xd9 || (0xd0..=0xd7).contains(&marker) {
            continue;
        }
        let length = usize::from(u16::from_be_bytes([
            *bytes.get(index)?,
            *bytes.get(index + 1)?,
        ]));
        if length < 2 || index + length > bytes.len() {
            return None;
        }
        if matches!(
            marker,
            0xc0 | 0xc1
                | 0xc2
                | 0xc3
                | 0xc5
                | 0xc6
                | 0xc7
                | 0xc9
                | 0xca
                | 0xcb
                | 0xcd
                | 0xce
                | 0xcf
        ) {
            if length < 7 {
                return None;
            }
            let height = u32::from(u16::from_be_bytes([
                *bytes.get(index + 3)?,
                *bytes.get(index + 4)?,
            ]));
            let width = u32::from(u16::from_be_bytes([
                *bytes.get(index + 5)?,
                *bytes.get(index + 6)?,
            ]));
            return (width > 0 && height > 0).then_some((width, height));
        }
        index += length;
    }
    None
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 30 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    match &bytes[12..16] {
        b"VP8X" => {
            let width = 1
                + u32::from(bytes[24])
                + (u32::from(bytes[25]) << 8)
                + (u32::from(bytes[26]) << 16);
            let height = 1
                + u32::from(bytes[27])
                + (u32::from(bytes[28]) << 8)
                + (u32::from(bytes[29]) << 16);
            (width > 0 && height > 0).then_some((width, height))
        }
        b"VP8 " if bytes.len() >= 30 && bytes[23..26] == [0x9d, 0x01, 0x2a] => {
            let width = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff);
            let height = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff);
            (width > 0 && height > 0).then_some((width, height))
        }
        _ => None,
    }
}

fn video_duration_ms(bytes: &[u8]) -> Option<u64> {
    fn find_mvhd(bytes: &[u8], depth: usize) -> Option<(u32, u64)> {
        if depth > 8 {
            return None;
        }
        let mut index = 0usize;
        while index + 8 <= bytes.len() {
            let size = u32::from_be_bytes(bytes[index..index + 4].try_into().ok()?) as usize;
            let kind = &bytes[index + 4..index + 8];
            let (header, end) = if size == 1 {
                if index + 16 > bytes.len() {
                    return None;
                }
                let large = u64::from_be_bytes(bytes[index + 8..index + 16].try_into().ok()?);
                let end = usize::try_from(large).ok()?.checked_add(index)?;
                (16usize, end.min(bytes.len()))
            } else if size == 0 {
                (8usize, bytes.len())
            } else {
                (8usize, index.checked_add(size)?.min(bytes.len()))
            };
            if end < index + header || end > bytes.len() {
                break;
            }
            let payload = &bytes[index + header..end];
            if kind == b"moov" {
                if let Some(found) = find_mvhd(payload, depth + 1) {
                    return Some(found);
                }
            } else if kind == b"mvhd" && payload.len() >= 20 {
                let version = payload[0];
                if version == 1 {
                    if payload.len() < 32 {
                        return None;
                    }
                    let timescale = u32::from_be_bytes(payload[20..24].try_into().ok()?);
                    let duration = u64::from_be_bytes(payload[24..32].try_into().ok()?);
                    return (timescale > 0).then_some((timescale, duration));
                }
                let timescale = u32::from_be_bytes(payload[12..16].try_into().ok()?);
                let duration = u32::from_be_bytes(payload[16..20].try_into().ok()?);
                return (timescale > 0).then_some((timescale, u64::from(duration)));
            }
            index = end;
        }
        None
    }
    let (timescale, duration) = find_mvhd(bytes, 0)?;
    Some(duration.saturating_mul(1000) / u64::from(timescale))
}

/// Directory for a session's attachment store.
#[must_use]
pub fn attachments_dir(state_root: &Path, session: &str) -> PathBuf {
    state_root
        .join("sessions")
        .join(session)
        .join("attachments")
}

#[cfg(test)]
mod tests {
    use super::{
        AttachmentKind, AttachmentStore, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_TOTAL_BYTES,
        attachments_dir,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn temp(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let dir = PathBuf::from("/tmp/opencode").join(format!(
            "replen-attachments-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |t| t.as_nanos())
        ));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn put_get_deduplicates_and_sniffs_png() -> TestResult {
        let dir = temp("png")?;
        let store = AttachmentStore::open(attachments_dir(&dir, "sess"))
            .map_err(|error| format!("open: {error}"))?;
        let png = b"\x89PNG\r\n\x1a\nsample";
        let first = store
            .put(png, "../secret/shot.png", 10)
            .map_err(|error| format!("put: {error}"))?;
        let second = store
            .put(png, "another.png", 20)
            .map_err(|error| format!("put duplicate: {error}"))?;
        assert_eq!(first.id, second.id);
        assert_eq!(first.name, "shot.png");
        assert_eq!(first.kind, AttachmentKind::Image);
        assert_eq!(first.mime, "image/png");
        let blob = store.root().join(format!("{}.blob", first.id));
        assert_eq!(
            fs::metadata(&blob)
                .map_err(|error| format!("blob metadata: {error}"))?
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
        assert_eq!(
            store
                .get(&first.id)
                .map_err(|error| format!("get: {error}"))?,
            png
        );
        assert_eq!(
            store
                .metadata(&first.id)
                .map_err(|error| format!("meta: {error}"))?
                .name,
            "shot.png"
        );
        fs::remove_dir_all(&dir).map_err(|error| format!("cleanup: {error}"))?;
        Ok(())
    }

    #[test]
    fn base64_round_trips_and_rejects_bad_input() -> TestResult {
        let data = b"\x00\x01attachment bytes\xff";
        let encoded = super::base64_encode(data);
        assert_eq!(
            super::base64_decode(&encoded).map_err(|error| format!("decode: {error}"))?,
            data
        );
        assert!(super::base64_decode("not-base64").is_err());
        Ok(())
    }

    #[test]
    fn rejects_oversize_and_detects_tampered_bytes() -> TestResult {
        let dir = temp("limits")?;
        let store = AttachmentStore::open(dir.clone()).map_err(|error| format!("open: {error}"))?;
        let too_big = vec![b'a'; MAX_ATTACHMENT_BYTES + 1];
        assert!(store.put(&too_big, "big.txt", 1).is_err());
        let record = store
            .put(b"hello text", "note.txt", 1)
            .map_err(|error| format!("put: {error}"))?;
        assert_eq!(record.kind, AttachmentKind::Text);
        let blob = dir.join(format!("{}.blob", record.id));
        let mut permissions = fs::metadata(&blob)
            .map_err(|error| format!("blob metadata: {error}"))?
            .permissions();
        permissions.set_mode(0o644);
        fs::set_permissions(&blob, permissions)
            .map_err(|error| format!("make writable for tamper test: {error}"))?;
        fs::write(&blob, b"tampered").map_err(|error| format!("tamper: {error}"))?;
        assert!(store.get(&record.id).is_err());
        assert!(store.get("../../etc/passwd").is_err());
        fs::remove_dir_all(&dir).map_err(|error| format!("cleanup: {error}"))?;
        Ok(())
    }

    #[test]
    fn content_sniffing_ignores_forged_names_and_never_rasterises_svg() -> TestResult {
        let dir = temp("sniff")?;
        let store = AttachmentStore::open(dir.clone()).map_err(|error| format!("open: {error}"))?;
        let pdf = store
            .put(b"%PDF-1.7 fake png", "forged.png", 1)
            .map_err(|error| format!("pdf: {error}"))?;
        assert_eq!(pdf.mime, "application/pdf");
        assert_eq!(pdf.kind, AttachmentKind::File);
        let svg = store
            .put(
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script/></svg>",
                "../../x.svg",
                2,
            )
            .map_err(|error| format!("svg: {error}"))?;
        assert_eq!(svg.mime, "text/plain; charset=utf-8");
        assert_eq!(svg.kind, AttachmentKind::Text);
        assert_eq!(svg.name, "x.svg");
        let traversal = store
            .put(b"plain text", "../../../etc/passwd", 3)
            .map_err(|error| format!("traversal: {error}"))?;
        assert_eq!(traversal.name, "passwd");
        fs::remove_dir_all(&dir).map_err(|error| format!("cleanup: {error}"))?;
        Ok(())
    }

    #[test]
    fn open_cleans_temporary_files_and_put_enforces_session_quotas() -> TestResult {
        let dir = temp("quotas")?;
        fs::write(dir.join("orphan.blob.tmp"), b"partial")
            .map_err(|error| format!("temp: {error}"))?;
        let store = AttachmentStore::open(dir.clone()).map_err(|error| format!("open: {error}"))?;
        assert!(!dir.join("orphan.blob.tmp").exists());
        let huge_id = blake3::hash(b"huge").to_hex().to_string();
        let huge_meta = replen_base::replen_proto::serde_json::json!({
            "version": 1,
            "id": huge_id,
            "name": "huge.bin",
            "mime": "application/octet-stream",
            "kind": "file",
            "bytes": MAX_ATTACHMENT_TOTAL_BYTES - 5,
            "created_at_ms": 0,
        });
        fs::write(dir.join(format!("{huge_id}.json")), huge_meta.to_string())
            .map_err(|error| format!("meta: {error}"))?;
        let refused = store.put(b"1234567890", "over.txt", 1);
        assert!(
            refused
                .err()
                .unwrap_or_default()
                .contains("attachment quota exceeded")
        );
        fs::remove_dir_all(&dir).map_err(|error| format!("cleanup: {error}"))?;
        Ok(())
    }

    #[test]
    fn sniffs_image_dimensions_and_mp4_duration() -> TestResult {
        let dir = temp("dimensions")?;
        let store = AttachmentStore::open(dir.clone()).map_err(|error| format!("open: {error}"))?;
        let mut png = vec![0u8; 24];
        png[0..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        png[16..20].copy_from_slice(&800u32.to_be_bytes());
        png[20..24].copy_from_slice(&600u32.to_be_bytes());
        let png_record = store
            .put(&png, "image.png", 1)
            .map_err(|error| format!("png: {error}"))?;
        assert_eq!(
            (png_record.width, png_record.height),
            (Some(800), Some(600))
        );
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&320u16.to_le_bytes());
        gif.extend_from_slice(&240u16.to_le_bytes());
        let gif_record = store
            .put(&gif, "image.gif", 2)
            .map_err(|error| format!("gif: {error}"))?;
        assert_eq!(
            (gif_record.width, gif_record.height),
            (Some(320), Some(240))
        );
        let mut mp4 = Vec::new();
        let mut mvhd = vec![0u8; 20];
        mvhd[0] = 0;
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&2500u32.to_be_bytes());
        let mut moov_payload = Vec::new();
        moov_payload.extend_from_slice(
            &u32::try_from(8 + mvhd.len())
                .unwrap_or(u32::MAX)
                .to_be_bytes(),
        );
        moov_payload.extend_from_slice(b"mvhd");
        moov_payload.extend_from_slice(&mvhd);
        let mut moov = Vec::new();
        moov.extend_from_slice(
            &u32::try_from(8 + moov_payload.len())
                .unwrap_or(u32::MAX)
                .to_be_bytes(),
        );
        moov.extend_from_slice(b"moov");
        moov.extend_from_slice(&moov_payload);
        mp4.extend_from_slice(&12u32.to_be_bytes());
        mp4.extend_from_slice(b"ftyp");
        mp4.extend_from_slice(b"isom");
        mp4.extend_from_slice(&moov);
        let video = store
            .put(&mp4, "clip.mp4", 3)
            .map_err(|error| format!("mp4: {error}"))?;
        assert_eq!(video.kind, AttachmentKind::Video);
        assert_eq!(video.duration_ms, Some(2500));
        fs::remove_dir_all(&dir).map_err(|error| format!("cleanup: {error}"))?;
        Ok(())
    }

    #[test]
    fn chunked_upload_resumes_and_verifies_digest() -> TestResult {
        let dir = temp("chunks")?;
        let store = AttachmentStore::open(dir.clone()).map_err(|error| format!("open: {error}"))?;
        assert_eq!(
            store
                .upload_begin("upload-1", "photo.png")
                .map_err(|error| format!("begin: {error}"))?,
            0
        );
        assert_eq!(
            store
                .upload_chunk("upload-1", 0, b"abc")
                .map_err(|error| format!("chunk: {error}"))?,
            3
        );
        assert_eq!(
            store
                .upload_begin("upload-1", "ignored.png")
                .map_err(|error| format!("resume: {error}"))?,
            3,
            "reopening reports the staged offset"
        );
        assert!(store.upload_chunk("upload-1", 0, b"x").is_err());
        assert_eq!(
            store
                .upload_chunk("upload-1", 3, b"def")
                .map_err(|error| format!("chunk2: {error}"))?,
            6
        );
        let expected = blake3::hash(b"abcdef").to_hex().to_string();
        assert!(
            store
                .upload_commit("upload-1", Some(&"0".repeat(64)), 1)
                .is_err()
        );
        let record = store
            .upload_commit("upload-1", Some(&expected), 2)
            .map_err(|error| format!("commit: {error}"))?;
        assert_eq!(record.id, expected);
        assert_eq!(
            store
                .get(&record.id)
                .map_err(|error| format!("get: {error}"))?,
            b"abcdef"
        );
        assert!(store.upload_chunk("upload-1", 6, b"g").is_err());
        assert!(store.upload_begin("../escape", "x").is_err());
        store
            .upload_begin("upload-2", "a.txt")
            .map_err(|error| format!("begin2: {error}"))?;
        store
            .upload_chunk("upload-2", 0, b"drop")
            .map_err(|error| format!("chunk: {error}"))?;
        store
            .upload_abort("upload-2")
            .map_err(|error| format!("abort: {error}"))?;
        assert!(store.upload_chunk("upload-2", 4, b"x").is_err());
        fs::remove_dir_all(&dir).map_err(|error| format!("cleanup: {error}"))?;
        Ok(())
    }

    #[test]
    fn garbage_collect_removes_unreferenced_blobs_and_upload_staging() -> TestResult {
        let dir = temp("gc")?;
        let store = AttachmentStore::open(dir.clone()).map_err(|error| format!("open: {error}"))?;
        let keep = store
            .put(b"keep me", "keep.txt", 1)
            .map_err(|error| format!("keep: {error}"))?;
        let drop = store
            .put(b"drop me", "drop.txt", 2)
            .map_err(|error| format!("drop: {error}"))?;
        store
            .upload_begin("old-upload", "x.bin")
            .map_err(|error| format!("begin: {error}"))?;
        let mut referenced = std::collections::BTreeSet::new();
        referenced.insert(keep.id.clone());
        let removed = store
            .garbage_collect(&referenced)
            .map_err(|error| format!("gc: {error}"))?;
        assert_eq!(removed, vec![drop.id.clone()]);
        assert!(store.get(&keep.id).is_ok());
        assert!(store.get(&drop.id).is_err());
        assert!(!dir.join(".upload-old-upload.part").exists());
        fs::remove_dir_all(&dir).map_err(|error| format!("cleanup: {error}"))?;
        Ok(())
    }
}
