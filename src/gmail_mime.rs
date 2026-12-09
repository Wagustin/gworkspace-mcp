//! MIME message builder for Gmail send and draft operations with stricter header validation.

use std::fmt::Write as _;
use std::path::Path;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;

use crate::error::{Error, Result};
use crate::util::rand_hex;

/// Single MIME attachment part ready to be serialized into `multipart/mixed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MimeAttachment {
    pub filename: String,
    pub content_type: String,
    pub content: Vec<u8>,
}

/// Inputs to [`build_mime_message`] and [`build_mime_message_with_boundary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MimeMessageOptions<'a> {
    pub to: &'a [String],
    pub cc: Option<&'a [String]>,
    pub bcc: Option<&'a [String]>,
    pub subject: &'a str,
    pub body: &'a str,
    pub in_reply_to: Option<&'a str>,
    pub references: Option<&'a str>,
    pub attachments: &'a [MimeAttachment],
}

/// RFC 2047 encoded-word for any non-ASCII content in headers.
///
/// Matches the JS check `/^[\x00-\x7F]*$/` (ASCII including control bytes).
pub fn encode_header(value: &str) -> String {
    if value.is_ascii() {
        value.to_string()
    } else {
        format!("=?UTF-8?B?{}?=", STANDARD.encode(value.as_bytes()))
    }
}

/// Maps a filename extension (case-insensitive) to a MIME content type,
/// falling back to `application/octet-stream`.
pub fn attachment_content_type(filename: &str) -> &'static str {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("pdf") => "application/pdf",
        Some("txt") => "text/plain",
        Some("csv") => "text/csv",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

/// Replaces ASCII control characters (`0x00..=0x1F` and `0x7F`) with `_`,
/// preventing Gmail from truncating displayed attachment filenames.
pub fn sanitize_attachment_filename(filename: &str) -> String {
    filename
        .chars()
        .map(|c| if c.is_ascii_control() { '_' } else { c })
        .collect()
}

/// Formats `name="value"` for printable ASCII (`0x20..=0x7E`), otherwise
/// RFC 2231 `name*=UTF-8''...` using `encodeURIComponent` plus `'()*` escaped.
pub fn mime_parameter(name: &str, value: &str) -> String {
    if value.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
        let mut escaped = String::with_capacity(value.len());
        for ch in value.chars() {
            if ch == '\\' || ch == '"' {
                escaped.push('\\');
            }
            escaped.push(ch);
        }
        format!("{name}=\"{escaped}\"")
    } else {
        let mut encoded = String::with_capacity(value.len() * 3);
        for &b in value.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~') {
                encoded.push(b as char);
            } else {
                let _ = write!(encoded, "%{b:02X}");
            }
        }
        format!("{name}*=UTF-8''{encoded}")
    }
}

fn reject_header_crlf(field: &str, value: &str) -> Result<()> {
    if value.contains(['\r', '\n']) {
        return Err(Error::User(format!(
            "Invalid {field}: header values must not contain CR or LF characters."
        )));
    }
    Ok(())
}

/// Builds an RFC 2822 / MIME message, generating a random `mime-boundary-<32 hex>`
/// boundary when attachments are present.
pub fn build_mime_message(opts: &MimeMessageOptions<'_>) -> Result<String> {
    let boundary = if opts.attachments.is_empty() {
        None
    } else {
        Some(format!("mime-boundary-{}", rand_hex(16)))
    };
    build_mime_message_with_boundary(opts, boundary.as_deref())
}

