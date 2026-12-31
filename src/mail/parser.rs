use std::sync::OnceLock;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use mail_parser::{Message, MessageParser, MessagePart};
use regex::Regex;

use crate::app_state::MailEntry;
use crate::mail::attachments;
use crate::mail::security;
use crate::mail::spam_filter;

// ── Compiled regex patterns (compiled once, reused forever) ──────────

fn re_ws() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[ \t]+").expect("invalid built-in regex: re_ws"))
}

fn re_nl() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n{3,}").expect("invalid built-in regex: re_nl"))
}

// ── Public API ───────────────────────────────────────────────────────

/// Parse a raw email (RFC 5322) into a `MailEntry`.
pub fn parse_email(raw: &[u8], account_id: &str, folder: &str) -> Result<MailEntry> {
    let message = MessageParser::new()
        .parse(raw)
        .context("Failed to parse email")?;

    let from = message
        .from()
        .and_then(|addrs| addrs.first())
        .map(|addr| {
            let email = addr.address().unwrap_or("");
            match addr.name() {
                Some(name) => format!("{} <{}>", name, email),
                None => email.to_string(),
            }
        })
        // An invalid address is parsed as one with neither name nor address.
        .filter(|from| !from.is_empty())
        .unwrap_or_else(|| "(unknown)".to_string());

    let to: Vec<String> = message
        .to()
        .map(|addrs| {
            addrs
                .mailboxes()
                .filter_map(|a| a.address().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let subject = message
        .subject()
        // A blank Subject header is parsed as an empty text.
        .filter(|s| !s.is_empty())
        .unwrap_or("(no subject)")
        .to_string();

    let date: DateTime<Utc> = message
        .date()
        .map(|d| DateTime::from_timestamp(d.to_timestamp(), 0).unwrap_or_else(Utc::now))
        .unwrap_or_else(Utc::now);

    let raw_body_text = message
        .body_text(0)
        .map(|t| t.to_string())
        .unwrap_or_default();

    let body_html = html_version(&message);

    let effective_text = if raw_body_text.is_empty() {
        body_html
            .as_ref()
            .map(|h| html_to_text(h))
            .unwrap_or_default()
    } else if looks_like_html(&raw_body_text) {
        html_to_text(&raw_body_text)
    } else if let Some(ref html) = body_html {
        if raw_body_text.trim().is_empty() { html_to_text(html) } else { clean_text(&raw_body_text) }
    } else {
        clean_text(&raw_body_text)
    };

    let preview = generate_preview(&effective_text, 120);

    let attachment_meta = attachments::extract_metadata(raw);
    let has_attachments = !attachment_meta.is_empty();

    // ── Threading headers ────────────────────────────────────────────
    let message_id = message
        .message_id()
        .map(|s| s.to_string())
        .unwrap_or_default();

    let in_reply_to: Option<String> = message
        .in_reply_to()
        .and_then(|list| list.first().map(|s| s.to_string()));

    let references: Vec<String> = message
        .references()
        .map(|list| list.iter().map(|s| s.to_string()).collect())
        .unwrap_or_default();

    // Compute thread_id: first reference in chain, or normalized subject
    let thread_id: String = if !references.is_empty() {
        references[0].clone()
    } else if let Some(ref irt) = in_reply_to {
        irt.clone()
    } else if !message_id.is_empty() {
        message_id.clone()
    } else {
        normalize_subject(&subject)
    };

    // A blank header is parsed as an empty text; treat it as absent.
    let header_text = |name: &str| {
        message
            .headers()
            .value(name)
            .and_then(|v| v.as_text())
            .filter(|s| !s.is_empty())
    };

    // ── Security analysis ────────────────────────────────────────────
    let reply_to = header_text("Reply-To");

    // Build raw headers string for Authentication-Results parsing.
    // We only need the header portion (before the first blank line).
    let raw_headers = std::str::from_utf8(raw)
        .unwrap_or("")
        .split("\r\n\r\n")
        .next()
        .unwrap_or("");

    let analysis = security::analyze_email(
        &from,
        reply_to,
        body_html.as_deref(),
        raw_headers,
    );

    // ── Read receipt header ─────────────────────────────────────────
    let read_receipt_to: Option<String> =
        header_text("Disposition-Notification-To").map(|s| s.to_string());
    let read_receipt_requested = read_receipt_to.is_some();

    // ── List-Unsubscribe header ─────────────────────────────────
    let unsubscribe_url: Option<String> =
        header_text("List-Unsubscribe").and_then(parse_list_unsubscribe);

    // ── Importance / priority headers ────────────────────────────
    let importance = {
        // Check Importance header first (standard), then X-Priority (de-facto)
        // Use &str constants to avoid allocations in the common path.
        let imp_header = header_text("Importance");
        let x_priority = header_text("X-Priority");

        let imp_str: &str = if let Some(imp) = imp_header {
            let trimmed = imp.trim();
            if trimmed.eq_ignore_ascii_case("high") {
                "high"
            } else if trimmed.eq_ignore_ascii_case("low") {
                "low"
            } else {
                "normal"
            }
        } else if let Some(xp) = x_priority {
            // X-Priority: 1 or 2 = high, 4 or 5 = low, 3 = normal
            match xp.trim().as_bytes().first() {
                Some(b'1') | Some(b'2') => "high",
                Some(b'4') | Some(b'5') => "low",
                _ => "normal",
            }
        } else {
            "normal"
        };
        imp_str.to_string()
    };

    let mut entry = MailEntry {
        id: String::new(),
        uid: 0,
        from,
        to,
        subject,
        date,
        preview,
        body_text: effective_text,
        body_html,
        is_read: false,
        is_starred: false,
        has_attachments,
        folder: folder.to_string(),
        account_id: account_id.to_string(),
        categories: Vec::new(),
        attachment_meta,
        phishing_warnings: analysis.phishing_warnings,
        auth_status: analysis.auth_status,
        sender_warnings: analysis.sender_warnings,
        message_id,
        in_reply_to,
        references,
        thread_id,
        spam_score: 0.0,
        is_pinned: false,
        snoozed_until: None,
        read_receipt_requested,
        read_receipt_to,
        importance,
        flag_due_date: None,
        unsubscribe_url,
    };

    // Compute spam score
    entry.spam_score = spam_filter::spam_score(&entry);

    Ok(entry)
}

/// The HTML version of a message.
///
/// RFC 8621 counts a named part (`text/html; name=msg.html`) as an attachment,
/// even when it is one of the versions of a `multipart/alternative`. mail-parser
/// then answers with the plain text dressed as HTML, so the real one comes first.
fn html_version(message: &Message<'_>) -> Option<String> {
    let is_html = |part: &MessagePart<'_>| part.is_content_type("text", "html");
    let named = || {
        message.root().parts().find(|part| {
            is_html(part)
                && part
                    .parent()
                    .is_some_and(|parent| parent.is_content_type("multipart", "alternative"))
        })
    };
    let named = match message.html_body().next() {
        Some(body) if is_html(&body) => None,
        _ => named(),
    };
    match named.and_then(|part| part.text()) {
        Some(html) => Some(html.to_string()),
        None => message.body_html(0).map(|html| html.to_string()),
    }
}

/// Generate a preview string from text in a single pass.
/// Strips control characters, collapses whitespace, and truncates to `max_chars`.
fn generate_preview(text: &str, max_chars: usize) -> String {
    let mut result = String::with_capacity(max_chars);
    let mut prev_was_space = true; // start true to skip leading whitespace

    for ch in text.chars() {
        if result.len() >= max_chars {
            break;
        }
        if ch.is_whitespace() || (ch.is_control() && ch != ' ') {
            if !prev_was_space && result.len() < max_chars {
                result.push(' ');
                prev_was_space = true;
            }
        } else {
            result.push(ch);
            prev_was_space = false;
        }
    }

    // Trim trailing space
    if result.ends_with(' ') {
        result.pop();
    }
    result
}

/// Convert HTML to readable plain text.
pub fn html_to_text(html: &str) -> String {
    // Undecorated, so bold, italic and code add no markers to the text.
    let raw = html2text::config::plain_no_decorate()
        .link_footnotes(true)
        .string_from_read(html.as_bytes(), 80)
        .unwrap_or_else(|_| html.to_string());
    clean_text(&raw)
}

fn re_tags_css_attrs() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Combined pattern: HTML tags, CSS blocks, and HTML attribute declarations
        Regex::new(
            r#"<[^>]+>|(?s)\{[^}]*\}|\b(?:style|class|target|href|rel|align|bgcolor|valign|cellpadding|cellspacing|width|height|border|colspan|rowspan)="[^"]{0,2000}""#,
        )
        .expect("invalid built-in regex: re_tags_css_attrs")
    })
}

