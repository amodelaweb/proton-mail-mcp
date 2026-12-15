//! One walk over the parsed HTML: visible text with block structure, and every visible link. Callers gate the
//! input with `exceeds_html_depth` first.

use ego_tree::NodeRef;
use ego_tree::iter::Edge;
use scraper::{Html, Node};
use url::Url;

use super::clean;
use super::links::{build_link, is_followable};
use super::types::Link;

pub struct HtmlContent {
    /// Cleaned text (history, signatures, hidden text, footers removed).
    pub text: String,
    pub links: Vec<Link>,
}

const SKIPPED: [&str; 14] = [
    "head", "script", "style", "title", "noscript", "template", "svg", "math", "iframe", "object",
    "select", "textarea", "canvas", "video",
];

const BLOCKS: [&str; 30] = [
    "address",
    "article",
    "aside",
    "blockquote",
    "center",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "header",
    "hr",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "summary",
    "table",
    "tbody",
    "tr",
    "ul",
    "thead",
];

fn hidden_style() -> &'static regex::Regex {
    regex!(
        r"(?i)display\s*:\s*none|visibility\s*:\s*hidden|mso-hide\s*:\s*all|(?:max-height|font-size|opacity|line-height|max-width)\s*:\s*0(?:\.0+)?(?:px|pt|em|rem|%)?\s*(?:!important\s*)?(?:;|$)"
    )
}

fn hidden_class() -> &'static regex::Regex {
    regex!(
        r"(?i)(?:^|\s)(?:preheader|pre-header|preview-?text|hidden|visually-hidden|sr-only)(?:\s|$)"
    )
}

fn quote_or_signature(element: &scraper::node::Element) -> bool {
    let class = element.attr("class").unwrap_or("");
    let id = element.attr("id").unwrap_or("");
    (element.name() == "blockquote" && element.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("cite")))
        || regex!(r"(?i)(?:^|\s)(?:gmail_quote|gmail_signature|yahoo_quoted|moz-signature|protonmail_quote|protonmail_signature_block)(?:\s|$)")
            .is_match(class)
        || element.attr("data-smartmail") == Some("gmail_signature")
        || id.eq_ignore_ascii_case("signature")
        || id.eq_ignore_ascii_case("Signature")
}

fn skipped(element: &scraper::node::Element) -> bool {
    SKIPPED.contains(&element.name())
        || element.attr("hidden").is_some()
        || element.attr("aria-hidden") == Some("true")
        || element
            .attr("style")
            .is_some_and(|s| hidden_style().is_match(s))
        || element
            .attr("class")
            .is_some_and(|c| hidden_class().is_match(c))
        || quote_or_signature(element)
}

#[derive(PartialEq, PartialOrd, Clone, Copy)]
enum Break {
    None,
    Space,
    Line,
    Paragraph,
}

struct TextOut {
    text: String,
    pending: Break,
}

impl TextOut {
    fn brk(&mut self, kind: Break) {
        if kind > self.pending {
            self.pending = kind;
        }
    }

    /// Writes `marker` after the pending break; the next text follows it directly.
    fn prefix(&mut self, marker: &str) {
        self.flush();
        self.text.push_str(marker);
    }

    fn flush(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with(' ') {
            match self.pending {
                Break::None => {}
                Break::Space => self.text.push(' '),
                Break::Line => self.text.push('\n'),
                Break::Paragraph => self.text.push_str("\n\n"),
            }
        }
        self.pending = Break::None;
    }

    fn push(&mut self, value: &str) {
        let mut words = value.split_whitespace().peekable();
        if words.peek().is_none() {
            if !value.is_empty() {
                self.brk(Break::Space);
            }
            return;
        }
        if value.starts_with(char::is_whitespace) {
            self.brk(Break::Space);
        }
        self.flush();
        let joined: Vec<&str> = words.collect();
        self.text.push_str(&joined.join(" "));
        if value.ends_with(char::is_whitespace) {
            self.pending = Break::Space;
        }
    }
}

