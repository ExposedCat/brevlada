//! Email HTML: html5ever trees for readers that need structure, and a
//! streaming lol_html scan for checks that only look at tags.
#[cfg(test)]
mod parity;

use lol_html::{HtmlRewriter, Settings, errors::RewritingError, html_content::Element};
use memchr::{memchr, memchr2};
use scraper::ElementRef;
use serde_json::Value;
use std::cell::OnceCell;

pub const HTML_NAMESPACE: &str = "http://www.w3.org/1999/xhtml";

/// An HTML source parsed on first use, at most once per parse mode, so every
/// reader of one message body shares the same trees.
pub struct Html<'a> {
    pub source: &'a str,
    fragment: OnceCell<scraper::Html>,
    document: OnceCell<scraper::Html>,
    json_ld: OnceCell<Vec<Value>>,
}

impl<'a> Html<'a> {
    pub fn new(source: &'a str) -> Self {
        Self {
            source,
            fragment: OnceCell::new(),
            document: OnceCell::new(),
            json_ld: OnceCell::new(),
        }
    }

    pub fn fragment(&self) -> &scraper::Html {
        self.fragment
            .get_or_init(|| scraper::Html::parse_fragment(self.source))
    }

    pub fn document(&self) -> &scraper::Html {
        self.document
            .get_or_init(|| scraper::Html::parse_document(self.source))
    }

    pub(crate) fn json_ld(&self, init: impl FnOnce() -> Vec<Value>) -> &[Value] {
        self.json_ld.get_or_init(init)
    }
}

/// Fast ASCII case-insensitive substring check using SIMD first-byte scanning.
/// `needle` must be non-empty lowercase ASCII.
pub fn contains_ascii_case_insensitive(haystack: &str, needle: &[u8]) -> bool {
    let bytes = haystack.as_bytes();
    let len = needle.len();
    if len == 0 || bytes.len() < len {
        return false;
    }
    let first = needle[0];
    let first_upper = first.to_ascii_uppercase();
    let mut offset = 0;
    let limit = bytes.len() - len + 1;
    while offset < limit {
        let found = if first == first_upper {
            memchr(first, &bytes[offset..limit])
        } else {
            memchr2(first, first_upper, &bytes[offset..limit])
        };
        let Some(pos) = found else {
            return false;
        };
        let start = offset + pos;
        if bytes[start..start + len].eq_ignore_ascii_case(needle) {
            return true;
        }
        offset = start + 1;
    }
    false
}

/// The element's text without `skip` elements, with `block` elements set
/// apart by spaces. Template contents are left out.
pub fn layout_text(
    element: ElementRef<'_>,
    skip: impl Fn(&str) -> bool,
    block: impl Fn(&str) -> bool,
) -> String {
    text_chunks(element, skip, block).collect()
}

pub fn text_chunks<'a>(
    element: ElementRef<'a>,
    skip: impl Fn(&str) -> bool,
    block: impl Fn(&str) -> bool,
) -> impl Iterator<Item = &'a str> {
    // `None` closes a block element; walking without recursion handles any nesting depth.
    let mut pending = vec![Some(*element)];
    std::iter::from_fn(move || {
        while let Some(node) = pending.pop() {
            let Some(node) = node else {
                return Some(" ");
            };
            if let Some(value) = node.value().as_text() {
                return Some(value.as_ref());
            } else if let Some(element) = ElementRef::wrap(node)
                && !skip(element.value().name())
            {
                let separated = block(element.value().name());
                if separated {
                    pending.push(None);
                }
                pending.extend(node.children().rev().map(Some));
                if separated {
                    return Some(" ");
                }
            }
        }
        None
    })
}

/// Whether lol_html puts every element of `source` in the namespace html5ever
/// does for scraper, which never makes `<annotation-xml>` an HTML integration
/// point as the standard says.
pub fn streamable(source: &str) -> bool {
    !contains_ascii_case_insensitive(source, b"annotation-xml")
}

