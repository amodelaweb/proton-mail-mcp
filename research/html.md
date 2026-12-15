# HTML handling: sanitize-html, turndown, html-to-text → Rust

Reference: TypeScript at commit 10ce6e2 (`sanitize-html` 2.18.2 (htmlparser2 ^12), `turndown` 7.2.5 (`@mixmark-io/domino`),
`html-to-text` 10.0.1 (htmlparser2 10.1.0) pulled in by `mailparser` 3.15.2).
Rust crates as published on crates.io at the time of writing.

## Recommendation

| Job | Crate | Version |
|---|---|---|
| Sanitize outbound mail HTML (`smtp-service`) and printable body (`mail-print`) | `ammonia` | 4.2.6 |
| HTML → Markdown (`htmlToMarkdown`) | `htmd` | 0.7.0 |
| HTML → plain text the way `mailparser` does it (`parsed.text` of HTML-only mail) | `html2text` with a custom `TextDecorator` | 0.17.4 |
| Post-pass on the print body (`exclusiveFilter`, `nestingLimit`) | `scraper` (html5ever + ego-tree) | 0.29.0 |
| URL normalisation (`new URL(h).href`, `URL.origin`) | `url` | 2.5.9 |
| Hand-rolled helpers (`stripHtmlToText`, `decodeHtmlEntities`, `exceedsHtmlDepth`, `escapeHtml`, `stripUnshippableImages`) | port verbatim with `regex` | — |

All four HTML crates share one parser: `html5ever 0.40.1` (`cargo tree -i html5ever` shows ammonia, htmd,
html2text and scraper on 0.40.1).

Rejected:
- `html2md` 0.2.17: hosted on GitLab, builds as `dylib` as well as `rlib`
  (`crate-type = ["rlib", "dylib", ...]` in its Cargo.toml), recursive walker, no heading/code-block options.
  Source: https://gitlab.com/Kanedias/html2md
- `fast_html2md` 0.0.66: default backend is `lol_html` (streaming, no tree), API is
  `rewrite_html(html, commonmark)` with no heading/code-block/custom-rule options; built for web scraping
  (spider-rs). Source: https://docs.rs/fast_html2md/0.0.66/html2md/
- `lol_html` 3.0.3 for depth counting: it does not model implicit end tags. A depth counter driven by
  `on_end_tag` counted 150 unclosed `<p>x` siblings as depth 150 and unwrapped legitimate elements after them.
  Fine for void-element rules (`img:not([src])`), wrong for `nestingLimit`. Source: https://docs.rs/lol_html/3.0.3/lol_html/

## Where HTML is handled (inventory)