fn clean_text(text: &str) -> String {
    // Pass 1: strip tags, CSS blocks, and attribute declarations in one go
    let text = re_tags_css_attrs().replace_all(text, "");
    // Pass 2: collapse horizontal whitespace and excessive newlines
    let text = re_ws().replace_all(&text, " ");
    re_nl().replace_all(&text, "\n\n").trim().to_string()
}

/// Strip reply/forward prefixes and normalize for thread grouping.
/// Uses a single-pass regex that matches all chained prefixes at once.
fn normalize_subject(subject: &str) -> String {
    static RE_PREFIX: OnceLock<Regex> = OnceLock::new();
    let re = RE_PREFIX.get_or_init(|| {
        Regex::new(r"(?i)^(?:(?:re|fwd?|tr)\s*:\s*)+").expect("invalid normalize_subject regex")
    });
    re.replace(subject, "").trim().to_lowercase()
}

fn re_looks_like_html() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)<!doctype|<html|<br\s*/?>|<div|<p[\s>]|<table|</a>|<span|<img|<td|<tr|<head|<body|<style|&nbsp;|&amp;|style="|target=""#)
            .expect("invalid regex: re_looks_like_html")
    })
}

fn looks_like_html(s: &str) -> bool {
    re_looks_like_html().is_match(s.trim())
}