/// Streams `source` through the handlers in `settings` without building a tree.
pub fn scan(source: &str, settings: Settings<'_, '_>) -> Result<(), RewritingError> {
    // Strict mode refuses tag soup whose parsing depends on the tree, like scripts in `<select>`.
    let mut rewriter = HtmlRewriter::new(settings.with_strict(false), |_: &[u8]| {});
    rewriter.write(source.as_bytes())?;
    rewriter.end()
}

/// An attribute of a scanned element as html5ever reads it: lol_html leaves
/// character references in values, so values with any are read from the
/// start tag by html5ever itself.
pub fn attribute(source: &str, element: &Element<'_, '_>, name: &str) -> Option<String> {
    let value = element.get_attribute(name)?;
    if !value.contains('&') {
        return Some(value);
    }
    let start_tag = scraper::Html::parse_fragment(&source[element.source_location().bytes()]);
    start_tag
        .root_element()
        .first_child()
        .and_then(ElementRef::wrap)
        .and_then(|element| element.value().attr(name))
        .map(str::to_owned)
}

#[derive(Default)]
struct TextCollector {
    output: String,
    chars: usize,
    pending_space: bool,
    limit: Option<usize>,
    truncated: bool,
}

impl TextCollector {
    fn separator(&mut self) {
        if self.chars > 0 {
            self.pending_space = true;
        }
    }

    fn push_str(&mut self, text: &str) -> bool {
        for ch in text.chars() {
            if ch.is_whitespace() {
                if self.chars > 0 {
                    self.pending_space = true;
                }
                continue;
            }
            if let Some(limit) = self.limit
                && self.chars + usize::from(self.pending_space) >= limit
            {
                self.output.push('…');
                self.truncated = true;
                return false;
            }
            if self.pending_space {
                self.output.push(' ');
                self.chars += 1;
                self.pending_space = false;
            }
            self.output.push(ch);
            self.chars += 1;
        }
        true
    }
}