| Original | What | Options |
|---|---|---|
| `src/utils/html-safety.ts:2` | `DATA_IMAGE_SRC` | `/^data:image\/(png|jpe?g|gif);base64,[a-z0-9+/=\s]+$/i` |
| `src/services/smtp-service.ts:16` | `MAX_INLINE_DATA_IMAGE_BYTES` | `512 * 1024`, decoded size estimated as `floor(base64.len * 0.75)` |
| `src/services/smtp-service.ts:18-36` | `SAFE_STYLES` | `color`,`background-color` → COLOR; 19 box/text props → LENGTH (no `url`/`expression` anywhere in value); `font-family` → FONT_FAMILY; `border*` → BORDER (no `url`/`expression`) |
| `src/services/smtp-service.ts:291-397` | `sanitizeHtmlContent` (outbound, sanitizeHtml default true) | tags: p br b i u strong em a ul ol li h1-h6 blockquote code pre table thead tbody tr th td span div img hr; attrs: `a[href]`, `img[src alt width height]`, `*[style]`; `allowedSchemes` http https mailto; `allowedSchemesByTag.img` cid data (comment at :342-349 says cid-only; the code also admits data); `allowedSchemesAppliedToAttributes` href src; `allowProtocolRelative:false`; default `nonTextTags` (script style textarea option); transform `a` (:369) keep href only if browser-normalised value starts `https?:`/`mailto:` else delete; transform `img` (:380) browser-normalise src, data: must match `DATA_IMAGE_SRC` and ≤512 KiB |
| `src/services/smtp-service.ts:61-83` | `escapeHtml`, `plainTextToHtml` | `& < > " '` → entities; `\n` → `<br>` |
| `src/services/smtp-service.ts:492` | text/plain of a raw-HTML send | `htmlToMarkdown(finalHtml)` |
| `src/utils/mail-print.ts:23-41` | `PRINT_STYLES` | 15 props with anchored value regexes (`SPACING`, `BORDER`, …) |
| `src/utils/mail-print.ts:99-137` | `sanitizeBody` (print/PDF export) | tags: p br hr div span b i u s strike sub sup small strong em a img ul ol li dl dt dd h1-h6 blockquote code pre center table caption thead tbody tfoot tr th td; attrs `a[href]`, `img[src alt width height]`, `td/th[colspan rowspan]`, `*[style dir]`; schemes http https mailto, `img` data only; `allowProtocolRelative:false`; `nonTextTags` script style textarea option title noscript iframe svg; `nestingLimit:100`; transform `*` strips `![^;]*` from style; `a` keeps href only if `https?:|mailto:` and `URL.canParse`, writes `new URL(h).href`; `img` keeps src only if it matches `DATA_IMAGE_SRC`; `exclusiveFilter` drops `img` without src |
| `src/utils/mail-print.ts:82-97` | `escapeText`, `line`, `browserUrl` | hand-rolled, port verbatim |
| `src/utils/mail-print.ts:19,190-203` | page shell | CSP meta + inline `<style>`; string template |
| `src/utils/helpers.ts:351-365` | turndown | `{ headingStyle: "atx", codeBlockStyle: "fenced" }`; `.remove(["style","script"])`; rule `image-as-marker`: `img` → `[image: alt]` or `[image]` |
| `src/utils/helpers.ts:369-426,466-496` | `htmlToMarkdown` guard rails | input cut at 300 000 chars; `exceedsHtmlDepth(html, 400)` → `stripHtmlToText`; turndown throw → `stripHtmlToText`; `redactInlineData`; cap 10 000 chars + `...` |
| `src/utils/helpers.ts:268-277` | `redactInlineData` | `/\[?data:[^\s[\]()"'<>]*\]?/gi` → `[image]` / `[data]` (expects html-to-text's `[data:...]` shape) |
| `src/utils/helpers.ts:279-330` | `stripHtmlToText` | comments, `<style>`, `<script>` blocks removed linearly; `<[^<>]*>` → space; `decodeHtmlEntities`; `previewText` collapses `\s+` |
| `src/utils/helpers.ts:332-343` | `decodeHtmlEntities` | only nbsp amp lt gt quot apos + numeric; single pass |
| `src/utils/helpers.ts:440-464` | `shortenLongLinks` | URL > 100 chars → `${origin}/…` unless `KEEP_LINK` |
| `src/tools/compose.ts:191-202` | `stripUnshippableImages` | regex: `<img>` with data:/cid: src → `[alt]` or nothing (runs on inbound HTML quoted into replies/forwards) |
| `src/tools/compose.ts:290` | `escapeHtmlForQuote` | hand-rolled |
| `mailparser` (dependency) `dist/esm/mail-parser.js:772-800` | `parsed.text` for HTML-only root parts | `htmlToText(html, { limits: { maxDepth: 1000 } })` with html-to-text defaults: wordwrap 80, links `text [href]` (mailto: stripped), images `alt [src]`, headings UPPERCASE, `<hr>` = 80 dashes, tables flattened |
| `src/utils/html-pdf.ts` | none | spawns Chromium `--print-to-pdf`; no HTML library. `std::process::Command` |
| `src/utils/thread-print.ts` | none | only hashes `parsed.html` for de-duplication (`:52`) and weighs it (`:57`) |

Not used anywhere: tracking-pixel heuristics by size/URL, link rewriting by redirect unwrapping. "Tracking-pixel
removal" is entirely the img scheme policy (outbound: cid/data only; print: data only; Markdown: src never emitted).

## Which path the model actually reads

- `getParsedMailDetail` (`src/services/simple-imap-service.ts:4506`): `redactInlineData(parsed.text) || htmlToMarkdown(parsed.html)`.
- For a single-part `text/html` message, mailparser fills `parsed.text` with **html-to-text** output, so turndown is
  never reached. Verified: a root `text/html` message parses to `text: "HI\n\nSee link [https://x.example/y]\n\nAB"`.
- For `multipart/alternative` with only an HTML part, `parsed.text` is `undefined` and turndown runs.
- `preview`/index text (`:4405`, `:4434`) prefer `parsed.text`, else `stripHtmlToText`.

Consequence for the port: two converters are needed for parity, an html-to-text emulation and a Markdown one.
The Rust `mail-parser` crate's `body_text(i)` converts HTML parts with its own `html_to_text` (tags removed,
no URLs kept), see `mail-parser-1.0.4/src/view/message.rs:597-603` and
https://docs.rs/mail-parser/1.0.4/mail_parser/decoders/html/fn.html_to_text.html. Do not use `body_text` for HTML
parts: links (unsubscribe, reset) vanish and `redactInlineData`/`shortenLongLinks` see nothing. Read the part's raw
HTML (`body_html` / `PartKind::Html`) and run it through the converter below.