/// Parse the List-Unsubscribe header value.
/// Can contain one or more URLs in angle brackets, e.g.:
///   `<https://example.com/unsub>, <mailto:unsub@example.com>`
/// Prefers https URLs over mailto.
fn parse_list_unsubscribe(raw: &str) -> Option<String> {
    let mut https_url: Option<String> = None;
    let mut mailto_url: Option<String> = None;

    for part in raw.split(',') {
        let trimmed = part.trim();
        // Extract content between angle brackets
        if let (Some(start), Some(end)) = (trimmed.find('<'), trimmed.rfind('>')) {
            if start < end {
                let url = trimmed[start + 1..end].trim().to_string();
                if url.starts_with("https://") || url.starts_with("http://") {
                    if https_url.is_none() {
                        https_url = Some(url);
                    }
                } else if url.starts_with("mailto:") && mailto_url.is_none() {
                    mailto_url = Some(url);
                }
            }
        }
    }

    https_url.or(mailto_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_simple_email() {
        let raw = b"From: sender@example.com\r\nTo: recipient@example.com\r\nSubject: Hello\r\nDate: Mon, 1 Jan 2024 12:00:00 +0000\r\n\r\nThis is the body.";
        let entry = parse_email(raw, "acc1", "INBOX").unwrap();
        assert_eq!(entry.from, "sender@example.com");
        assert_eq!(entry.subject, "Hello");
        assert!(entry.body_text.contains("This is the body"));
        assert_eq!(entry.folder, "INBOX");
        assert_eq!(entry.account_id, "acc1");
    }

    #[test]
    fn test_parse_html_email() {
        let raw = b"From: sender@example.com\r\nTo: recipient@example.com\r\nSubject: HTML Test\r\nDate: Mon, 1 Jan 2024 12:00:00 +0000\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<html><body><p>Hello <b>World</b></p></body></html>";
        let entry = parse_email(raw, "acc1", "INBOX").unwrap();
        assert_eq!(entry.subject, "HTML Test");
        assert!(entry.body_html.is_some());
        assert!(entry.body_text.contains("Hello"));
        assert!(entry.body_text.contains("World"));
    }

    #[test]
    fn test_parse_multipart_email() {
        let raw = b"From: sender@example.com\r\nTo: recipient@example.com\r\nSubject: Multipart\r\nDate: Mon, 1 Jan 2024 12:00:00 +0000\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=\"boundary123\"\r\n\r\n--boundary123\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nPlain text version\r\n--boundary123\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<html><body><p>HTML version</p></body></html>\r\n--boundary123--";
        let entry = parse_email(raw, "acc1", "INBOX").unwrap();
        assert_eq!(entry.subject, "Multipart");
        assert!(entry.body_html.is_some());
        assert!(
            entry.body_text.contains("Plain text version")
                || entry.body_text.contains("HTML version")
        );
    }

    #[test]
    fn test_extract_date() {
        let raw = b"From: sender@example.com\r\nTo: recipient@example.com\r\nSubject: Date Test\r\nDate: Tue, 15 Oct 2024 10:30:00 +0000\r\n\r\nBody";
        let entry = parse_email(raw, "acc1", "INBOX").unwrap();
        assert_eq!(entry.date.format("%Y-%m-%d").to_string(), "2024-10-15");
    }

    #[test]
    fn test_clean_text() {
        let result = clean_text("<p>Hello</p> <b>World</b>");
        assert!(result.contains("Hello"));
        assert!(result.contains("World"));
        assert!(!result.contains("<p>"));
        assert!(!result.contains("<b>"));

        let result = clean_text("Hello     World");
        assert_eq!(result, "Hello World");

        let result = clean_text("Hello\n\n\n\n\nWorld");
        assert_eq!(result, "Hello\n\nWorld");
    }

    #[test]
    fn test_html_to_text() {
        let html =
            "<html><body><p>Hello <b>World</b></p><br><p>Second paragraph</p></body></html>";
        let text = html_to_text(html);
        assert!(text.contains("Hello"));
        assert!(text.contains("World"));
        assert!(text.contains("Second paragraph"));
        // Previews and body search use this text, so bold must stay unmarked.
        assert!(!text.contains('*'));
    }

    #[test]
    fn test_normalize_subject() {
        assert_eq!(normalize_subject("Re: Hello"), "hello");
        assert_eq!(normalize_subject("Fwd: Hello"), "hello");
        assert_eq!(normalize_subject("Re: Re: Fw: Hello"), "hello");
        assert_eq!(normalize_subject("Hello"), "hello");
        // Leading whitespace is preserved by the regex (anchored at ^),
        // but trim() at the end handles trailing whitespace
        assert_eq!(normalize_subject("Re: Hello  "), "hello");
    }

    #[test]
    fn test_looks_like_html_positive() {
        assert!(looks_like_html("<html><body>test</body></html>"));
        assert!(looks_like_html("<p>text</p>"));
        assert!(looks_like_html("some text<br>more text"));
        assert!(looks_like_html("text with &nbsp; space"));
    }

    #[test]
    fn test_looks_like_html_negative() {
        assert!(!looks_like_html("Plain text email"));
        assert!(!looks_like_html("No HTML tags here"));
    }

    #[test]
    fn test_parse_email_no_subject() {
        let raw = b"From: sender@example.com\r\nTo: recipient@example.com\r\nDate: Mon, 1 Jan 2024 12:00:00 +0000\r\n\r\nBody";
        let entry = parse_email(raw, "acc1", "INBOX").unwrap();
        assert_eq!(entry.subject, "(no subject)");
    }

    #[test]
    fn test_parse_email_blank_headers() {
        let raw = b"From: \r\nTo: recipient@example.com\r\nSubject: \r\nDisposition-Notification-To: \r\nImportance: \r\nX-Priority: 1\r\n\r\nBody";
        let entry = parse_email(raw, "acc1", "INBOX").unwrap();
        assert_eq!(entry.from, "(unknown)");
        assert_eq!(entry.subject, "(no subject)");
        assert!(!entry.read_receipt_requested);
        assert_eq!(entry.importance, "high");
    }

    #[test]
    fn test_parse_email_shift_jis() {
        // Needs the full_encoding feature of mail-parser.
        let mut raw = b"From: sender@example.com\r\nSubject: Test\r\nContent-Type: text/plain; charset=shift_jis\r\n\r\n".to_vec();
        raw.extend_from_slice(b"\x93\xfa\x96\x7b\x8c\xea");
        let entry = parse_email(&raw, "acc1", "INBOX").unwrap();
        assert_eq!(entry.body_text, "\u{65e5}\u{672c}\u{8a9e}");
    }

    #[test]
    fn test_parse_email_named_html_version() {
        let raw = b"From: a@b.c\r\nSubject: x\r\nMIME-Version: 1.0\r\n\
            Content-Type: multipart/alternative; boundary=a\r\n\r\n\
            --a\r\nContent-Type: text/plain; name=msg.txt\r\n\r\nplain version\r\n\
            --a\r\nContent-Type: text/html; name=msg.html\r\n\r\n<p>html <b>version</b></p>\r\n\
            --a--\r\n";
        let entry = parse_email(raw, "acc1", "INBOX").unwrap();
        assert!(entry.body_html.unwrap().contains("<b>version</b>"));
        assert_eq!(entry.body_text, "plain version");
    }

    #[test]
    fn test_parse_email_threading_headers() {
        let raw = b"From: sender@example.com\r\nTo: recipient@example.com\r\nSubject: Re: Discussion\r\nDate: Mon, 1 Jan 2024 12:00:00 +0000\r\nMessage-ID: <msg2@example.com>\r\nIn-Reply-To: <msg1@example.com>\r\nReferences: <msg0@example.com> <msg1@example.com>\r\n\r\nBody";
        let entry = parse_email(raw, "acc1", "INBOX").unwrap();
        assert_eq!(entry.message_id, "msg2@example.com");
        assert_eq!(entry.in_reply_to.as_deref(), Some("msg1@example.com"));
        assert_eq!(entry.references.len(), 2);
        assert_eq!(entry.thread_id, "msg0@example.com");
    }

    #[test]
    fn test_parse_email_preview_length() {
        let body = "A ".repeat(200);
        let raw = format!(
            "From: sender@example.com\r\nTo: recipient@example.com\r\nSubject: Preview Test\r\nDate: Mon, 1 Jan 2024 12:00:00 +0000\r\n\r\n{}",
            body
        );
        let entry = parse_email(raw.as_bytes(), "acc1", "INBOX").unwrap();
        assert!(entry.preview.len() <= 120);
    }
}
