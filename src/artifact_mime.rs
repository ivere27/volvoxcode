//! Shared artifact MIME sniffing, filename sanitization, Content-Disposition parsing,
//! and disguised `200 OK` error-page detection for local and remote attachments.

use std::{io::Read, path::Path};

const MAX_SNIFF_BYTES: usize = 512;
const MAX_FILENAME_BYTES: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRemoteArtifact {
    pub name: String,
    pub mime: String,
}

/// Sniff well-known binary/document formats and HTML error pages from the leading bytes.
pub fn sniff_mime(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if head.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if head.starts_with(b"%PDF-") {
        return Some("application/pdf");
    }
    if looks_like_html(head) {
        return Some("text/html");
    }
    None
}

/// Returns true when leading bytes begin with `<!doctype html` or `<html`
/// (case-insensitive, skipping optional UTF-8 BOM and ASCII whitespace).
pub fn looks_like_html(head: &[u8]) -> bool {
    let mut slice = head;
    if let Some(rest) = slice.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        slice = rest;
    }
    while let Some((&b, rest)) = slice.split_first() {
        if b.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    if slice.is_empty() || slice[0] != b'<' {
        return false;
    }
    starts_with_ascii_ci(slice, b"<!doctype html") || starts_with_ascii_ci(slice, b"<html")
}

fn starts_with_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    if haystack.len() < needle.len() {
        return false;
    }
    if !haystack[..needle.len()].eq_ignore_ascii_case(needle) {
        return false;
    }
    haystack
        .get(needle.len())
        .is_none_or(|b| b.is_ascii_whitespace() || matches!(*b, b'>' | b'/'))
}

pub fn mime_from_extension(name_or_path: &str) -> Option<&'static str> {
    let base = name_or_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name_or_path);
    let (_, ext) = base.rsplit_once('.')?;
    if ext.is_empty() {
        return None;
    }
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "svg" => Some("image/svg+xml"),
        "pdf" => Some("application/pdf"),
        "txt" | "md" | "markdown" | "log" | "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "go"
        | "java" | "c" | "h" | "cc" | "cpp" | "hpp" | "sh" | "patch" | "diff" => Some("text/plain"),
        "csv" => Some("text/csv"),
        "json" => Some("application/json"),
        "xml" => Some("application/xml"),
        "yaml" | "yml" => Some("application/yaml"),
        "toml" => Some("application/toml"),
        "html" | "htm" => Some("text/html"),
        _ => None,
    }
}

pub fn canonical_extension(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/svg+xml" => Some("svg"),
        "application/pdf" => Some("pdf"),
        "text/html" => Some("html"),
        "text/plain" => Some("txt"),
        "text/csv" => Some("csv"),
        "application/json" => Some("json"),
        "application/xml" | "text/xml" => Some("xml"),
        "application/yaml" | "text/yaml" => Some("yaml"),
        "application/toml" => Some("toml"),
        _ => None,
    }
}

/// Detect MIME type for a local file: binary magic bytes take priority over extension,
/// while HTML-looking content inside explicit text/code files stays `text/plain`.
pub fn mime_for_path(path: &Path) -> &'static str {
    let mut head = [0u8; MAX_SNIFF_BYTES];
    let read_len = std::fs::File::open(path)
        .and_then(|mut f| {
            let mut total = 0usize;
            while total < head.len() {
                match f.read(&mut head[total..]) {
                    Ok(0) => break,
                    Ok(n) => total += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            Ok(total)
        })
        .unwrap_or(0);
    let sniffed = sniff_mime(&head[..read_len]);
    if let Some(m) = sniffed {
        if m != "text/html" {
            return m;
        }
    }
    let ext_mime = path
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(mime_from_extension);
    if let Some(m) = ext_mime {
        return m;
    }
    sniffed.unwrap_or("application/octet-stream")
}

/// Strip parameters (e.g. `; charset=utf-8`), lowercase, and discard empty or generic values.
pub fn normalize_content_type(raw: &str) -> Option<String> {
    let media = raw.split(';').next()?.trim().to_ascii_lowercase();
    if media.is_empty() || media == "application/octet-stream" {
        return None;
    }
    Some(media)
}

fn is_binary_media_mime(mime: &str) -> bool {
    (mime.starts_with("image/") && mime != "image/svg+xml") || mime == "application/pdf"
}

fn is_disguised_error_mime(mime: &str) -> bool {
    matches!(
        mime,
        "text/html"
            | "application/xhtml+xml"
            | "application/json"
            | "text/json"
            | "text/plain"
            | "application/xml"
            | "text/xml"
    )
}

/// Detect disguised JSON/XML error payloads even when `Content-Type` is missing or
/// generic `application/octet-stream`. Intentionally strict to avoid false positives.
fn sniff_disguised_text_error(head: &[u8]) -> Option<&'static str> {
    let mut slice = head;
    if let Some(rest) = slice.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        slice = rest;
    }
    while let Some((&b, rest)) = slice.split_first() {
        if b.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    if slice.len() >= 5 && slice[..5].eq_ignore_ascii_case(b"<?xml") {
        let next_ok = slice
            .get(5)
            .is_none_or(|b| b.is_ascii_whitespace() || *b == b'?');
        if next_ok {
            return Some("application/xml");
        }
    }
    if let Some(rest) = slice.strip_prefix(b"{") {
        let mut after = rest;
        while let Some((&b, next)) = after.split_first() {
            if b.is_ascii_whitespace() {
                after = next;
            } else {
                break;
            }
        }
        if after.first() == Some(&b'"') {
            return Some("application/json");
        }
    }
    None
}