/// Builds an RFC 2822 / MIME message using the supplied `boundary` when
/// attachments are present (or generating one if `None`).
pub fn build_mime_message_with_boundary(
    opts: &MimeMessageOptions<'_>,
    boundary: Option<&str>,
) -> Result<String> {
    for addr in opts.to {
        reject_header_crlf("to", addr)?;
    }
    if let Some(cc) = opts.cc {
        for addr in cc {
            reject_header_crlf("cc", addr)?;
        }
    }
    if let Some(bcc) = opts.bcc {
        for addr in bcc {
            reject_header_crlf("bcc", addr)?;
        }
    }
    reject_header_crlf("subject", opts.subject)?;
    if let Some(in_reply_to) = opts.in_reply_to {
        reject_header_crlf("In-Reply-To", in_reply_to)?;
    }
    if let Some(references) = opts.references {
        reject_header_crlf("References", references)?;
    }

    let owned_boundary;
    let effective_boundary = if opts.attachments.is_empty() {
        None
    } else if let Some(b) = boundary {
        reject_header_crlf("boundary", b)?;
        Some(b)
    } else {
        owned_boundary = format!("mime-boundary-{}", rand_hex(16));
        Some(owned_boundary.as_str())
    };

    const TEXT_CT: &str = "Content-Type: text/plain; charset=\"UTF-8\"";
    const TEXT_CTE: &str = "Content-Transfer-Encoding: 8bit";

    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("To: {}", opts.to.join(", ")));
    if let Some(cc) = opts.cc.filter(|c| !c.is_empty()) {
        lines.push(format!("Cc: {}", cc.join(", ")));
    }
    if let Some(bcc) = opts.bcc.filter(|b| !b.is_empty()) {
        lines.push(format!("Bcc: {}", bcc.join(", ")));
    }
    lines.push(format!("Subject: {}", encode_header(opts.subject)));
    lines.push("MIME-Version: 1.0".to_string());

    if let Some(b) = effective_boundary {
        lines.push(format!("Content-Type: multipart/mixed; boundary=\"{b}\""));
    } else {
        lines.push(TEXT_CT.to_string());
        lines.push(TEXT_CTE.to_string());
    }

    if let Some(in_reply_to) = opts.in_reply_to.filter(|s| !s.is_empty()) {
        lines.push(format!("In-Reply-To: {in_reply_to}"));
    }
    if let Some(references) = opts.references.filter(|s| !s.is_empty()) {
        lines.push(format!("References: {references}"));
    }
    lines.push(String::new());

    let Some(b) = effective_boundary else {
        lines.push(opts.body.to_string());
        return Ok(lines.join("\r\n"));
    };

    lines.push(format!("--{b}"));
    lines.push(TEXT_CT.to_string());
    lines.push(TEXT_CTE.to_string());
    lines.push(String::new());
    lines.push(opts.body.to_string());

    for attachment in opts.attachments {
        lines.push(format!("--{b}"));
        lines.push(format!(
            "Content-Type: {}; {}",
            attachment.content_type,
            mime_parameter("name", &attachment.filename)
        ));
        lines.push("Content-Transfer-Encoding: base64".to_string());
        lines.push(format!(
            "Content-Disposition: attachment; {}",
            mime_parameter("filename", &attachment.filename)
        ));
        lines.push(String::new());

        let b64 = STANDARD.encode(&attachment.content);
        if b64.is_empty() {
            lines.push(String::new());
        } else {
            for chunk in b64.as_bytes().chunks(76) {
                if let Ok(s) = std::str::from_utf8(chunk) {
                    lines.push(s.to_string());
                }
            }
        }
    }

    lines.push(format!("--{b}--"));
    lines.push(String::new());

    Ok(lines.join("\r\n"))
}

