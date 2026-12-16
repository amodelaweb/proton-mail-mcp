//! A received message's HTML as the mail app shows it (docs/mcp-apps.md): the sender's layout, colours and embedded
//! images are kept, but nothing in it may run, submit, load from the network or navigate. Remote images stay blank
//! until the reader asks for them (the server then fetches them and passes them in `loaded`); links become numbered
//! references the app opens only after showing the real address.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::helpers::{exceeds_html_depth, strip_html_to_text};
use crate::mail_print::{browser_url, escape_text, limit_nesting};

/// The policy of the document the app puts in its nested `<iframe sandbox srcdoc>`: images only as `data:` URLs, no
/// script, frame, form target, font or connection anywhere.
pub const VIEW_CSP: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline'; form-action 'none'; base-uri 'none'; frame-src 'none'; object-src 'none'";

/// Largest HTML part (not counting embedded images) shown as HTML; a larger one is shown as its text.
pub const MAX_VIEW_HTML_BYTES: usize = 2 * 1024 * 1024;
/// Embedded and fetched images of one message together (base64 characters).
pub const MAX_VIEW_IMAGE_CHARS: usize = 8 * 1024 * 1024;
/// One image (base64 characters).
pub const MAX_IMAGE_CHARS: usize = 3 * 1024 * 1024;
/// A transparent 1x1 GIF: where a remote or oversized image was, keeping the space its width and height reserve.
pub const BLANK_IMAGE: &str =
    "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";

const NESTING_GATE: usize = 1000;

/// What the viewer shows of one message body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewBody {
    /// A whole HTML document for the viewer's sandboxed frame, carrying its own CSP.
    pub document: String,
    /// Link targets; reference `n` in the document is `links[n - 1]`.
    pub links: Vec<String>,
    /// Remote image addresses left blank, in document order, without repeats.
    pub remote_images: Vec<String>,
    /// Embedded images left blank because the size budget ran out.
    pub dropped_images: usize,
}

/// An embedded raster image the viewer may show.
fn is_view_image(src: &str) -> bool {
    regex!(r"(?i)^data:image/(png|jpe?g|gif|webp|bmp);base64,[a-z0-9+/=\s]+$").is_match(src)
}