## Mapping: sanitize-html → ammonia

ammonia API: https://docs.rs/ammonia/4.2.6/ammonia/struct.Builder.html

Order inside `ammonia::Builder::clean` (source https://docs.rs/ammonia/4.2.6/src/ammonia/lib.rs.html, `clean_dom`
~L1883 and `clean_child` ~L2040): (1) tag whitelist, (2) attribute whitelist **and scheme check on the raw value**
via `Url::parse`, (3) `attribute_filter` on what survived, (4) relative-URL policy, (5) `filter_style_properties`.
So the per-tag rules that sanitize-html runs in `transformTags` go into `attribute_filter`, and the global
`url_schemes` must be the union of every tag's schemes.

| Original | ammonia | Notes |
|---|---|---|
| `allowedTags` | `Builder::empty()` then `.tags(set)` | `empty()` clears only tags; every other default stays (see Traps) |
| `allowedAttributes {tag: [...]}` | `.tag_attributes(map)` | replaces the default map |
| `allowedAttributes {"*": [...]}` | `.generic_attributes(set)` | default is `lang title`; replace |
| `allowedSchemes` + `allowedSchemesByTag` | `.url_schemes(union)` + `attribute_filter` for the per-tag subset | ammonia has no per-tag schemes; outbound: union `http https mailto cid data`, filter rejects http/https/mailto/`//` on `img src`; print: `http https mailto data` |
| `allowedSchemesAppliedToAttributes` | built in: `is_url_attr` covers href, src, srcset, cite, action, … | `lib.rs` `fn is_url_attr` ~L2782 |
| `allowProtocolRelative:false` | outbound: reject `//` in `attribute_filter`; print: `.url_relative(UrlRelative::Deny)` | `//host` fails `Url::parse` with `RelativeUrlWithoutBase`, so ammonia treats it as relative. `Deny` also drops `/path` and `#frag`; matches print, which keeps only absolute http/https/mailto. Outbound keeps `PassThrough` because sanitize-html keeps relative `img src="logo.png"` today |
| `nonTextTags` | `.clean_content_tags(set)` | default is `script style`; outbound needs `script style textarea option` (sanitize-html's default list); a tag may not be in both `tags` and `clean_content_tags` (assert) |
| `transformTags.a` (both) | `attribute_filter(("a","href"))`: browser-normalise, keep if `https?:`/`mailto:`, print additionally `url::Url::parse(h)?.to_string()` | `Url::parse` follows WHATWG, so its serialisation equals `new URL(h).href`. https://docs.rs/url/2.5.9/url/struct.Url.html |
| `transformTags.img` (both) | `attribute_filter(("img","src"))`: `DATA_IMAGE_SRC` regex, size cap | returning `None` drops the attribute (not the element) |
| `transformTags["*"]` (print `!important` strip) | `attribute_filter((_, "style"))` | strip then filter in the same closure |
| `allowedStyles {"*": {prop: [regex]}}` | `attribute_filter((_, "style"))` with a hand-written declaration splitter + `regex` | `filter_style_properties` checks property names only, no value regexes, and normalises output. https://docs.rs/ammonia/4.2.6/ammonia/struct.Builder.html#method.filter_style_properties |
| `exclusiveFilter` (img without src) | post-pass on the tree (`scraper`), or `lol_html` `img:not([src])` | ammonia cannot remove an element from a filter; `Document::to_dom_node` exists only under `--cfg ammonia_unstable` (`lib.rs` ~L3484) |
| `nestingLimit: 100` | post-pass on the tree (`scraper`): unwrap elements deeper than 100 | no ammonia option |
| link `rel` | `.link_rel(None)` | default adds `rel="noopener noreferrer"` to every `<a>` |
| comments | `.strip_comments(true)` (default) | same as sanitize-html |

Outbound filter skeleton (compiled and run against the 22 probe inputs; per-tag scheme, browser URL, style
value regexes):

```rust
let mut b = ammonia::Builder::empty();
b.tags(HashSet::from(["p", "br", /* … smtp-service.ts:293-324 … */ "img", "hr"]))
    .clean_content_tags(HashSet::from(["script", "style", "textarea", "option"]))
    .tag_attributes(HashMap::from([("a", HashSet::from(["href"])), ("img", HashSet::from(["src", "alt", "width", "height"]))]))
    .tag_attribute_values(HashMap::new())
    .set_tag_attribute_values(HashMap::new())
    .generic_attributes(HashSet::from(["style"]))
    .url_schemes(HashSet::from(["http", "https", "mailto", "cid", "data"]))
    .url_relative(ammonia::UrlRelative::PassThrough)
    .link_rel(None)
    .attribute_filter(move |el, attr, val| match (el, attr) {
        ("a", "href") => {
            let h = browser_url(val);
            let l = h.to_ascii_lowercase();
            (l.starts_with("http:") || l.starts_with("https:") || l.starts_with("mailto:")).then(|| Cow::Owned(h))
        }
        ("img", "src") => {
            let s = browser_url(val);
            let l = s.to_ascii_lowercase();
            if l.starts_with("//") || l.starts_with("http:") || l.starts_with("https:") || l.starts_with("mailto:") {
                return None;
            }
            if l.starts_with("data:")
                && (!DATA_IMAGE_SRC.is_match(&s) || (s.len() - s.find(',').unwrap() - 1) * 3 / 4 > 512 * 1024)
            {
                return None;
            }
            Some(Cow::Owned(s))
        }
        (_, "style") => filter_style(val, &styles).map(Cow::Owned),
        _ => Some(Cow::Borrowed(val)),
    });
```

`browser_url` = remove `\t\n\r` anywhere, trim chars `<= U+0020` at both ends (`mail-print.ts:90-97`).
`filter_style` must split on `;` outside quotes/parentheses, lower-case the property, strip a trailing
`!important` before matching the value and re-append it on output (sanitize-html/postcss keeps `!important` on
outbound: `margin: 0 !important` → `margin:0 !important`), join kept declarations with `;` and drop the attribute
when none survive. The `(?![\s\S]*(url|expression))` lookahead in `NO_URL` is not supported by the `regex` crate
(no lookaround, https://docs.rs/regex/latest/regex/#syntax); check `url|expression` with a second regex instead.

## Mapping: turndown → htmd

htmd API: https://docs.rs/htmd/0.7.0/htmd/ , options https://docs.rs/htmd/0.7.0/htmd/options/struct.Options.html ,
source https://github.com/letmutex/htmd (README: "inspired by turndown.js", passes turndown's test cases).

| turndown (`helpers.ts:351-365`) | htmd |
|---|---|
| `headingStyle: "atx"` | `Options { heading_style: HeadingStyle::Atx, .. }` (default) |
| `codeBlockStyle: "fenced"` | `code_block_style: CodeBlockStyle::Fenced` (default), fence backticks (default) |
| default `hr` `* * *` | `hr_style: HrStyle::Asterisks` (default) |
| default bullet `*` + 3 spaces | `bullet_list_marker: Asterisk`, `ul_bullet_spacing: 3` (defaults) |
| default `br` two spaces | `br_style: BrStyle::TwoSpaces` (default) |
| default `emDelimiter: "_"` | **no option**; htmd emits `*em*`. Custom handler for `em`,`i` if byte parity matters |
| `.remove(["style","script"])` | `.skip_tags(vec!["script", "style"])` |
| `addRule("image-as-marker")` | `.add_handler(vec!["img"], \|_h, el\| Some(match el.node.attr("alt") { Some(a) if !a.is_empty() => format!("[image: {}]", &*a).into(), _ => "[image]".into() }))` |
| turndown throws on malformed input → fallback | `convert` returns `io::Result`; html5ever never fails on malformed input, keep the `Err` → `stripHtmlToText` arm |

`HtmlToMarkdown` is `Send + Sync` with stateless handlers; build once in a `LazyLock`.

## Mapping: html-to-text (via mailparser) → html2text

API: https://docs.rs/html2text/0.17.4/html2text/config/struct.Config.html ,
decorator trait https://docs.rs/html2text/0.17.4/html2text/render/trait.TextDecorator.html

```rust
html2text::config::with_decorator(HttDecorator::default())
    .link_footnotes(false)
    .raw_mode(true) // tables flattened, no box drawing
    .empty_img_mode(html2text::config::ImageRenderMode::ShowAlways)
    .string_from_read(html.as_bytes(), 80)
```

`HttDecorator`: `decorate_link_start` pushes the URL and returns `""`, `decorate_link_end` returns ` [url]`;
`decorate_image` returns `alt [src]` or `[src]`; em/strong/code empty; `unordered_item_prefix` ` * `;
`ordered_item_prefix` ` {i}. `; `header_prefix` empty; `quote_prefix` `> `. This keeps the two shapes downstream
regexes depend on: `text [url]` (`shortenLongLinks`) and `[data:...]` (`redactInlineData`).

Probe result: 10 of 22 inputs byte-identical (after trimming html2text's final `\n`). Remaining differences:
headings not upper-cased, `<hr>` not drawn, `mailto:` kept in link text, table cells joined with `\n` instead of
nothing, nested-list indent 4 vs 3, `<title>`/`<svg>` text dropped, misnested-table order (see Traps). The
decorator has no hook for heading text or `<hr>`; exact parity needs a DOM pre-pass (upper-case `h1-h6` text,
replace `<hr>` with a dash line) or acceptance of the diff.

## Traps

**Builder defaults leak.** `Builder::empty()` only empties `tags`; `tag_attributes` (a href/hreflang, img
src/alt/…), `generic_attributes` (lang, title), `url_schemes` (~30 schemes incl. ftp, tel, xmpp), `link_rel`
(`noopener noreferrer`) and `clean_content_tags` keep their defaults (`lib.rs` `impl Default for Builder` ~L380-497).
Set every one explicitly, as in the skeleton.

**Scheme check precedes the filter.** ammonia drops an attribute whose raw value parses to a non-whitelisted
scheme before `attribute_filter` sees it. `Url::parse` already strips leading/trailing C0+space and inner tab/LF/CR
(WHATWG), so `" javascript:"` and `"java\tscript:"` are rejected. It also rejects unparsable absolute URLs: outbound
`<a href="HTTPS://Exa mple.com/ü">` is kept by sanitize-html and dropped by ammonia (stricter; print already
dropped it via `URL.canParse`).

**Serialisation differs; meaning does not.** Probe (same 22 inputs through both): ammonia writes `<img>` not
`<img />`, keeps `&nbsp;` as an entity where sanitize-html writes U+00A0, inserts `<tbody>`, and normalises
misnesting. Outbound HTML is not byte-comparable to the TS output; compare semantically (tag tree + attributes)
in parity tests.

**Malformed-HTML recovery: htmlparser2 vs html5ever.** sanitize-html and html-to-text use htmlparser2 (a
tokenizer with a tag stack, not the HTML5 tree builder); turndown in Node parses with `@mixmark-io/domino`, an
HTML5 tree builder, so turndown and htmd agree on structure. Differences seen:
- `<p>unclosed <b>bold <i>both</b> after</i>`: htmlparser2 → `<b>bold <i>both</i></b> after`;
  html5ever (adoption agency) → `<b>bold <i>both</i></b><i> after</i>`.
- `<table><tr><td>x</td></tr><p>misnested</p></table>`: htmlparser2 keeps `<p>` inside the table;
  html5ever foster-parents it before the table (`<p>misnested</p><table>…`). Text order changes in
  html-to-text vs html2text.
- `<a href=a>link<a href=b>nested</a></a>`: both close the first `<a>`; html-to-text then prints URLs at the end
  in reverse (`linknested [b] [a]`), html2text inline (`link [a]nested [b]`).
- `<title>` inside a body fragment: sanitize-html (outbound) keeps its text; html5ever fragment parsing drops it
  for html2text but ammonia outbound matched sanitize-html on the probe.

**Entity decoding.** Both parsers implement HTML5 legacy entities: `&notanentity;` → `¬anentity;`, `&AMP` → `&`,
`&#0;`/`&#xD800;` → U+FFFD. Identical on the probe for sanitize, Markdown and text. htmd escapes a literal `&`
as `\&` (turndown does not): `a & b` → `a \& b`, `&amp;lt;` → `\&lt;`. Harmless for a model, breaks byte parity.
`decodeHtmlEntities` in `stripHtmlToText` deliberately knows only six named entities; port it verbatim, do not swap
in a full decoder (`&copy;` stays literal there today).

**Whitespace collapsing.** htmd and turndown both collapse runs of whitespace in flow text and keep `&nbsp;` as
U+00A0 (`a&nbsp;&nbsp;b` → `a  b`); identical on the probe. `previewText` collapses `\s+` afterwards, which in JS
includes U+00A0; Rust `char::is_whitespace` also does, but `regex` `\s` is Unicode-aware only without `(?-u)`.
Keep the default (Unicode) mode. html2text adds a trailing `\n`; trim it.

**`<br>`.** turndown/htmd: two-space hard break (`line1  \nline2`); `<br><br>` gives `  \n  \n`. Identical.
html-to-text/html2text: plain `\n`. Identical apart from html2text's trailing newline.

**Nested lists.** htmd and turndown match on nesting and `start="3"` numbering; the only difference is a loose
item: turndown writes `4.  y\n    \n    y2`, htmd `4.  y\n\n    y2` (no indent on the blank line).
html2text indents nested items by 4 where html-to-text uses 3.

**Tables.** turndown has no table rule: every cell becomes its own block (`A cell\n\nB cell`). htmd keeps that for
tables without `<th>`/`<thead>` (most mail layout tables) but turns a table with headers into a GFM pipe table
(`| H1 | H2 |`) and escapes `|` in cells. html2text draws Unicode box tables unless `raw_mode(true)` or
`no_table_borders()`.

**Deep nesting / DoS.** Measured on `<div>`×N:
- htmd overflows the 8 MiB main-thread stack at N=20 000 (fine at 5 000). Keep the `exceedsHtmlDepth(html, 400)`
  gate before htmd, and the 300 000-char cut.
- ammonia and html2text are super-linear: ammonia 0.4 s at N=20 000, 12 s at N=100 000 (1.1 MB input); html2text
  0.58 s / 21 s. sanitize-html had no such gate because htmlparser2 is linear. Outbound sanitising runs on inbound
  HTML too (`compose.ts:256-275` quotes `detail.html` into replies and forwards), so run a linear depth gate
  (port `exceedsHtmlDepth`) before ammonia and html2text, and decide the fallback (escaped plain text).
- mailparser itself refuses html-to-text above depth 1000 (`MAX_HTML_NESTING_DEPTH`), leaving `parsed.text`
  empty so turndown runs; mirror that order.

**`nestingLimit` needs true tree depth.** The scraper post-pass (walk with an explicit stack, unwrap elements at
depth > 100 by moving children before them, detach `img` without `src`) was verified: 150 unclosed `<p>` siblings
are kept, 20 000 nested `<div>` become 100, 0.42 s at that size. A token-counting pass (`lol_html`, or
`exceedsHtmlDepth` itself) over-counts implicit closes and must only be used as a gate, never to rewrite.

**`regex` crate limits.** No lookaround or backreferences. Affects `NO_URL` (`smtp-service.ts:23`); all other
patterns in the inventory port as-is. JS `\w`, `\d` are ASCII; Rust's are Unicode by default. `FONT_FAMILY`
`^[\w\s,'"-]+$` would admit non-ASCII letters; use `(?-u:\w)` or `[A-Za-z0-9_]` for parity.

**`img` relative src outbound.** sanitize-html keeps `<img src="logo.png">` on the outbound path (no scheme ⇒ no
scheme check). Parity needs `UrlRelative::PassThrough` on the outbound builder; `Deny` would be stricter.

## Blocking gaps

1. html-to-text byte parity: html2text cannot upper-case headings or draw `<hr>` from a decorator. Either accept
   the listed differences or add a DOM pre-pass.
2. ammonia has no element-removal hook and no nesting limit: `exclusiveFilter` and `nestingLimit` need a second
   parse (scraper) of ammonia's output.
3. html5ever-based crates are super-linear (ammonia, html2text) or stack-recursive (htmd) on deep nesting; a
   linear depth gate before every one of them is required, including the outbound sanitizer, where TS had none.
