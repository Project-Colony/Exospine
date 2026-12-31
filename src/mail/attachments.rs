//! Attachment handling for Exospine.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use mail_parser::{Message, MessageParser, MessagePart, PartRole};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

/// Metadata for an email attachment (stored in memory -- lightweight).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentMeta {
    pub filename: String,
    pub content_type: String,
    pub size: usize,
    pub part_index: usize,
}

/// The parts offered as attachments, in document order.
///
/// `Message::attachments()` follows RFC 8621 and leaves out photos, sound and
/// video it counts as body content (what phones send as `inline`), and the text
/// parts it puts in no list. The reading pane shows neither, so they are listed
/// here to stay downloadable.
fn attachment_parts<'m>(message: &'m Message<'_>) -> impl Iterator<Item = MessagePart<'m>> {
    message
        .root()
        .parts()
        .filter(|part| match part.role() {
            PartRole::Container => false,
            PartRole::Dropped => true,
            _ => part.is_attachment() || !part.is_text(),
        })
}

/// Extract attachment metadata from a raw RFC 5322 email.
pub fn extract_metadata(raw: &[u8]) -> Vec<AttachmentMeta> {
    let Some(message) = MessageParser::new().parse(raw) else {
        return Vec::new();
    };

    let mut metas = Vec::new();

    for (part_index, attachment) in attachment_parts(&message).enumerate() {
        let filename = attachment
            .attachment_name()
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("attachment_{}", part_index));

        let content_type = attachment
            .content_type()
            .map(|ct| match ct.subtype() {
                Some(sub) => format!("{}/{}", ct.ctype(), sub),
                None => ct.ctype().to_string(),
            })
            .unwrap_or_else(|| "application/octet-stream".to_string());

        let size = attachment.decoded_len();

        metas.push(AttachmentMeta {
            filename,
            content_type,
            size,
            part_index,
        });
    }

    // Fallback: if content_type is generic octet-stream, infer from filename extension
    for meta in &mut metas {
        if meta.content_type == "application/octet-stream" {
            if let Some(better) = mime_from_extension(&meta.filename) {
                meta.content_type = better.to_string();
            }
        }
    }

    metas
}

/// Map common file extensions to MIME types.
fn mime_from_extension(filename: &str) -> Option<&'static str> {
    let ext = filename.rsplit('.').next()?.to_lowercase();
    match ext.as_str() {
        "txt" => Some("text/plain"),
        "pdf" => Some("application/pdf"),
        "csv" => Some("text/csv"),
        "json" => Some("application/json"),
        "md" => Some("text/markdown"),
        "xml" => Some("text/xml"),
        "html" | "htm" => Some("text/html"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "svg" => Some("image/svg+xml"),
        "zip" => Some("application/zip"),
        "gz" | "gzip" => Some("application/gzip"),
        "tar" => Some("application/x-tar"),
        "doc" => Some("application/msword"),
        "docx" => Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        "xls" => Some("application/vnd.ms-excel"),
        "xlsx" => Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        "ppt" => Some("application/vnd.ms-powerpoint"),
        "pptx" => Some("application/vnd.openxmlformats-officedocument.presentationml.presentation"),
        "mp3" => Some("audio/mpeg"),
        "mp4" => Some("video/mp4"),
        "wav" => Some("audio/wav"),
        "webp" => Some("image/webp"),
        "ico" => Some("image/x-icon"),
        "ics" => Some("text/calendar"),
        "eml" => Some("message/rfc822"),
        _ => None,
    }
}

/// Save a specific attachment to disk by extracting it from the raw email.
pub async fn save_attachment(raw: &[u8], part_index: usize, dest: &Path) -> Result<PathBuf> {
    let message = MessageParser::new()
        .parse(raw)
        .context("Failed to parse email for attachment extraction")?;

    let attachment = attachment_parts(&message)
        .nth(part_index)
        .with_context(|| format!("No attachment at part index {}", part_index))?;

    let mut filename = attachment
        .attachment_name()
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("attachment_{}", part_index));

    if filename.contains("..") || filename.contains('/') || filename.contains('\\') {
        filename = format!("attachment_{}", part_index);
    }

    let file_path = dest.join(&filename);

    if let Some(parent) = file_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .context("Failed to create attachment directory")?;
    }

    let contents = attachment.decoded();
    let mut file = tokio::fs::File::create(&file_path)
        .await
        .with_context(|| format!("Failed to create file: {}", file_path.display()))?;

    const CHUNK_SIZE: usize = 64 * 1024;
    for chunk in contents.chunks(CHUNK_SIZE) {
        file.write_all(chunk)
            .await
            .context("Failed to write attachment chunk")?;
    }

    file.flush()
        .await
        .context("Failed to flush attachment file")?;

    Ok(file_path)
}

/// Get the default download directory for attachments.
pub fn download_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Exospine")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_text_in_no_list_is_listed() {
        let raw = b"From: a@example.com\r\nMIME-Version: 1.0\r\n\
            Content-Type: multipart/alternative; boundary=a\r\n\r\n\
            --a\r\nContent-Type: text/plain\r\n\r\nplain\r\n\
            --a\r\nContent-Type: multipart/mixed; boundary=r\r\n\r\n\
            --r\r\nContent-Type: text/html\r\n\r\n<p>one</p>\r\n\
            --r\r\nContent-Type: application/pdf; name=i.pdf\r\n\r\nPDF\r\n\
            --r\r\nContent-Type: text/plain\r\n\r\nfooter\r\n--r--\r\n--a--\r\n";
        let names: Vec<_> = extract_metadata(raw)
            .into_iter()
            .map(|m| m.filename)
            .collect();
        assert_eq!(names, ["i.pdf", "attachment_1"]);
    }

    #[test]
    fn test_inline_photo_is_listed() {
        let raw = b"From: a@example.com\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nLook\r\n--b\r\nContent-Type: image/png; name=photo.png\r\nContent-Disposition: inline; filename=photo.png\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n--b\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=doc.pdf\r\n\r\n%PDF\r\n--b--\r\n";
        let metas = extract_metadata(raw);
        let listed: Vec<_> = metas
            .iter()
            .map(|m| (m.filename.as_str(), m.content_type.as_str(), m.size))
            .collect();
        assert_eq!(
            listed,
            [("photo.png", "image/png", 8), ("doc.pdf", "application/pdf", 4)]
        );
    }
}