// The sender's styling is kept except what could reach outside the frame or the network: no url()/image-set()/
// expression(), no escapes or at-rules, no positioning (an overlay could dress up the viewer's own controls).
fn view_style(property: &str, value: &str) -> bool {
    const PROPERTIES: &[&str] = &[
        "color",
        "background-color",
        "background",
        "font",
        "font-family",
        "font-size",
        "font-weight",
        "font-style",
        "font-variant",
        "line-height",
        "letter-spacing",
        "word-spacing",
        "text-align",
        "text-decoration",
        "text-transform",
        "text-indent",
        "vertical-align",
        "white-space",
        "word-break",
        "overflow-wrap",
        "word-wrap",
        "direction",
        "width",
        "min-width",
        "max-width",
        "height",
        "min-height",
        "max-height",
        "padding",
        "padding-top",
        "padding-right",
        "padding-bottom",
        "padding-left",
        "margin",
        "margin-top",
        "margin-right",
        "margin-bottom",
        "margin-left",
        "border",
        "border-top",
        "border-right",
        "border-bottom",
        "border-left",
        "border-color",
        "border-style",
        "border-width",
        "border-radius",
        "border-collapse",
        "border-spacing",
        "display",
        "table-layout",
        "list-style-type",
        "opacity",
        "overflow",
    ];
    if !PROPERTIES.contains(&property) {
        return false;
    }
    if regex!(r"(?i)url|image|expression|javascript|behavior|binding|var\(|attr\(|[\\@<>{}]")
        .is_match(value)
    {
        return false;
    }
    // "background" may only be a colour: anything else could carry an image.
    if property == "background" {
        return regex!(r"(?i)^(#[0-9a-f]{3,8}|rgba?\([0-9\s,.%]+\)|[a-z]+)$").is_match(value);
    }
    regex!(r#"^[A-Za-z0-9#%.,()\s'"_+/!-]+$"#).is_match(value)
}

fn filter_style(style: &str) -> Option<String> {
    let mut kept = Vec::new();
    let (mut start, mut depth, mut quote) = (0, 0i32, None::<char>);
    let mut declarations = Vec::new();
    for (index, ch) in style.char_indices() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(ch),
            (None, '(') => depth += 1,
            (None, ')') => depth -= 1,
            (None, ';') if depth <= 0 => {
                declarations.push(&style[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    declarations.push(&style[start..]);
    for declaration in declarations {
        let Some((property, value)) = declaration.split_once(':') else {
            continue;
        };
        let (property, value) = (property.trim().to_lowercase(), value.trim());
        if view_style(&property, value) {
            kept.push(format!("{property}:{value}"));
        }
    }
    (!kept.is_empty()).then(|| kept.join(";"))
}

#[derive(Default)]
struct Images {
    remote: Vec<String>,
    budget_used: usize,
    dropped: usize,
}

fn sanitizer(
    loaded: Arc<HashMap<String, String>>,
    images: Arc<Mutex<Images>>,
) -> ammonia::Builder<'static> {
    let mut builder = ammonia::Builder::empty();
    let attributes = |names: &[&'static str]| names.iter().copied().collect::<HashSet<_>>();
    let cell = attributes(&[
        "colspan", "rowspan", "width", "height", "align", "valign", "bgcolor",
    ]);
    builder
        .tags(HashSet::from([
            "p",
            "br",
            "hr",
            "div",
            "span",
            "b",
            "i",
            "u",
            "s",
            "strike",
            "sub",
            "sup",
            "small",
            "big",
            "strong",
            "em",
            "font",
            "center",
            "a",
            "img",
            "ul",
            "ol",
            "li",
            "dl",
            "dt",
            "dd",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "blockquote",
            "code",
            "pre",
            "tt",
            "kbd",
            "abbr",
            "cite",
            "q",
            "mark",
            "del",
            "ins",
            "table",
            "caption",
            "colgroup",
            "col",
            "thead",
            "tbody",
            "tfoot",
            "tr",
            "th",
            "td",
            "article",
            "section",
            "header",
            "footer",
            "main",
            "nav",
            "aside",
            "figure",
            "figcaption",
            "address",
            "wbr",
        ]))
        .clean_content_tags(HashSet::from([
            "script", "style", "textarea", "option", "select", "title", "noscript", "iframe",
            "object", "embed", "svg", "math", "template", "head",
        ]))
        .tag_attributes(HashMap::from([
            ("a", attributes(&["href"])),
            (
                "img",
                attributes(&["src", "alt", "width", "height", "align"]),
            ),
            ("font", attributes(&["color", "size", "face"])),
            (
                "table",
                attributes(&[
                    "width",
                    "height",
                    "align",
                    "bgcolor",
                    "border",
                    "cellpadding",
                    "cellspacing",
                ]),
            ),
            ("tr", attributes(&["align", "valign", "bgcolor", "height"])),
            ("td", cell.clone()),
            ("th", cell),
            ("col", attributes(&["width", "span"])),
            ("colgroup", attributes(&["width", "span"])),
            ("ol", attributes(&["start", "type"])),
            ("ul", attributes(&["type"])),
            ("div", attributes(&["align"])),
            ("p", attributes(&["align"])),
        ]))
        .tag_attribute_values(HashMap::new())
        .set_tag_attribute_values(HashMap::new())
        .generic_attributes(HashSet::from(["style", "dir", "lang", "title"]))
        .url_schemes(HashSet::from(["http", "https", "mailto", "data"]))
        // The only URL attributes kept (a href, img src) are filtered below; "//host" images must reach that filter.
        .url_relative(ammonia::UrlRelative::PassThrough)
        .link_rel(None)
        .attribute_filter(
            move |element, attribute, value| match (element, attribute) {
                ("a", "href") => {
                    let href = browser_url(value);
                    if !regex!(r"(?i)^(https?|mailto):").is_match(&href) {
                        return None;
                    }
                    url::Url::parse(&href)
                        .ok()
                        .map(|url| Cow::Owned(url.to_string()))
                }
                ("img", "src") => {
                    let src = browser_url(value);
                    let mut images = images
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let remote = if regex!(r"(?i)^https?:").is_match(&src) {
                        url::Url::parse(&src).ok().map(|url| url.to_string())
                    } else if src.starts_with("//") {
                        url::Url::parse(&format!("https:{src}"))
                            .ok()
                            .map(|url| url.to_string())
                    } else {
                        None
                    };
                    let embedded = match &remote {
                        Some(address) => match loaded.get(address) {
                            Some(data) => data.clone(),
                            None => {
                                if !images.remote.contains(address) {
                                    images.remote.push(address.clone());
                                }
                                return Some(Cow::Borrowed(BLANK_IMAGE));
                            }
                        },
                        // An unresolved cid: or any other scheme shows nothing.
                        None if is_view_image(&src) => src,
                        None => return None,
                    };
                    if !is_view_image(&embedded)
                        || embedded.len() > MAX_IMAGE_CHARS
                        || images.budget_used + embedded.len() > MAX_VIEW_IMAGE_CHARS
                    {
                        images.dropped += 1;
                        return Some(Cow::Borrowed(BLANK_IMAGE));
                    }
                    images.budget_used += embedded.len();
                    Some(Cow::Owned(embedded))
                }
                (_, "style") => filter_style(value).map(Cow::Owned),
                (_, "bgcolor" | "color") => regex!(r"(?i)^(#[0-9a-f]{3,8}|[a-z]+)$")
                    .is_match(value.trim())
                    .then(|| Cow::Owned(value.trim().to_owned())),
                (
                    _,
                    "width" | "height" | "border" | "cellpadding" | "cellspacing" | "size" | "span"
                    | "start",
                ) => regex!(r"^[0-9]{1,5}%?$")
                    .is_match(value.trim())
                    .then(|| Cow::Owned(value.trim().to_owned())),
                _ => Some(Cow::Borrowed(value)),
            },
        );
    builder
}

// html5ever writes attribute values with only these escaped.
fn unescape_attribute(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&nbsp;", "\u{a0}")
        .replace("&amp;", "&")
}

// Over ammonia's output (anchors never nest; every attribute is double-quoted): each link loses its address, which
// goes to `links`, and its text is followed by its reference number.
fn number_links(html: &str, links: &mut Vec<String>) -> String {
    regex!(r#"(?s)<a((?:\s[a-z-]+="[^"]*")*)>(.*?)</a>"#)
        .replace_all(html, |caps: &regex::Captures<'_>| {
            let attributes = regex!(r#"\s([a-z-]+)="([^"]*)""#);
            let mut href = None;
            let mut kept = String::new();
            for attribute in attributes.captures_iter(&caps[1]) {
                match &attribute[1] {
                    "href" => href = Some(attribute[2].to_owned()),
                    "title" => {}
                    _ => kept.push_str(&attribute[0]),
                }
            }
            let Some(href) = href else {
                return caps[0].to_owned();
            };
            let target = unescape_attribute(&href);
            let number = match links.iter().position(|link| *link == target) {
                Some(index) => index + 1,
                None => {
                    links.push(target);
                    links.len()
                }
            };
            format!(
                "<a href=\"#link-{number}\" title=\"{href}\"{kept}>{}<sup class=\"link-ref\">[{number}]</sup></a>",
                &caps[2]
            )
        })
        .into_owned()
}

const DOCUMENT_STYLE: &str = "html{color-scheme:light}body{margin:0;padding:16px;background:#fff;color:#1f2328;font:15px/1.5 -apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;overflow-wrap:anywhere}img{max-width:100%;height:auto}table{max-width:100%}pre{white-space:pre-wrap}a{color:#0b57d0}.link-ref{font-size:10px;color:#57606a;margin-left:1px;text-decoration:none}.plain{white-space:pre-wrap;font:inherit;margin:0}";

fn document(body: &str) -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"{VIEW_CSP}\"><meta name=\"referrer\" content=\"no-referrer\"><style>{DOCUMENT_STYLE}</style></head><body>{body}</body></html>"
    )
}

/// The viewer's document for a message: its HTML part when it has one (sanitized as above), else its text.
/// `loaded` maps remote image addresses (as listed in `remote_images`) to `data:` URLs fetched for the reader.
pub fn render_view(
    html: Option<&str>,
    text: Option<&str>,
    loaded: &HashMap<String, String>,
) -> ViewBody {
    let plain = |text: &str| ViewBody {
        document: document(&format!("<pre class=\"plain\">{}</pre>", escape_text(text))),
        ..ViewBody::default()
    };
    let Some(html) = html.filter(|html| !html.trim().is_empty()) else {
        return plain(text.unwrap_or_default());
    };
    // Embedded images (cid: parts arrive as data: URLs) have their own budget below; the gate is on the markup.
    let embedded: usize = regex!(r"(?i)data:[a-z0-9/+.-]+;base64,[a-z0-9+/=]+")
        .find_iter(html)
        .map(|found| found.len())
        .sum();
    if html.len() - embedded > MAX_VIEW_HTML_BYTES || exceeds_html_depth(html, NESTING_GATE) {
        // shortcut: an oversized or hostile body is shown as its text; a streaming sanitizer could keep its layout.
        let fallback = text
            .map(str::to_owned)
            .or_else(|| strip_html_to_text(Some(html)))
            .unwrap_or_default();
        return plain(&fallback);
    }
    let images = Arc::new(Mutex::new(Images::default()));
    let cleaned = sanitizer(Arc::new(loaded.clone()), Arc::clone(&images))
        .clean(html)
        .to_string();
    let mut links = Vec::new();
    let body = number_links(&limit_nesting(&cleaned), &mut links);
    let images = std::mem::take(
        &mut *images
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    );
    ViewBody {
        document: document(&body),
        links,
        remote_images: images.remote,
        dropped_images: images.dropped,
    }
}

/// Longest text the comment view shows, in characters.
pub const MAX_VIEW_TEXT_CHARS: usize = 200_000;

/// The message's text as the app's comment view shows it: the sender's plain part, else the HTML's text. Excerpts
/// (`get_email_excerpt`) count characters (Unicode scalar values) in exactly this string.
pub fn view_text(html: Option<&str>, text: Option<&str>) -> String {
    let text = text
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| strip_html_to_text(html))
        .unwrap_or_default();
    text.chars().take(MAX_VIEW_TEXT_CHARS).collect()
}

/// FNV-1a (32 bits) of the UTF-8 bytes, as 8 hex digits: the app sends it with a character range so a range that no
/// longer matches what the reader selected is refused. Not a security measure; the range alone names the text.
pub fn excerpt_checksum(text: &str) -> String {
    let hash = text.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    format!("{hash:08x}")
}

/// Characters `start..end` of `text`, when that range exists.
pub fn excerpt(text: &str, start: usize, end: usize) -> Option<String> {
    (start < end && end <= text.chars().count())
        .then(|| text.chars().skip(start).take(end - start).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(html: &str) -> ViewBody {
        render_view(Some(html), None, &HashMap::new())
    }

    fn body(view: &ViewBody) -> &str {
        let start = view.document.find("<body>").unwrap() + 6;
        &view.document[start..view.document.len() - "</body></html>".len()]
    }

    #[test]
    fn scripts_handlers_forms_and_frames_are_removed() {
        let v = view(
            r#"<p onclick="steal()">Hi<script>alert(1)</script></p><form action="https://evil.test"><input name="pw"><button>Go</button></form><iframe src="https://evil.test"></iframe><object data="x.swf"></object><svg onload="x()"><a href="javascript:alert(1)">svg</a></svg><a href="javascript:alert(1)">js</a><img src="x" onerror="alert(1)"><style>body{background:url(https://evil.test/p)}</style><meta http-equiv="refresh" content="0;url=https://evil.test"><base href="https://evil.test/">"#,
        );
        let b = body(&v).to_lowercase();
        for banned in [
            "<script",
            "onclick",
            "onerror",
            "onload",
            "<form",
            "<input",
            "<button",
            "<iframe",
            "<object",
            "<svg",
            "javascript:",
            "<style",
            "<meta",
            "<base",
            "evil.test",
            "alert",
        ] {
            assert!(!b.contains(banned), "{banned} survived in {b}");
        }
        assert!(b.contains("<p>hi</p>"));
        assert!(b.contains(">js</a>") || b.contains("js"));
        assert!(v.links.is_empty());
    }

    #[test]
    fn styles_that_load_or_escape_the_frame_are_dropped_and_the_rest_kept() {
        let v = view(
            r#"<div style="color:#333;background:url(https://t.test/a.png);background-color:#fafafa;position:fixed;top:0;font-family:'Inter',sans-serif;width:600px;behavior:url(x.htc);background-image:image-set('a.png' 1x)">x</div><td style="padding:\75 rl(x)">y</td>"#,
        );
        let b = body(&v);
        assert!(b.contains("color:#333"), "{b}");
        assert!(b.contains("background-color:#fafafa"));
        assert!(b.contains("font-family:'Inter',sans-serif"));
        assert!(b.contains("width:600px"));
        for banned in ["url", "position", "top:0", "behavior", "image-set", "\\75"] {
            assert!(!b.contains(banned), "{banned} survived in {b}");
        }
    }

    #[test]
    fn remote_images_become_blank_placeholders_until_loaded() {
        let html = r#"<img src="https://track.test/p.gif?u=1" width="1" height="1"><img src=" //cdn.test/logo.png" alt="Logo"><img src="https://track.test/p.gif?u=1">"#;
        let v = view(html);
        assert_eq!(
            v.remote_images,
            vec!["https://track.test/p.gif?u=1", "https://cdn.test/logo.png"]
        );
        let b = body(&v);
        assert!(!b.contains("track.test") && !b.contains("cdn.test"), "{b}");
        assert_eq!(b.matches(BLANK_IMAGE).count(), 3);
        assert!(b.contains(r#"alt="Logo""#));

        let png = "data:image/png;base64,iVBORw0KGgo=".to_owned();
        let loaded = HashMap::from([("https://cdn.test/logo.png".to_owned(), png.clone())]);
        let v = render_view(Some(html), None, &loaded);
        assert_eq!(v.remote_images, vec!["https://track.test/p.gif?u=1"]);
        assert!(body(&v).contains(&png));
    }

    #[test]
    fn embedded_images_are_kept_within_the_budget_and_others_dropped() {
        let small = "data:image/png;base64,iVBORw0KGgo=";
        let huge = format!("data:image/png;base64,{}", "A".repeat(MAX_IMAGE_CHARS));
        let v = view(&format!(
            r#"<img src="{small}"><img src="{huge}"><img src="data:image/svg+xml;base64,PHN2Zz4="><img src="cid:unresolved"><img src="file:///etc/passwd">"#
        ));
        let b = body(&v);
        assert!(b.contains(small), "{b}");
        assert!(
            !b.contains("svg+xml") && !b.contains("cid:") && !b.contains("file:"),
            "{b}"
        );
        assert_eq!(v.dropped_images, 1);
        assert!(v.remote_images.is_empty());
    }

    #[test]
    fn links_become_numbered_references_with_the_real_address() {
        let v = view(
            r#"<a href="https://good.test/a?x=1&amp;y=2">Pay</a> <a href=" https://good.test/a?x=1&y=2 ">again</a> <a href="mailto:bob@example.com">Bob</a> <a href="/relative">rel</a>"#,
        );
        assert_eq!(
            v.links,
            vec!["https://good.test/a?x=1&y=2", "mailto:bob@example.com"]
        );
        let b = body(&v);
        assert!(b.contains(r##"<a href="#link-1" title="https://good.test/a?x=1&amp;y=2">Pay<sup class="link-ref">[1]</sup></a>"##), "{b}");
        assert!(b.contains(r##"<a href="#link-1""##));
        assert!(b.contains(r##"<a href="#link-2" title="mailto:bob@example.com">Bob"##));
        assert!(!b.contains("/relative"));
        assert!(!b.contains("href=\"https"));
    }

    #[test]
    fn the_document_carries_its_own_policy_and_text_mail_is_escaped() {
        let v = render_view(None, Some("<b>not html</b> & more"), &HashMap::new());
        assert!(v.document.contains(VIEW_CSP));
        assert!(
            v.document
                .contains("&lt;b&gt;not html&lt;/b&gt; &amp; more")
        );
        assert!(VIEW_CSP.contains("default-src 'none'") && !VIEW_CSP.contains("script-src"));
    }

    #[test]
    fn oversized_or_deeply_nested_html_falls_back_to_text() {
        let deep = format!("{}x{}", "<div>".repeat(5000), "</div>".repeat(5000));
        let v = render_view(Some(&deep), Some("plain words"), &HashMap::new());
        assert!(v.document.contains("plain words") && !v.document.contains("<div>"));
        let big = format!("<p>{}</p>", "a".repeat(MAX_VIEW_HTML_BYTES));
        let v = render_view(Some(&big), None, &HashMap::new());
        assert!(v.document.contains("<pre class=\"plain\">"));
    }

    #[test]
    fn excerpts_count_characters_and_checksums_match_the_apps() {
        let text = view_text(Some("<p>Caf\u{e9} \u{1F600} <b>ok</b></p>"), None);
        assert_eq!(text, "Caf\u{e9} \u{1F600} ok");
        assert_eq!(excerpt(&text, 5, 6).as_deref(), Some("\u{1F600}"));
        assert_eq!(excerpt(&text, 5, 99), None);
        assert_eq!(excerpt(&text, 3, 3), None);
        // The same FNV-1a the app computes over the UTF-8 bytes (mail.html, checksum()).
        assert_eq!(excerpt_checksum(""), "811c9dc5");
        assert_eq!(excerpt_checksum("a"), "e40c292c");
        assert_eq!(view_text(Some("<p>x</p>"), Some("plain")), "plain");
    }

    #[test]
    fn table_layout_attributes_are_kept_but_not_urls() {
        let v = view(
            r##"<table width="600" bgcolor="#ffffff" cellpadding="0" background="https://t.test/bg.png"><tr><td align="center" valign="top" width="50%" bgcolor="red;x:url(y)">x</td></tr></table><font color="#f00" face="Arial">red</font>"##,
        );
        let b = body(&v);
        assert!(
            b.contains(r#"width="600""#) && b.contains(r##"bgcolor="#ffffff""##),
            "{b}"
        );
        assert!(b.contains(r#"align="center""#) && b.contains(r#"width="50%""#));
        assert!(!b.contains("background=") && !b.contains("url(") && !b.contains("bgcolor=\"red"));
        assert!(b.contains(r##"<font color="#f00" face="Arial">red</font>"##));
    }
}