fn has_extension(name: &str) -> bool {
    match name.rsplit_once('.') {
        Some((stem, ext)) => !stem.is_empty() && !ext.is_empty(),
        None => false,
    }
}

/// Decode `%XX` UTF-8 percent-encoding, leaving malformed `%` sequences intact.
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Sanitize a candidate filename to satisfy `domain::is_valid_artifact_name`,
/// dropping directory prefixes, colons, null bytes, and control characters.
pub fn sanitize_filename(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_control() || matches!(ch, '/' | '\\' | '\0' | ':') {
            continue;
        }
        cleaned.push(ch);
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || matches!(trimmed, "." | "..") {
        return None;
    }
    let result = truncate_filename(trimmed, MAX_FILENAME_BYTES);
    crate::domain::is_valid_artifact_name(&result).then_some(result)
}

fn truncate_filename(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_owned();
    }
    if let Some((stem, ext)) = name.rsplit_once('.') {
        let ext_len = ext.len() + 1;
        if !stem.is_empty() && !ext.is_empty() && ext_len < max_bytes {
            let mut stem_end = max_bytes - ext_len;
            while stem_end > 0 && !stem.is_char_boundary(stem_end) {
                stem_end -= 1;
            }
            if stem_end > 0 {
                return format!("{}.{ext}", &stem[..stem_end]);
            }
        }
    }
    let mut end = max_bytes;
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_owned()
}

/// Parse `filename*` (RFC 5987, preferred) or `filename` from a `Content-Disposition` header.
pub fn parse_content_disposition_filename(header: &str) -> Option<String> {
    let mut filename_star: Option<String> = None;
    let mut filename_plain: Option<String> = None;

    for part in split_header_params(header) {
        let Some((raw_key, raw_val)) = part.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = raw_val.trim();
        if key == "filename*" {
            let unquoted = unquote_header_value(val);
            let encoded = if let Some((_, rest)) = unquoted.split_once("''") {
                rest
            } else {
                unquoted.as_str()
            };
            let decoded = percent_decode(encoded);
            if let Some(name) = sanitize_filename(&decoded) {
                filename_star = Some(name);
            }
        } else if key == "filename" {
            let unquoted = unquote_header_value(val);
            if let Some(name) = sanitize_filename(&unquoted) {
                filename_plain = Some(name);
            }
        }
    }

    filename_star.or(filename_plain)
}

fn split_header_params(header: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = header.as_bytes();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_quotes = false;
            }
        } else if b == b'"' {
            in_quotes = true;
        } else if b == b';' {
            parts.push(&header[start..i]);
            start = i + 1;
        }
    }
    parts.push(&header[start..]);
    parts
}

fn unquote_header_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        trimmed.to_owned()
    }
}

fn basename_from_url(raw_url: &str) -> Option<String> {
    let parsed = crate::url_lite::Url::parse(raw_url.trim()).ok()?;
    let path = parsed.path();
    let last = path.rsplit('/').find(|seg| !seg.is_empty())?;
    let decoded = percent_decode(last);
    sanitize_filename(&decoded)
}

/// Extract the initial sanitized attachment name from a URL path, falling back to `"download"`.
pub fn suggested_name_from_url(raw_url: &str) -> String {
    basename_from_url(raw_url).unwrap_or_else(|| "download".to_owned())
}