/// Encodes a MIME message as unpadded base64url for Gmail's `message.raw` field.
pub fn encode_raw_message(mime: &str) -> String {
    URL_SAFE_NO_PAD.encode(mime.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_header_ascii_and_utf8() {
        assert_eq!(encode_header("Hello, World!"), "Hello, World!");
        assert_eq!(encode_header("ASCII\twith\x01ctrl"), "ASCII\twith\x01ctrl");
        assert_eq!(encode_header("café"), "=?UTF-8?B?Y2Fmw6k=?=");
        assert_eq!(
            encode_header("日本語 🚀"),
            "=?UTF-8?B?5pel5pys6KqeIPCfmoA=?="
        );
    }

    #[test]
    fn attachment_content_type_mapping() {
        assert_eq!(attachment_content_type("pic.PNG"), "image/png");
        assert_eq!(attachment_content_type("photo.jpg"), "image/jpeg");
        assert_eq!(attachment_content_type("photo.JPEG"), "image/jpeg");
        assert_eq!(attachment_content_type("anim.gif"), "image/gif");
        assert_eq!(attachment_content_type("img.webp"), "image/webp");
        assert_eq!(attachment_content_type("doc.pdf"), "application/pdf");
        assert_eq!(attachment_content_type("notes.txt"), "text/plain");
        assert_eq!(attachment_content_type("data.csv"), "text/csv");
        assert_eq!(attachment_content_type("archive.zip"), "application/zip");
        assert_eq!(
            attachment_content_type("binary.bin"),
            "application/octet-stream"
        );
        assert_eq!(
            attachment_content_type(".bashrc"),
            "application/octet-stream"
        );
    }

    #[test]
    fn mime_parameter_ascii_and_rfc2231() {
        assert_eq!(mime_parameter("name", "report.pdf"), "name=\"report.pdf\"");
        assert_eq!(
            mime_parameter("filename", r#"a"b\c.txt"#),
            r#"filename="a\"b\\c.txt""#
        );
        assert_eq!(
            mime_parameter("name", "café (1)'*.txt"),
            "name*=UTF-8''caf%C3%A9%20%281%29%27%2A.txt"
        );
        assert_eq!(
            mime_parameter("filename", "bad\nname.txt"),
            "filename*=UTF-8''bad%0Aname.txt"
        );
        assert_eq!(
            mime_parameter("name", "a-b_c.d!~9.txt"),
            "name=\"a-b_c.d!~9.txt\""
        );
        // Non-ASCII triggers RFC 2231; -_.!~ stay literal, '()* become %27%28%29%2A
        assert_eq!(
            mime_parameter("name", "é-_.!~'()*"),
            "name*=UTF-8''%C3%A9-_.!~%27%28%29%2A"
        );
    }

    #[test]
    fn sanitize_filename_replaces_control_chars() {
        assert_eq!(
            sanitize_attachment_filename("ok\x00\r\n\x1F\x7F.txt"),
            "ok_____.txt"
        );
        assert_eq!(sanitize_attachment_filename("café.pdf"), "café.pdf");
    }

    #[test]
    fn plain_text_mime_byte_for_byte() {
        let to = vec![
            "alice@example.com".to_string(),
            "bob@example.com".to_string(),
        ];
        let cc = vec!["carol@example.com".to_string()];
        let bcc = vec!["dave@example.com".to_string()];
        let opts = MimeMessageOptions {
            to: &to,
            cc: Some(&cc),
            bcc: Some(&bcc),
            subject: "Re: Status",
            body: "Line 1\r\nLine 2",
            in_reply_to: Some("<orig@example.com>"),
            references: Some("<root@example.com> <orig@example.com>"),
            attachments: &[],
        };
        let mime = build_mime_message(&opts).expect("plain mime");
        let expected = concat!(
            "To: alice@example.com, bob@example.com\r\n",
            "Cc: carol@example.com\r\n",
            "Bcc: dave@example.com\r\n",
            "Subject: Re: Status\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: text/plain; charset=\"UTF-8\"\r\n",
            "Content-Transfer-Encoding: 8bit\r\n",
            "In-Reply-To: <orig@example.com>\r\n",
            "References: <root@example.com> <orig@example.com>\r\n",
            "\r\n",
            "Line 1\r\nLine 2"
        );
        assert_eq!(mime, expected);
        assert_eq!(
            encode_raw_message(&mime),
            URL_SAFE_NO_PAD.encode(expected.as_bytes())
        );
    }

    #[test]
    fn multipart_mime_with_wrapped_base64_and_random_boundary() {
        let to = vec!["alice@example.com".to_string()];
        // 60 bytes -> 80 base64 chars -> 76 + 4 chars
        let payload = vec![b'A'; 60];
        let attachments = vec![
            MimeAttachment {
                filename: "café (1).txt".to_string(),
                content_type: "text/plain".to_string(),
                content: payload,
            },
            MimeAttachment {
                filename: "empty.bin".to_string(),
                content_type: "application/octet-stream".to_string(),
                content: Vec::new(),
            },
        ];
        let opts = MimeMessageOptions {
            to: &to,
            cc: None,
            bcc: None,
            subject: "café",
            body: "See attached.",
            in_reply_to: None,
            references: None,
            attachments: &attachments,
        };

        let deterministic = build_mime_message_with_boundary(
            &opts,
            Some("mime-boundary-0123456789abcdef0123456789abcdef"),
        )
        .expect("multipart mime");
        let expected = concat!(
            "To: alice@example.com\r\n",
            "Subject: =?UTF-8?B?Y2Fmw6k=?=\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"mime-boundary-0123456789abcdef0123456789abcdef\"\r\n",
            "\r\n",
            "--mime-boundary-0123456789abcdef0123456789abcdef\r\n",
            "Content-Type: text/plain; charset=\"UTF-8\"\r\n",
            "Content-Transfer-Encoding: 8bit\r\n",
            "\r\n",
            "See attached.\r\n",
            "--mime-boundary-0123456789abcdef0123456789abcdef\r\n",
            "Content-Type: text/plain; name*=UTF-8''caf%C3%A9%20%281%29.txt\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "Content-Disposition: attachment; filename*=UTF-8''caf%C3%A9%20%281%29.txt\r\n",
            "\r\n",
            "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFB\r\n",
            "QUFB\r\n",
            "--mime-boundary-0123456789abcdef0123456789abcdef\r\n",
            "Content-Type: application/octet-stream; name=\"empty.bin\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "Content-Disposition: attachment; filename=\"empty.bin\"\r\n",
            "\r\n",
            "\r\n",
            "--mime-boundary-0123456789abcdef0123456789abcdef--\r\n"
        );
        assert_eq!(deterministic, expected);

        // Random boundary format check: mime-boundary- + 32 hex
        let random = build_mime_message(&opts).expect("random boundary");
        let boundary_line = random
            .lines()
            .find(|l| l.starts_with("Content-Type: multipart/mixed; boundary=\""))
            .expect("boundary header");
        let hex_part = boundary_line
            .strip_prefix("Content-Type: multipart/mixed; boundary=\"mime-boundary-")
            .and_then(|s| s.strip_suffix('"'))
            .expect("boundary prefix/suffix");
        assert_eq!(hex_part.len(), 32);
        assert!(hex_part.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn rejects_crlf_in_headers() {
        let good_to = vec!["alice@example.com".to_string()];
        let bad_to = vec!["alice@example.com\r\nBcc: evil@example.com".to_string()];

        let err = build_mime_message(&MimeMessageOptions {
            to: &bad_to,
            cc: None,
            bcc: None,
            subject: "Hi",
            body: "Body",
            in_reply_to: None,
            references: None,
            attachments: &[],
        })
        .unwrap_err();
        assert!(matches!(err, Error::User(_)));

        let bad_cc = vec!["carol@example.com\nX-Evil: 1".to_string()];
        let err = build_mime_message(&MimeMessageOptions {
            to: &good_to,
            cc: Some(&bad_cc),
            bcc: None,
            subject: "Hi",
            body: "Body",
            in_reply_to: None,
            references: None,
            attachments: &[],
        })
        .unwrap_err();
        assert!(matches!(err, Error::User(_)));

        let bad_bcc = vec!["dave@example.com\rX-Evil: 1".to_string()];
        let err = build_mime_message(&MimeMessageOptions {
            to: &good_to,
            cc: None,
            bcc: Some(&bad_bcc),
            subject: "Hi",
            body: "Body",
            in_reply_to: None,
            references: None,
            attachments: &[],
        })
        .unwrap_err();
        assert!(matches!(err, Error::User(_)));

        let err = build_mime_message(&MimeMessageOptions {
            to: &good_to,
            cc: None,
            bcc: None,
            subject: "Bad\r\nSubject",
            body: "Body",
            in_reply_to: None,
            references: None,
            attachments: &[],
        })
        .unwrap_err();
        assert!(matches!(err, Error::User(_)));
    }
}
