//! Link roles, redirect unwrapping, shown-host mismatch, and bare URLs in plain text.

use url::Url;

use super::types::{Link, LinkMismatch, LinkRole};

/// http(s) and mailto links; everything else (javascript:, data:, #anchors, cid:) is not a link a reader follows.
pub(crate) fn is_followable(href: &str) -> bool {
    let lower = href.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
}

pub(crate) fn build_link(href: String, text: String, button: bool, context: &str) -> Link {
    let target = unwrap_redirect(&href);
    let destination = target.as_deref().unwrap_or(&href);
    let mismatch = mismatch(&text, destination);
    let mut role = classify_link(&format!("{text} {context}"), destination);
    if role == LinkRole::Other && button {
        role = LinkRole::Button;
    }
    Link {
        href,
        text,
        role,
        button,
        target,
        mismatch,
    }
}

fn text_rule(role: LinkRole) -> &'static regex::Regex {
    match role {
        LinkRole::Unsubscribe => regex!(
            r"(?i)unsubscribe|opt[ -]?out|manage (?:your )?(?:email |subscription |notification )?(?:preferences|subscriptions)|email preferences|update (?:your )?preferences|\bde baja\b|cancelar (?:la )?suscripción|désabonner|désinscri|abmelden|abbestellen"
        ),
        LinkRole::ViewInBrowser => regex!(
            r"(?i)view (?:this )?(?:e-?mail |it |message )?(?:in|on|as a) (?:your )?(?:web ?)?(?:browser|web ?page)|view (?:it )?online|web version|online version|ver en (?:el )?navegador|version en ligne|im browser"
        ),
        LinkRole::ResetPassword => regex!(
            r"(?i)reset (?:your |my )?password|password reset|change (?:your )?password|set (?:a )?new password|forgot (?:your )?password|restablecer (?:la |tu )?contraseña|réinitialiser|passwort zurücksetzen"
        ),
        LinkRole::Confirm => regex!(
            r"(?i)\b(?:confirm|verify|validate|confirmar|verificar|confirmer)\b|activate (?:your )?account|vérifier|bestätigen"
        ),
        LinkRole::TrackPackage => regex!(
            r"(?i)track (?:your |my |this )?(?:package|order|shipment|parcel|delivery)|tracking (?:number|details|info)|\btrack\b|rastre[ao]|suivre (?:mon|votre) colis|sendung verfolgen"
        ),
        LinkRole::Invoice => regex!(
            r"(?i)invoice|receipt|view (?:your )?(?:bill|statement)|download (?:your )?(?:pdf|bill)|factura|recibo|facture|rechnung|quittung"
        ),
        LinkRole::Calendar => regex!(
            r"(?i)add to (?:my |your )?(?:google |apple |outlook )?calendar|\.ics\b|\brsvp\b"
        ),
        LinkRole::Login => regex!(
            r"(?i)\b(?:log ?in|sign ?in|login|signin)\b|iniciar sesión|se connecter|anmelden"
        ),
        LinkRole::Button | LinkRole::Other => regex!(r"$^"),
    }
}

fn href_rule(role: LinkRole) -> &'static regex::Regex {
    match role {
        LinkRole::Unsubscribe => {
            regex!(r"(?i)unsubscribe|opt-?out|/unsub\b|list-manage\.com/(?:unsubscribe|profile)")
        }
        LinkRole::ViewInBrowser => {
            regex!(r"(?i)view-?in-?browser|webversion|mailchi\.mp/|us\d+\.campaign-archive\.com")
        }
        LinkRole::ResetPassword => {
            regex!(r"(?i)reset[-_]?password|password[-_/]?reset|/password/(?:new|change|edit)")
        }
        LinkRole::Confirm => regex!(
            r"(?i)/(?:confirm|verify|verification|activate)(?:[-_/?.]|$)|[?&](?:confirm|verify)[a-z_]*="
        ),
        LinkRole::TrackPackage => regex!(
            r"(?i)ups\.com/track|fedex\.com/(?:fedextrack|apps/fedextrack|[a-z-]+/tracking)|tools\.usps\.com/go/track|dhl\.[a-z.]+/.*track|/(?:track(?:ing)?|rastreo)(?:[-_/?.]|$)|[?&]tracking(?:_?number|nums?)="
        ),
        LinkRole::Invoice => {
            regex!(r"(?i)/(?:invoices?|receipts?|billing/statements?)(?:[-_/?.]|$)")
        }
        LinkRole::Calendar => regex!(
            r"(?i)calendar\.google\.com/calendar/(?:event|render)|outlook\.(?:live|office)\.com/(?:owa|calendar)/.*(?:action|deeplink)|\.ics(?:$|\?)|/calendar/.*(?:rsvp|respond|accept|decline)|[?&](?:rsvp|response)=(?:yes|no|maybe|accept|decline|tentative)"
        ),
        LinkRole::Login => regex!(r"(?i)/(?:log-?in|sign-?in|signin|auth/login)(?:[-_/?.]|$)"),
        LinkRole::Button | LinkRole::Other => regex!(r"$^"),
    }
}