fn decode_entities_into(text: &str, collector: &mut TextCollector) -> Option<bool> {
    if !text.contains('&') {
        return Some(collector.push_str(text));
    }
    let bytes = text.as_bytes();
    let mut cursor = 0;
    while let Some(rel) = memchr(b'&', &bytes[cursor..]) {
        let amp = cursor + rel;
        if amp > cursor && !collector.push_str(&text[cursor..amp]) {
            return Some(false);
        }
        let rest = &text[amp + 1..];
        let semi = memchr(b';', rest.as_bytes()).filter(|&pos| pos <= 10)?;
        let entity = &rest[..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{00A0}'),
            _ if entity.starts_with('#') => {
                let code = if let Some(hex) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok()
                } else {
                    entity[1..].parse::<u32>().ok()
                };
                match code {
                    Some(c)
                        if c != 0
                            && !(0x80..=0x9F).contains(&c)
                            && !(0xD800..=0xDFFF).contains(&c)
                            && c <= 0x10FFFF =>
                    {
                        char::from_u32(c)
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let ch = decoded?;
        let mut buf = [0u8; 4];
        if !collector.push_str(ch.encode_utf8(&mut buf)) {
            return Some(false);
        }
        cursor = amp + 1 + semi + 1;
    }
    Some(cursor >= text.len() || collector.push_str(&text[cursor..]))
}

pub(crate) fn skip_bang_tag(bytes: &[u8], lt: usize) -> Option<usize> {
    if bytes[lt..].starts_with(b"<!--") {
        if bytes[lt..].starts_with(b"<!-->") || bytes[lt..].starts_with(b"<!--->") {
            return None;
        }
        let end = memchr::memmem::find(&bytes[lt + 4..], b"-->")?;
        return Some(lt + 4 + end + 3);
    }
    if bytes[lt..].len() >= 9 && bytes[lt..lt + 9].eq_ignore_ascii_case(b"<!doctype") {
        let end = memchr(b'>', &bytes[lt + 9..])?;
        return Some(lt + 9 + end + 1);
    }
    None
}

pub(crate) fn find_closing_rawtext_range(
    bytes: &[u8],
    start: usize,
    tag: &[u8],
) -> Option<(usize, usize)> {
    let mut pos = start;
    while let Some(rel) = memchr(b'<', &bytes[pos..]) {
        let lt = pos + rel;
        if lt + 2 + tag.len() < bytes.len()
            && bytes[lt + 1] == b'/'
            && bytes[lt + 2..lt + 2 + tag.len()].eq_ignore_ascii_case(tag)
        {
            let after = lt + 2 + tag.len();
            if matches!(
                bytes[after],
                b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/'
            ) {
                let close = memchr(b'>', &bytes[after..])?;
                return Some((lt, after + close + 1));
            }
        }
        pos = lt + 1;
    }
    None
}

pub(crate) fn scan_tag_end(bytes: &[u8], mut pos: usize) -> Option<(usize, bool)> {
    let mut quote: Option<u8> = None;
    while pos < bytes.len() {
        let byte = bytes[pos];
        if let Some(q) = quote {
            if byte == q {
                quote = None;
            }
        } else {
            match byte {
                b'>' => return Some((pos + 1, pos > 0 && bytes[pos - 1] == b'/')),
                b'"' | b'\'' => quote = Some(byte),
                b'<' => return None,
                _ => {}
            }
        }
        pos += 1;
    }
    None
}

pub(crate) fn read_tag_name(
    bytes: &[u8],
    start: usize,
    buf: &mut [u8; 16],
) -> Option<(usize, usize)> {
    let mut len = 0;
    let mut pos = start;
    while pos < bytes.len() {
        let byte = bytes[pos];
        if byte.is_ascii_alphanumeric() || byte == b'-' {
            if len < buf.len() {
                buf[len] = byte.to_ascii_lowercase();
            }
            len += 1;
            pos += 1;
        } else {
            break;
        }
    }
    if len == 0 || len > buf.len() {
        return None;
    }
    Some((len, pos))
}

pub(crate) fn scan_attributes<'a>(
    source: &'a str,
    mut cursor: usize,
    mut on_attr: impl FnMut(&[u8], Option<&'a str>) -> Result<bool, ()>,
) -> Option<(usize, bool)> {
    let bytes = source.as_bytes();
    while cursor < bytes.len() {
        while cursor < bytes.len()
            && matches!(bytes[cursor], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/')
        {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            return None;
        }
        if bytes[cursor] == b'>' {
            return Some((cursor + 1, false));
        }
        let attr_start = cursor;
        while cursor < bytes.len()
            && !matches!(
                bytes[cursor],
                b'=' | b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0c'
            )
        {
            if bytes[cursor] == b'<' {
                return None;
            }
            cursor += 1;
        }
        let attr = &bytes[attr_start..cursor];
        while cursor < bytes.len()
            && matches!(bytes[cursor], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
        {
            cursor += 1;
        }
        let val = if cursor < bytes.len() && bytes[cursor] == b'=' {
            cursor += 1;
            while cursor < bytes.len()
                && matches!(bytes[cursor], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
            {
                cursor += 1;
            }
            if cursor >= bytes.len() {
                return None;
            }
            if bytes[cursor] == b'"' || bytes[cursor] == b'\'' {
                let q = bytes[cursor];
                cursor += 1;
                let vstart = cursor;
                let end = memchr(q, &bytes[cursor..])?;
                let slice = &source[vstart..vstart + end];
                cursor = vstart + end + 1;
                Some(slice)
            } else {
                let vstart = cursor;
                while cursor < bytes.len()
                    && !matches!(bytes[cursor], b'>' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
                {
                    cursor += 1;
                }
                Some(&source[vstart..cursor])
            }
        } else {
            None
        };
        if on_attr(attr, val).ok()? {
            return Some((cursor, true));
        }
    }
    None
}

fn block_index(name: &str) -> Option<usize> {
    Some(match name {
        "address" => 0,
        "article" => 1,
        "aside" => 2,
        "blockquote" => 3,
        "br" => 4,
        "dd" => 5,
        "div" => 6,
        "dl" => 7,
        "dt" => 8,
        "footer" => 9,
        "h1" => 10,
        "h2" => 11,
        "h3" => 12,
        "h4" => 13,
        "h5" => 14,
        "h6" => 15,
        "header" => 16,
        "hr" => 17,
        "li" => 18,
        "main" => 19,
        "ol" => 20,
        "p" => 21,
        "pre" => 22,
        "section" => 23,
        "table" => 24,
        "td" => 25,
        "th" => 26,
        "tr" => 27,
        "ul" => 28,
        _ => return None,
    })
}

/// Streams normalized visible text from HTML without building a DOM tree,
/// returning `None` when the markup uses HTML5 tree-building edge cases that
/// need the full `scraper` parser.
pub fn streamed_visible_text(
    source: &str,
    block_tags: impl Fn(&str) -> bool,
    limit: Option<usize>,
) -> Option<String> {
    if source.is_empty() {
        return Some(String::new());
    }
    if source.starts_with('\u{feff}') {
        return None;
    }
    let bytes = source.as_bytes();
    if memchr(0, bytes).is_some() {
        return None;
    }
    let mut collector = TextCollector {
        output: String::with_capacity(limit.unwrap_or_else(|| source.len().min(4096))),
        limit,
        ..Default::default()
    };
    let mut in_body = false;
    let mut seen_html = false;
    let mut seen_head = false;
    let mut seen_body = false;
    let mut in_p = false;
    let mut in_li = false;
    let mut open_blocks = [0u16; 29];
    let mut table_stack: Vec<bool> = Vec::new();
    let mut pos = 0;
    let mut name_buf = [0u8; 16];

    while pos < bytes.len() {
        let next_lt = memchr(b'<', &bytes[pos..]).map(|rel| pos + rel);
        let text_end = next_lt.unwrap_or(bytes.len());
        if text_end > pos {
            let chunk = &source[pos..text_end];
            if !chunk.trim().is_empty() {
                in_body = true;
                if table_stack.last().copied().unwrap_or(false) {
                    return None;
                }
            }
            if !decode_entities_into(chunk, &mut collector)? {
                if table_stack.is_empty() {
                    return Some(collector.output);
                }
                return None;
            }
        }
        let Some(lt) = next_lt else {
            break;
        };
        if lt + 1 >= bytes.len() {
            if !collector.push_str("<") {
                if table_stack.is_empty() {
                    return Some(collector.output);
                }
                return None;
            }
            break;
        }
        let next = bytes[lt + 1];
        if next == b'!' {
            pos = skip_bang_tag(bytes, lt)?;
            continue;
        }
        if next == b'?' {
            return None;
        }
        if next == b'/' {
            let (name_len, after_name) = read_tag_name(bytes, lt + 2, &mut name_buf)?;
            let mut close = after_name;
            while close < bytes.len() && bytes[close].is_ascii_whitespace() {
                close += 1;
            }
            if close >= bytes.len() || bytes[close] != b'>' {
                return None;
            }
            let name = std::str::from_utf8(&name_buf[..name_len]).ok()?;
            match name {
                "table" => {
                    let direct = table_stack.pop()?;
                    if !direct {
                        collector.separator();
                    }
                    if in_p {
                        in_p = false;
                        if block_tags("p") {
                            collector.separator();
                        }
                    }
                    if in_li {
                        in_li = false;
                        if block_tags("li") {
                            collector.separator();
                        }
                    }
                }
                "td" | "th" | "caption" => {
                    *table_stack.last_mut()? = true;
                    if in_p {
                        in_p = false;
                        if block_tags("p") {
                            collector.separator();
                        }
                    }
                    if in_li {
                        in_li = false;
                        if block_tags("li") {
                            collector.separator();
                        }
                    }
                }
                "tbody" | "thead" | "tfoot" | "tr" | "colgroup" => {
                    let top = table_stack.last_mut()?;
                    if !*top {
                        collector.separator();
                        *top = true;
                    }
                }
                "p" => {
                    in_p = false;
                }
                "li" => {
                    in_li = false;
                }
                "ul" | "ol" => {
                    if in_li {
                        in_li = false;
                        if block_tags("li") {
                            collector.separator();
                        }
                    }
                }
                "div" | "section" | "article" | "aside" | "header" | "footer" | "main"
                | "blockquote" | "form" | "address" | "dl" | "dd" | "dt" | "body" | "html" => {
                    if in_p {
                        in_p = false;
                        if block_tags("p") {
                            collector.separator();
                        }
                    }
                }
                "br" => return None,
                _ => {}
            }
            if block_tags(name) {
                if let Some(index) = block_index(name) {
                    if open_blocks[index] == 0 {
                        return None;
                    }
                    open_blocks[index] -= 1;
                }
                collector.separator();
            }
            pos = close + 1;
            continue;
        }
        if !next.is_ascii_alphabetic() {
            if table_stack.last().copied().unwrap_or(false) {
                return None;
            }
            in_body = true;
            if !collector.push_str("<") {
                if table_stack.is_empty() {
                    return Some(collector.output);
                }
                return None;
            }
            pos = lt + 1;
            continue;
        }
        let (name_len, after_name) = read_tag_name(bytes, lt + 1, &mut name_buf)?;
        if after_name < bytes.len()
            && !matches!(
                bytes[after_name],
                b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0c'
            )
        {
            return None;
        }
        let (tag_end, self_closing) = scan_tag_end(bytes, after_name)?;
        let name = std::str::from_utf8(&name_buf[..name_len]).ok()?;
        match name {
            "svg" | "math" | "frameset" | "select" | "textarea" | "xmp" | "iframe" | "noembed"
            | "noframes" | "noscript" | "plaintext" | "listing" | "template" => return None,
            "html" => {
                if seen_html {
                    return None;
                }
                seen_html = true;
                pos = tag_end;
                continue;
            }
            "head" => {
                if seen_head || in_body {
                    return None;
                }
                seen_head = true;
                pos = tag_end;
                continue;
            }
            "body" => {
                if seen_body {
                    return None;
                }
                seen_body = true;
                in_body = true;
                pos = tag_end;
                continue;
            }
            "script" | "style" | "title" => {
                if self_closing || (name == "title" && in_body) {
                    return None;
                }
                let (_, end) = find_closing_rawtext_range(bytes, tag_end, name.as_bytes())?;
                if name == "script" && memchr::memmem::find(&bytes[tag_end..end], b"<!--").is_some()
                {
                    return None;
                }
                pos = end;
                continue;
            }
            "meta" | "link" | "base" => {
                pos = tag_end;
                continue;
            }
            _ => {}
        }
        in_body = true;
        let direct_table = table_stack.last().copied().unwrap_or(false);
        if direct_table
            && !matches!(
                name,
                "tbody" | "thead" | "tfoot" | "tr" | "td" | "th" | "caption" | "colgroup" | "col"
            )
        {
            return None;
        }
        match name {
            "table" => {
                if in_p {
                    in_p = false;
                    if block_tags("p") {
                        collector.separator();
                    }
                }
                table_stack.push(true);
            }
            "tbody" | "thead" | "tfoot" | "tr" | "colgroup" | "col" => {
                let top = table_stack.last_mut()?;
                if name != "col" {
                    *top = true;
                }
            }
            "td" | "th" | "caption" => {
                *table_stack.last_mut()? = false;
                if in_p {
                    in_p = false;
                    if block_tags("p") {
                        collector.separator();
                    }
                }
            }
            "p" => {
                in_p = true;
            }
            "li" => {
                if in_p {
                    in_p = false;
                    if block_tags("p") {
                        collector.separator();
                    }
                }
                in_li = true;
            }
            "address" | "article" | "aside" | "blockquote" | "details" | "dialog" | "dd"
            | "div" | "dl" | "dt" | "fieldset" | "figcaption" | "figure" | "footer" | "form"
            | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "header" | "hgroup" | "hr" | "main"
            | "menu" | "nav" | "ol" | "pre" | "search" | "section" | "ul"
                if in_p =>
            {
                in_p = false;
                if block_tags("p") {
                    collector.separator();
                }
            }
            _ => {}
        }
        if block_tags(name) {
            if let Some(index) = block_index(name)
                && !matches!(name, "br" | "hr")
            {
                open_blocks[index] = open_blocks[index].saturating_add(1);
            }
            collector.separator();
        }
        pos = tag_end;
    }
    Some(collector.output)
}