/// Resolve the final filename and MIME type of a downloaded remote attachment,
/// rejecting disguised `200 OK` HTML/JSON/text/XML error responses when binary media is expected.
pub fn resolve_remote_artifact(
    head: &[u8],
    content_type: Option<&str>,
    content_disposition: Option<&str>,
    final_url: &str,
    initial_url: &str,
) -> Result<ResolvedRemoteArtifact, String> {
    let disp_name = content_disposition.and_then(parse_content_disposition_filename);
    let final_name = basename_from_url(final_url);
    let initial_name = basename_from_url(initial_url);

    let expected_mime = disp_name
        .as_deref()
        .and_then(mime_from_extension)
        .or_else(|| final_name.as_deref().and_then(mime_from_extension))
        .or_else(|| initial_name.as_deref().and_then(mime_from_extension));

    let chosen_base = disp_name.or(final_name).or(initial_name);
    let display_name = chosen_base.as_deref().unwrap_or("download");

    let sniffed = sniff_mime(head);
    let header_mime = content_type.and_then(normalize_content_type);

    if let Some(expected) = expected_mime {
        if is_binary_media_mime(expected) {
            let valid_binary = sniffed.is_some_and(is_binary_media_mime);
            if !valid_binary {
                let actual = if sniffed == Some("text/html") {
                    Some("text/html")
                } else {
                    header_mime
                        .as_deref()
                        .filter(|m| is_disguised_error_mime(m))
                        .or_else(|| sniff_disguised_text_error(head))
                };
                if let Some(got) = actual {
                    return Err(format!(
                        "expected image/binary for '{display_name}', but server returned {got} (possible login or error page)"
                    ));
                }
            }
        }
    }

    let mime = if let Some(m) = sniffed {
        m.to_owned()
    } else if let Some(m) = header_mime {
        m
    } else if let Some(m) = expected_mime {
        m.to_owned()
    } else {
        "application/octet-stream".to_owned()
    };

    let mut name = match chosen_base {
        Some(base) => {
            if !has_extension(&base) {
                if let Some(ext) = sniffed.and_then(canonical_extension) {
                    format!("{base}.{ext}")
                } else {
                    base
                }
            } else {
                base
            }
        }
        None => match canonical_extension(&mime) {
            Some(ext) => format!("download.{ext}"),
            None => "download".to_owned(),
        },
    };
    name = sanitize_filename(&name).unwrap_or_else(|| "download".to_owned());

    Ok(ResolvedRemoteArtifact { name, mime })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_HEAD: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
    const JPEG_HEAD: &[u8] = b"\xff\xd8\xff\xe0\x00\x10JFIF";
    const WEBP_HEAD: &[u8] = b"RIFF\x24\x00\x00\x00WEBPVP8 ";
    const GIF87_HEAD: &[u8] = b"GIF87a\x01\x00\x01\x00";
    const GIF89_HEAD: &[u8] = b"GIF89a\x01\x00\x01\x00";
    const PDF_HEAD: &[u8] = b"%PDF-1.7\n";

    #[test]
    fn magic_bytes_override_wrong_extension_and_octet_stream() {
        assert_eq!(sniff_mime(PNG_HEAD), Some("image/png"));
        assert_eq!(sniff_mime(JPEG_HEAD), Some("image/jpeg"));
        assert_eq!(sniff_mime(WEBP_HEAD), Some("image/webp"));
        assert_eq!(sniff_mime(GIF87_HEAD), Some("image/gif"));
        assert_eq!(sniff_mime(GIF89_HEAD), Some("image/gif"));
        assert_eq!(sniff_mime(PDF_HEAD), Some("application/pdf"));
        assert_eq!(
            sniff_mime(b"\xef\xbb\xbf  \n<!DOCTYPE html><html>"),
            Some("text/html")
        );
        assert_eq!(sniff_mime(b"  <html lang=\"en\">"), Some("text/html"));
        assert_eq!(sniff_mime(b"plain text"), None);

        let res = resolve_remote_artifact(
            PNG_HEAD,
            Some("application/octet-stream"),
            None,
            "https://example.com/file.bin",
            "https://example.com/file.bin",
        )
        .unwrap();
        assert_eq!(res.mime, "image/png");
        assert_eq!(res.name, "file.bin");

        let no_ext = resolve_remote_artifact(
            PNG_HEAD,
            Some("application/octet-stream"),
            None,
            "https://example.com/download?id=123",
            "https://example.com/download?id=123",
        )
        .unwrap();
        assert_eq!(no_ext.mime, "image/png");
        assert_eq!(no_ext.name, "download.png");
    }

    #[test]
    fn content_disposition_parsing_and_sanitization() {
        assert_eq!(
            parse_content_disposition_filename(
                "attachment; filename=\"fallback.png\"; filename*=UTF-8''%EA%B0%80%EB%82%98.png"
            )
            .as_deref(),
            Some("가나.png")
        );
        assert_eq!(
            parse_content_disposition_filename("attachment; filename=\"../../etc/passwd\x07:x\""),
            Some("passwdx".to_owned())
        );
        assert_eq!(
            parse_content_disposition_filename("attachment; filename=\"a;b\\\"c.pdf\""),
            Some("a;b\"c.pdf".to_owned())
        );
        assert_eq!(
            parse_content_disposition_filename("attachment; filename=\"..\""),
            None
        );
    }

    #[test]
    fn disguised_200_error_responses_blocked_except_svg_and_text() {
        for (url, ct, body) in [
            (
                "https://example.com/a.png",
                Some("text/html; charset=utf-8"),
                b"<html>login</html>".as_slice(),
            ),
            (
                "https://example.com/a.png",
                Some("application/octet-stream"),
                b"<!doctype html><html>error</html>".as_slice(),
            ),
            (
                "https://example.com/a.pdf",
                Some("application/json"),
                b"{\"error\":\"denied\"}".as_slice(),
            ),
            (
                "https://example.com/a.jpg",
                Some("text/plain"),
                b"not found".as_slice(),
            ),
            (
                "https://example.com/a.webp",
                Some("application/xml"),
                b"<error/>".as_slice(),
            ),
        ] {
            let err = resolve_remote_artifact(body, ct, None, url, url).unwrap_err();
            assert!(err.contains("expected image/binary"), "{url}: {err}");
        }

        // Valid SVG (XML-based) is allowed.
        let svg = resolve_remote_artifact(
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
            Some("application/xml"),
            None,
            "https://example.com/icon.svg",
            "https://example.com/icon.svg",
        )
        .unwrap();
        assert_eq!(svg.name, "icon.svg");
        assert_eq!(svg.mime, "application/xml");

        // Explicit HTML and text attachments are allowed.
        let html = resolve_remote_artifact(
            b"<!doctype html><html></html>",
            Some("text/html"),
            None,
            "https://example.com/page.html",
            "https://example.com/page.html",
        )
        .unwrap();
        assert_eq!(html.mime, "text/html");

        let txt = resolve_remote_artifact(
            b"hello world",
            Some("text/plain"),
            None,
            "https://example.com/note.txt",
            "https://example.com/note.txt",
        )
        .unwrap();
        assert_eq!(txt.mime, "text/plain");

        // A .png URL returning a real JPEG is allowed (valid binary image).
        let jpeg_as_png = resolve_remote_artifact(
            JPEG_HEAD,
            Some("image/jpeg"),
            None,
            "https://example.com/photo.png",
            "https://example.com/photo.png",
        )
        .unwrap();
        assert_eq!(jpeg_as_png.mime, "image/jpeg");
    }

    #[test]
    fn mime_for_path_preserves_text_ext_for_html_snippet_and_sniffs_binary() {
        let dir = tempfile::tempdir().unwrap();
        let txt_path = dir.path().join("notes.txt");
        std::fs::write(&txt_path, b"<html>hello</html>").unwrap();
        assert_eq!(mime_for_path(&txt_path), "text/plain");

        let bin_path = dir.path().join("renamed.bin");
        std::fs::write(&bin_path, PNG_HEAD).unwrap();
        assert_eq!(mime_for_path(&bin_path), "image/png");
    }

    #[test]
    fn octet_stream_json_and_xml_error_payloads_blocked_without_false_positives() {
        for (url, body) in [
            (
                "https://example.com/a.png",
                b"{\"error\":\"denied\"}".as_slice(),
            ),
            (
                "https://example.com/a.pdf",
                b"\xef\xbb\xbf  \n{ \"code\": 403 }".as_slice(),
            ),
            (
                "https://example.com/a.jpg",
                b"  <?xml version=\"1.0\"?><error/>".as_slice(),
            ),
        ] {
            let err =
                resolve_remote_artifact(body, Some("application/octet-stream"), None, url, url)
                    .unwrap_err();
            assert!(err.contains("expected image/binary"), "{url}: {err}");
        }

        // Arbitrary binary starting with `{` followed by non-quote is NOT falsely flagged as JSON.
        let ok_bin = resolve_remote_artifact(
            b"{\x01\x02\x03binary",
            Some("application/octet-stream"),
            None,
            "https://example.com/a.png",
            "https://example.com/a.png",
        );
        assert!(ok_bin.is_ok());

        // Explicit .json / .xml / .svg attachments remain allowed.
        for (url, ct, body) in [
            (
                "https://example.com/data.json",
                Some("application/octet-stream"),
                b"{\"ok\":true}".as_slice(),
            ),
            (
                "https://example.com/doc.xml",
                Some("application/octet-stream"),
                b"<?xml version=\"1.0\"?><root/>".as_slice(),
            ),
            (
                "https://example.com/icon.svg",
                Some("application/octet-stream"),
                b"<?xml version=\"1.0\"?><svg/>".as_slice(),
            ),
        ] {
            assert!(
                resolve_remote_artifact(body, ct, None, url, url).is_ok(),
                "{url}"
            );
        }
    }
}
