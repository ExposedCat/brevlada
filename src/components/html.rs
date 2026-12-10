mod document;

use crate::{
    models::{
        Message,
        html::{self, HTML_NAMESPACE},
    },
    theme,
};
use ego_tree::{NodeRef, iter::Edge};
use lol_html::{Settings, element, html_content::Element};
use scraper::{Html, Node, Selector};
use std::sync::LazyLock;

pub fn has_remote_media(message: &Message) -> bool {
    if let Some(remote) = message.remote_media {
        return remote;
    }
    if !message.body_loaded || message.body_html.is_empty() {
        return false;
    }
    let source = &message.body_html;
    if !html::contains_ascii_case_insensitive(source, b"src")
        && !html::contains_ascii_case_insensitive(source, b"poster")
    {
        return false;
    }
    if let Some(found) = fast_has_remote_media(source) {
        return found;
    }
    if !html::streamable(source) {
        static MEDIA_SELECTOR: LazyLock<Selector> =
            LazyLock::new(|| Selector::parse(MEDIA).unwrap());
        let document = Html::parse_fragment(source);
        return document.select(&MEDIA_SELECTOR).any(|element| {
            MEDIA_ATTRIBUTES
                .into_iter()
                .any(|attribute| element.value().attr(attribute).is_some_and(remote))
        });
    }
    let check = |element: &mut Element<'_, '_>| {
        let remote = MEDIA_ATTRIBUTES.into_iter().any(|attribute| {
            html::attribute(source, element, attribute).is_some_and(|value| remote(&value))
        });
        // Failing stops the scan at the first remote resource.
        if remote {
            Err("remote media".into())
        } else {
            Ok(())
        }
    };
    html::scan(
        source,
        Settings::new()
            .append_element_content_handler(element!(MEDIA, &check))
            // html5ever reads an HTML `<image>` as `<img>`.
            .append_element_content_handler(element!("image[src], image[srcset]", |element| {
                if element.namespace_uri() == HTML_NAMESPACE {
                    check(element)
                } else {
                    Ok(())
                }
            })),
    )
    .is_err()
}

