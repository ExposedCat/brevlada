use super::html::{self, HTML_NAMESPACE, Html};
use lol_html::{Settings, element, text};
use scraper::{ElementRef, Selector};
use serde_json::{Map, Value};
use std::{cell::RefCell, sync::LazyLock};

const JSON_LD: &str = "application/ld+json";

/// Every JSON-LD script that holds valid JSON, in document order.
pub fn json_ld(html: &Html<'_>) -> Vec<Value> {
    json_ld_slice(html).to_vec()
}

pub fn json_ld_slice<'h>(html: &'h Html<'_>) -> &'h [Value] {
    html.json_ld(|| {
        streamed_json_ld(html.source).unwrap_or_else(|| {
            static SCRIPTS: LazyLock<Selector> =
                LazyLock::new(|| Selector::parse("script[type='application/ld+json']").unwrap());
            html.fragment()
                .select(&SCRIPTS)
                .filter_map(|script| serde_json::from_str(&script.text().collect::<String>()).ok())
                .collect()
        })
    })
}

/// [`json_ld`] read without a tree, unless only html5ever's tree reads a script right.
fn streamed_json_ld(source: &str) -> Option<Vec<Value>> {
    if !html::contains_ascii_case_insensitive(source, b"ld+json")
        && !(html::contains_ascii_case_insensitive(source, b"<script") && source.contains('&'))
    {
        return Some(Vec::new());
    }
    if let Some(values) = fast_json_ld(source) {
        return Some(values);
    }
    if !html::streamable(source) {
        return None;
    }
    // The text read so far of the JSON-LD script being scanned.
    let script = RefCell::new(None::<String>);
    let mut values = Vec::new();
    let read_type = element!("script", |element| {
        let json_ld = html::attribute(source, element, "type")
            .is_some_and(|kind| kind.eq_ignore_ascii_case(JSON_LD));
        // html5ever reads SVG and MathML scripts as markup.
        if json_ld && element.namespace_uri() != HTML_NAMESPACE {
            return Err("foreign JSON-LD script".into());
        }
        *script.borrow_mut() = json_ld.then(String::new);
        Ok(())
    });
    let read_text = text!("script", |chunk| {
        let mut script = script.borrow_mut();
        if let Some(text) = script.as_mut() {
            text.push_str(chunk.as_str());
            if chunk.last_in_text_node() {
                // html5ever reads NUL in scripts as U+FFFD.
                if let Ok(value) = serde_json::from_str(&text.replace('\0', "\u{FFFD}")) {
                    values.push(value);
                }
                *script = None;
            }
        }
        Ok(())
    });
    html::scan(
        source,
        Settings::new()
            .append_element_content_handler(read_type)
            .append_element_content_handler(read_text),
    )
    .ok()?;
    Some(values)
}

fn fast_json_ld(source: &str) -> Option<Vec<Value>> {
    let bytes = source.as_bytes();
    let mut values = Vec::new();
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
            "script" => {
                let mut seen_type = false;
                let mut is_json_ld = false;
                let (body_start, _) = html::scan_attributes(source, cursor, |attr, val| {
                    if !seen_type && attr.eq_ignore_ascii_case(b"type") {
                        seen_type = true;
                        if let Some(value) = val {
                            if value.contains('&') {
                                return Err(());
                            }
                            is_json_ld = value.eq_ignore_ascii_case(JSON_LD);
                        }
                    }
                    Ok(false)
                })?;
                let (body_end, close_end) =
                    html::find_closing_rawtext_range(bytes, body_start, b"script")?;
                if memchr::memmem::find(&bytes[body_start..body_end], b"<!--").is_some() {
                    return None;
                }
                if is_json_ld {
                    let body = &source[body_start..body_end];
                    if memchr::memchr(0, body.as_bytes()).is_some() {
                        if let Ok(value) = serde_json::from_str(&body.replace('\0', "\u{FFFD}")) {
                            values.push(value);
                        }
                    } else if let Ok(value) = serde_json::from_str(body) {
                        values.push(value);
                    }
                }
                pos = close_end;
            }
            "style" => {
                let (tag_end, _) = html::scan_tag_end(bytes, cursor)?;
                pos = html::find_closing_rawtext_range(bytes, tag_end, b"style")?.1;
            }
            _ => {
                pos = html::scan_tag_end(bytes, cursor)?.0;
            }
        }
    }
    Some(values)
}

/// Elements that start a typed microdata item, parsing only sources that can have any.
pub fn scopes<'h>(html: &'h Html<'_>) -> impl Iterator<Item = ElementRef<'h>> {
    static SCOPES: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("[itemscope][itemtype]").unwrap());
    html::contains_ascii_case_insensitive(html.source, b"itemscope")
        .then(|| html.fragment().select(&SCOPES))
        .into_iter()
        .flatten()
}

/// JSON-LD scripts, then microdata items not inside an item with a type `nested` accepts.
pub fn items<'h>(
    html: &'h Html<'_>,
    nested: impl Fn(&str) -> bool + 'h,
) -> impl Iterator<Item = Value> + 'h {
    let outer = move |element: &ElementRef<'_>| {
        !element
            .ancestors()
            .filter_map(ElementRef::wrap)
            .any(|parent| {
                parent
                    .value()
                    .attr("itemtype")
                    .is_some_and(|types| types.split_whitespace().any(&nested))
            })
    };
    json_ld_slice(html).iter().cloned().chain(
        scopes(html)
            .filter(outer)
            .map(|element| microdata(&element)),
    )
}

pub fn microdata(element: &ElementRef<'_>) -> Value {
    let mut map = Map::new();
    if let Some(kind) = element.value().attr("itemtype") {
        map.insert(
            "@type".into(),
            Value::String(kind.rsplit('/').next().unwrap_or(kind).into()),
        );
    }
    for child in element.descendants().skip(1).filter_map(ElementRef::wrap) {
        let Some(property) = child.value().attr("itemprop") else {
            continue;
        };
        let nearest_scope = child
            .ancestors()
            .filter_map(ElementRef::wrap)
            .find(|ancestor| ancestor.value().attr("itemscope").is_some());
        if nearest_scope.is_none_or(|scope| scope.id() != element.id()) {
            continue;
        }
        let value = if child.value().attr("itemscope").is_some() {
            microdata(&child)
        } else {
            let text = ["content", "href", "src", "datetime"]
                .iter()
                .find_map(|name| child.value().attr(name))
                .map(str::to_owned)
                .unwrap_or_else(|| child.text().collect::<String>().trim().to_owned());
            Value::String(text)
        };
        if let Some(previous) = map.get_mut(property) {
            if let Value::Array(items) = previous {
                items.push(value);
            } else {
                let old = std::mem::replace(previous, Value::Null);
                *previous = Value::Array(vec![old, value]);
            }
        } else {
            map.insert(property.to_owned(), value);
        }
    }
    Value::Object(map)
}