/// The visible text of an HTML body, cleaned, and its links.
pub fn html_content(html: &str) -> HtmlContent {
    let document = Html::parse_document(html);
    let base = document
        .tree
        .root()
        .descendants()
        .filter_map(|n| n.value().as_element())
        .find(|e| e.name() == "base")
        .and_then(|e| e.attr("href"))
        .and_then(|h| Url::parse(h.trim()).ok());
    let mut out = TextOut {
        text: String::new(),
        pending: Break::None,
    };
    let mut links = Vec::new();
    let mut skip: Option<ego_tree::NodeId> = None;
    for edge in document.tree.root().traverse() {
        match edge {
            Edge::Open(node) => {
                if skip.is_some() {
                    continue;
                }
                match node.value() {
                    Node::Text(text) => out.push(text),
                    Node::Element(element) => {
                        if skipped(element) {
                            skip = Some(node.id());
                            continue;
                        }
                        open_element(&mut out, element);
                        if matches!(element.name(), "a" | "area")
                            && let Some(href) = element.attr("href")
                            && let Some(link) = link_of(node, element, href, base.as_ref())
                        {
                            links.push(link);
                        }
                    }
                    _ => {}
                }
            }
            Edge::Close(node) => {
                if skip == Some(node.id()) {
                    skip = None;
                    continue;
                }
                if skip.is_none()
                    && let Node::Element(element) = node.value()
                {
                    close_element(&mut out, element.name());
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    links.retain(|l: &Link| seen.insert((l.href.clone(), l.text.clone())));
    HtmlContent {
        text: clean::finish(&clean::strip_history(&out.text, false)),
        links,
    }
}

fn heading_level(name: &str) -> Option<usize> {
    match name {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

fn open_element(out: &mut TextOut, element: &scraper::node::Element) {
    let name = element.name();
    if let Some(level) = heading_level(name) {
        out.brk(Break::Paragraph);
        out.prefix(&format!("{} ", "#".repeat(level)));
    } else if name == "br" {
        out.brk(Break::Line);
    } else if name == "p" || name == "hr" || name == "table" || name == "blockquote" {
        out.brk(Break::Paragraph);
    } else if name == "li" {
        out.brk(Break::Line);
        out.prefix("- ");
    } else if BLOCKS.contains(&name) {
        out.brk(Break::Line);
    } else if name == "td" || name == "th" {
        out.brk(Break::Space);
    }
}

fn close_element(out: &mut TextOut, name: &str) {
    if heading_level(name).is_some() || name == "p" || name == "table" || name == "blockquote" {
        out.brk(Break::Paragraph);
    } else if BLOCKS.contains(&name) {
        out.brk(Break::Line);
    } else if name == "td" || name == "th" {
        out.brk(Break::Space);
    }
}

/// Visible text of a subtree (img alt counts), hidden parts left out, whitespace collapsed.
fn visible_text(node: NodeRef<'_, Node>) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut skip: Option<ego_tree::NodeId> = None;
    for edge in node.traverse() {
        match edge {
            Edge::Open(n) if skip.is_none() => match n.value() {
                Node::Text(t) => parts.push(t.to_string()),
                Node::Element(e) if n.id() != node.id() && skipped(e) => skip = Some(n.id()),
                Node::Element(e) if e.name() == "img" => {
                    if let Some(alt) = e.attr("alt") {
                        parts.push(format!(" {alt} "));
                    }
                }
                Node::Element(e) if e.name() == "br" => parts.push(" ".into()),
                _ => {}
            },
            Edge::Close(n) if skip == Some(n.id()) => skip = None,
            _ => {}
        }
    }
    parts
        .concat()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn button_class() -> &'static regex::Regex {
    regex!(r"(?i)(?:^|[\s_-])(?:btn|button|cta)(?:$|[\s_-])")
}

fn has_background(style: &str) -> bool {
    regex!(r"(?i)background(?:-color)?\s*:\s*([^;]+)")
        .captures(style)
        .is_some_and(|c| {
            let v = c[1].trim().to_ascii_lowercase();
            !(v.starts_with("transparent")
                || v.starts_with("none")
                || v.starts_with("#fff")
                || v.starts_with("white"))
        })
}

fn is_button(node: NodeRef<'_, Node>, element: &scraper::node::Element) -> bool {
    if element.attr("role") == Some("button")
        || element
            .attr("class")
            .is_some_and(|c| button_class().is_match(c))
    {
        return true;
    }
    let style = element.attr("style").unwrap_or("");
    if has_background(style)
        && regex!(r"(?i)padding|display\s*:\s*(?:inline-)?block").is_match(style)
    {
        return true;
    }
    // Bulletproof buttons: the link alone in a coloured table cell.
    let Some(cell) = node.ancestors().find(|a| {
        a.value()
            .as_element()
            .is_some_and(|e| e.name() == "td" || e.name() == "th")
    }) else {
        return false;
    };
    let Some(cell_element) = cell.value().as_element() else {
        return false;
    };
    let coloured = cell_element.attr("bgcolor").is_some_and(|b| {
        let b = b.trim().to_ascii_lowercase();
        !(b.is_empty() || b.starts_with("#fff") || b == "white" || b == "transparent")
    }) || cell_element.attr("style").is_some_and(has_background)
        || cell_element
            .attr("class")
            .is_some_and(|c| button_class().is_match(c));
    let alone = cell
        .descendants()
        .filter(|d| d.value().as_element().is_some_and(|e| e.name() == "a"))
        .count()
        == 1;
    coloured && alone && visible_text(cell) == visible_text(node)
}

fn link_of(
    node: NodeRef<'_, Node>,
    element: &scraper::node::Element,
    href: &str,
    base: Option<&Url>,
) -> Option<Link> {
    let href = href.trim();
    if href.starts_with('#') {
        return None;
    }
    let resolved = match base {
        Some(base) => base.join(href).ok()?.to_string(),
        // Relative without a base: nothing to resolve against.
        None => Url::parse(href).ok()?.to_string(),
    };
    if !is_followable(&resolved) {
        return None;
    }
    let text = visible_text(node);
    let text = if text.is_empty() {
        element
            .attr("title")
            .or(element.attr("aria-label"))
            .unwrap_or("")
            .trim()
            .to_owned()
    } else {
        text
    };
    Some(build_link(resolved, text, is_button(node, element), ""))
}