fn fast_has_remote_media(source: &str) -> Option<bool> {
    let bytes = source.as_bytes();
    let mut pos = 0;
    let mut name_buf = [0u8; 16];
    while let Some(rel) = memchr::memchr(b'<', &bytes[pos..]) {
        let lt = pos + rel;
        if lt + 1 >= bytes.len() {
            break;
        }
        let next = bytes[lt + 1];
        if next == b'!' {
            pos = html::skip_bang_tag(bytes, lt)?;
            continue;
        }
        if next == b'?' {
            return None;
        }
        if next == b'/' {
            pos = lt + 2 + memchr::memchr(b'>', &bytes[lt + 2..])? + 1;
            continue;
        }
        if !next.is_ascii_alphabetic() {
            pos = lt + 1;
            continue;
        }
        let (len, cursor) = html::read_tag_name(bytes, lt + 1, &mut name_buf)?;
        if cursor < bytes.len()
            && !matches!(
                bytes[cursor],
                b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0c'
            )
        {
            return None;
        }
        let name = std::str::from_utf8(&name_buf[..len]).ok()?;
        match name {
            "svg" | "math" | "select" | "template" | "frameset" | "xmp" | "iframe" | "noembed"
            | "noframes" | "noscript" | "plaintext" | "textarea" | "title" => return None,
            "script" | "style" => {
                let (tag_end, _) = html::scan_tag_end(bytes, cursor)?;
                let (body_end, close_end) =
                    html::find_closing_rawtext_range(bytes, tag_end, name.as_bytes())?;
                if name == "script"
                    && memchr::memmem::find(&bytes[tag_end..body_end], b"<!--").is_some()
                {
                    return None;
                }
                pos = close_end;
            }
            "img" | "image" | "source" | "video" => {
                let mut seen_src = false;
                let mut seen_srcset = false;
                let mut seen_poster = false;
                let (next_pos, found) = html::scan_attributes(source, cursor, |attr, val| {
                    let check_attr = match (name, attr.len()) {
                        ("img" | "image", 3) if attr.eq_ignore_ascii_case(b"src") => {
                            let first = !seen_src;
                            seen_src = true;
                            first
                        }
                        ("img" | "image" | "source", 6) if attr.eq_ignore_ascii_case(b"srcset") => {
                            let first = !seen_srcset;
                            seen_srcset = true;
                            first
                        }
                        ("video", 6) if attr.eq_ignore_ascii_case(b"poster") => {
                            let first = !seen_poster;
                            seen_poster = true;
                            first
                        }
                        _ => false,
                    };
                    if check_attr && let Some(value) = val {
                        if value.contains('&') {
                            return Err(());
                        }
                        if remote(value) {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                })?;
                if found {
                    return Some(true);
                }
                pos = next_pos;
            }
            _ => {
                pos = html::scan_tag_end(bytes, cursor)?.0;
            }
        }
    }
    Some(false)
}

const MEDIA: &str = "img[src], img[srcset], source[srcset], video[poster]";
const MEDIA_ATTRIBUTES: [&str; 3] = ["src", "srcset", "poster"];

fn remote(value: &str) -> bool {
    value.split(',').any(|candidate| {
        let url = candidate.trim_start();
        url.starts_with("https://")
            || url.starts_with("http://")
            || url.starts_with("//")
            || url.starts_with("cid:")
    })
}

pub fn document(message: &Message, hide_quotes: bool, media: bool) -> String {
    let plain_text_body = message.body_html.is_empty();
    let original = if plain_text_body {
        document::Document::default()
    } else {
        document::parse(&message.body_html)
    };
    let body = if plain_text_body {
        plain_text(&message.body_text, hide_quotes)
    } else {
        original.content
    };
    static CID: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r#"(?i)cid:([^\s"'<>)]+)"#).unwrap());
    let body = if media
        && !message.inline_media.is_empty()
        && html::contains_ascii_case_insensitive(&body, b"cid:")
    {
        CID.replace_all(&body, |captures: &regex::Captures<'_>| {
            let id = captures[1].to_ascii_lowercase();
            message
                .inline_media
                .iter()
                .find(|part| part.content_id == id)
                .map(|part| format!("data:{};base64,{}", part.mime, part.data))
                .unwrap_or_else(|| captures[0].to_owned())
        })
        .into_owned()
    } else {
        body
    };
    let mut output = String::with_capacity(
        280 + theme::HTML_CSS.len()
            + original.styles.len()
            + original.attributes.len()
            + body.len(),
    );
    output.push_str(
        "<!doctype html><html><head><meta charset='utf-8'><meta http-equiv='Content-Security-Policy' content=\"default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src data: https: http:;\"><style>",
    );
    output.push_str(theme::HTML_CSS);
    output.push_str("</style>");
    output.push_str(&original.styles);
    output.push_str("</head><body");
    output.push_str(&original.attributes);
    output.push_str("><div id='brevlada-content' data-plain-text='");
    output.push_str(if plain_text_body { "true" } else { "false" });
    output.push_str("' data-hide-quotes='");
    output.push_str(if hide_quotes { "true" } else { "false" });
    output.push_str("'>");
    output.push_str(&body);
    output.push_str("</div></body></html>");
    output
}

/// Writes what html5ever's serializer writes for `root`, without its
/// character-at-a-time output.
fn serialize(html: &mut String, root: NodeRef<'_, Node>, include_root: bool) {
    // Per open element: whether its text is written raw, and whether its children are left out.
    let mut open: Vec<(bool, bool)> = Vec::new();
    for edge in root.traverse() {
        match edge {
            Edge::Open(node) if include_root || node != root => match node.value() {
                Node::Doctype(doctype) => {
                    html.push_str("<!DOCTYPE ");
                    html.push_str(doctype.name());
                    html.push('>');
                }
                Node::Comment(comment) => {
                    html.push_str("<!--");
                    html.push_str(comment);
                    html.push_str("-->");
                }
                Node::Text(text) => {
                    if open.last().is_some_and(|&(raw, _)| raw) {
                        html.push_str(text);
                    } else {
                        escape(html, text, false);
                    }
                }
                Node::Element(element) => {
                    let ignored = open.last().is_some_and(|&(_, ignored)| ignored);
                    let name = element.name();
                    if !ignored {
                        html.push('<');
                        html.push_str(name);
                        for (attribute, value) in &element.attrs {
                            html.push(' ');
                            // html5ever gives `xmlns` itself an empty prefix.
                            if let Some(prefix) = &attribute.prefix
                                && !prefix.is_empty()
                            {
                                html.push_str(prefix);
                                html.push(':');
                            }
                            html.push_str(&attribute.local);
                            html.push_str("=\"");
                            escape(html, value, true);
                            html.push('"');
                        }
                        html.push('>');
                    }
                    let is_html = *element.name.ns == *HTML_NAMESPACE;
                    open.push((
                        is_html
                            && matches!(
                                name,
                                "style"
                                    | "script"
                                    | "xmp"
                                    | "iframe"
                                    | "noembed"
                                    | "noframes"
                                    | "plaintext"
                            ),
                        ignored
                            || is_html
                                && matches!(
                                    name,
                                    "area"
                                        | "base"
                                        | "basefont"
                                        | "bgsound"
                                        | "br"
                                        | "col"
                                        | "embed"
                                        | "frame"
                                        | "hr"
                                        | "img"
                                        | "input"
                                        | "keygen"
                                        | "link"
                                        | "meta"
                                        | "param"
                                        | "source"
                                        | "track"
                                        | "wbr"
                                ),
                    ));
                }
                _ => {}
            },
            Edge::Close(node) if include_root || node != root => {
                if let Node::Element(element) = node.value()
                    && open.pop().is_some_and(|(_, ignored)| !ignored)
                {
                    html.push_str("</");
                    html.push_str(element.name());
                    html.push('>');
                }
            }
            _ => {}
        }
    }
}

fn escape(html: &mut String, text: &str, attribute: bool) {
    let bytes = text.as_bytes();
    let mut written = 0;
    let mut index = 0;
    while index < bytes.len() {
        let replacement = match bytes[index] {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' if attribute => "&quot;",
            0xC2 if bytes.get(index + 1) == Some(&0xA0) => {
                html.push_str(&text[written..index]);
                html.push_str("&nbsp;");
                index += 2;
                written = index;
                continue;
            }
            _ => {
                index += 1;
                continue;
            }
        };
        html.push_str(&text[written..index]);
        html.push_str(replacement);
        index += 1;
        written = index;
    }
    html.push_str(&text[written..]);
}

fn plain_text(text: &str, hide_quotes: bool) -> String {
    let lines: Vec<_> = text.lines().collect();
    let end = lines.iter().rposition(|line| !line.trim().is_empty());
    let start = end.and_then(|end| {
        if !lines[end].trim_start().starts_with('>') {
            return None;
        }
        let mut start = end;
        while start > 0 {
            let previous = lines[start - 1].trim_start();
            if !previous.is_empty() && !previous.starts_with('>') {
                break;
            }
            start -= 1;
        }
        Some(start)
    });
    let hidden_start = if hide_quotes {
        start.map(|mut index| {
            while index > 0 && lines[index - 1].trim().is_empty() {
                index -= 1;
            }
            if index > 0 && lines[index - 1].trim_end().ends_with("wrote:") {
                index -= 1;
            }
            index
        })
    } else {
        None
    };
    let mut result = String::from("<pre>");
    for (index, line) in lines.iter().take(end.map_or(0, |end| end + 1)).enumerate() {
        if hidden_start == Some(index) {
            break;
        }
        if start == Some(index) && !hide_quotes {
            result.push_str("</pre><details><summary>Quoted reply</summary><pre>");
        } else if index > 0 {
            result.push('\n');
        }
        result.push_str(&gtk::glib::markup_escape_text(line));
    }
    result.push_str("</pre>");
    if start.is_some() && !hide_quotes {
        result.push_str("</details>");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_documents_and_unbalanced_markup_stay_inside_the_measured_root() {
        let html = document(&Message {
            body_html: "<!doctype html><html><head><style>body{padding:0}</style></head><body class='newsletter' style='background:blue'><table><tr><td>Top</td></tr></table></div><p>Bottom</p></body></html>".into(),
            ..Default::default()
        }, false, false);
        let parsed = Html::parse_document(&html);
        let root = parsed
            .select(&Selector::parse("#brevlada-content").unwrap())
            .next()
            .unwrap();
        assert!(root.text().collect::<String>().contains("Bottom"));
        let body = parsed
            .select(&Selector::parse("body").unwrap())
            .next()
            .unwrap();
        assert_eq!(body.value().attr("class"), Some("newsletter"));
        assert_eq!(body.value().attr("style"), Some("background:blue"));
        assert_eq!(parsed.select(&Selector::parse("html").unwrap()).count(), 1);
        assert!(html.find(theme::HTML_CSS).unwrap() < html.find("body{padding:0}").unwrap());
    }

    #[test]
    fn collapses_only_trailing_plain_text_quotes() {
        let html = plain_text(
            "Intro\n> inline quote\nMy reply\n> older reply\n> another line\n\n",
            false,
        );
        assert_eq!(html.matches("<details>").count(), 1);
        assert!(html.starts_with("<pre>Intro\n&gt; inline quote\nMy reply</pre><details>"));
        assert!(!plain_text("> quotation\nMy reply", false).contains("<details>"));
        assert!(!plain_text("Only my reply\n\n", false).contains("<details>"));
        let without_quote = plain_text(
            "My reply\nOn Tuesday, Alice wrote:\n\n> older message\n",
            true,
        );
        assert!(!without_quote.contains("older message"));
        assert!(!without_quote.contains("wrote:"));
        assert!(without_quote.contains("My reply"));
    }

    #[test]
    fn escapes_plain_text_and_collapses_quoted_replies_without_scripts() {
        let html = document(
            &Message {
                body_text: "<script>alert(1)</script>\n> old reply\nnew reply".into(),
                ..Default::default()
            },
            false,
            false,
        );
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(!html.contains("<details>"));
        assert!(html.contains("default-src 'none'"));
    }

    #[test]
    fn remote_images_are_permitted_by_policy_for_webkit_to_load_on_request() {
        let message = Message {
            body_html: "<img src='https://example.com/image.png'>".into(),
            ..Default::default()
        };
        assert!(document(&message, false, false).contains("img-src data: https: http:;"));
    }

    #[test]
    fn short_plain_text_does_not_keep_trailing_blank_lines() {
        assert_eq!(plain_text("Hello\n\n \n", false), "<pre>Hello</pre>");
        assert_eq!(plain_text("Hello", false), "<pre>Hello</pre>");
    }

    #[test]
    fn remote_media_requires_a_loaded_html_image() {
        let mut message = Message {
            body_html: "<img src='https://example.com/image.png'>".into(),
            ..Default::default()
        };
        assert!(!has_remote_media(&message));
        message.body_loaded = true;
        assert!(has_remote_media(&message));
        message.body_html = "<p>Just text</p><img src='cid:logo'>".into();
        assert!(has_remote_media(&message));
    }

    #[test]
    fn replaces_cid_image_only_when_media_is_enabled() {
        let message = Message {
            body_html: "<img src='cid:logo@example.com'>".into(),
            inline_media: vec![crate::models::InlineMedia {
                content_id: "logo@example.com".into(),
                mime: "image/png".into(),
                data: "aGVsbG8=".into(),
            }],
            ..Default::default()
        };
        assert!(document(&message, false, false).contains("cid:logo@example.com"));
        assert!(document(&message, false, true).contains("data:image/png;base64,aGVsbG8="));
    }
}