/// First matching role, most specific first. `text` is the anchor text (plus, for plain text, its line).
pub fn classify_link(text: &str, href: &str) -> LinkRole {
    const ORDER: [LinkRole; 8] = [
        LinkRole::Unsubscribe,
        LinkRole::ViewInBrowser,
        LinkRole::ResetPassword,
        LinkRole::Calendar,
        LinkRole::Confirm,
        LinkRole::TrackPackage,
        LinkRole::Invoice,
        LinkRole::Login,
    ];
    // RSVP answers ("Yes", "Decline") count only when the href is a calendar response.
    let answer = regex!(r"(?i)^\s*(?:yes|no|maybe|accept|decline|tentative)\s*$").is_match(text);
    if answer && href_rule(LinkRole::Calendar).is_match(href) {
        return LinkRole::Calendar;
    }
    if href.to_ascii_lowercase().starts_with("mailto:") {
        return if text_rule(LinkRole::Unsubscribe).is_match(text)
            || href_rule(LinkRole::Unsubscribe).is_match(href)
        {
            LinkRole::Unsubscribe
        } else {
            LinkRole::Other
        };
    }
    ORDER
        .into_iter()
        .find(|role| text_rule(*role).is_match(text))
        .or_else(|| {
            ORDER
                .into_iter()
                .find(|role| href_rule(*role).is_match(href))
        })
        .unwrap_or(LinkRole::Other)
}

/// Destination of a known redirect wrapper when it is a plain query parameter holding an absolute http(s) URL.
pub fn unwrap_redirect(href: &str) -> Option<String> {
    let url = Url::parse(href).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let path = url.path();
    let param: &[&str] = match (host.as_str(), path) {
        (h, "/url") if h == "google.com" || h.starts_with("www.google.") => &["q", "url"],
        ("l.facebook.com" | "lm.facebook.com" | "l.messenger.com", "/l.php") => &["u"],
        ("l.instagram.com", "/") => &["u"],
        (h, "/") if h.ends_with(".safelinks.protection.outlook.com") => &["url"],
        ("www.youtube.com" | "youtube.com", "/redirect") => &["q"],
        ("slack-redir.net", "/link") => &["url"],
        ("out.reddit.com", _) => &["url"],
        ("steamcommunity.com", "/linkfilter/") => &["url", "u"],
        ("www.linkedin.com", "/redir/redirect") => &["url"],
        ("t.umblr.com", "/redirect") => &["z"],
        _ => return None,
    };
    param.iter().find_map(|name| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .filter(|value| Url::parse(value).is_ok_and(|u| matches!(u.scheme(), "http" | "https")))
    })
}

fn shown_url() -> &'static regex::Regex {
    regex!(
        r"(?i)^(?:https?://)?(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,24}\.?(?::\d+)?(?:[/?#]\S*)?$"
    )
}

fn bare_host(host: &str) -> String {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host.strip_prefix("www.").map(str::to_owned).unwrap_or(host)
}

/// Visible text that is itself a URL or domain, pointing elsewhere. A subdomain of the shown host (or the
/// reverse) is the same site.
fn mismatch(text: &str, destination: &str) -> Option<LinkMismatch> {
    let text = text.trim();
    if text.contains('@') || !shown_url().is_match(text) {
        return None;
    }
    let shown = if text.contains("://") {
        Url::parse(text).ok()?
    } else {
        Url::parse(&format!("http://{text}")).ok()?
    };
    let actual = Url::parse(destination).ok()?;
    if !matches!(actual.scheme(), "http" | "https") {
        return None;
    }
    let shown_host = bare_host(shown.host_str()?);
    let actual_host = bare_host(actual.host_str()?);
    let related = shown_host == actual_host
        || actual_host.ends_with(&format!(".{shown_host}"))
        || shown_host.ends_with(&format!(".{actual_host}"));
    (!related).then_some(LinkMismatch {
        shown_host,
        actual_host,
    })
}

/// Bare and `<angle-bracketed>` URLs in plain text. The rest of the URL's line is the context for its role.
pub fn text_links(text: &str) -> Vec<Link> {
    let mut links: Vec<Link> = Vec::new();
    for line in text.lines() {
        for found in regex!(r#"(?i)\b(?:https?://|mailto:)[^\s<>"'\[\]]+"#).find_iter(line) {
            let href = found
                .as_str()
                .trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '*']);
            // A ")" that closes a "(" inside the URL stays.
            let href = if found.as_str()[href.len()..].starts_with(')') && href.contains('(') {
                &found.as_str()[..href.len() + 1]
            } else {
                href
            };
            let Ok(url) = Url::parse(href) else { continue };
            let href = url.to_string();
            if links.iter().any(|l| l.href == href) {
                continue;
            }
            let context = format!("{} {}", &line[..found.start()], &line[found.end()..]);
            links.push(build_link(href, String::new(), false, &context));
        }
    }
    links
}
