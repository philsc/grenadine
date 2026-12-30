//! Renders PR descriptions and comments as GitHub-flavored Markdown.

use std::borrow::Cow;
use std::ops::Range;

use linkify::{LinkFinder, LinkKind};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd, html};
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsCast;

use crate::highlight;

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_attr(s: &str) -> String {
    escape(s).replace('"', "&quot;")
}

/// The in-app hash for a GitHub PR or issue URL, `None` for anything else.
/// Issues only match for links grenadine generated itself; explicitly
/// written `[text](url)` links only get the attribute for PRs.
fn grenadine_hash(href: &str, issues: bool) -> Option<String> {
    let mut parts = href.strip_prefix("https://github.com/")?.split('/');
    let (owner, name, kind, number) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some()
        || (kind != "pull" && !(issues && kind == "issues"))
        || owner.is_empty()
        || name.is_empty()
        || number.is_empty()
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(format!("#/{owner}/{name}/{number}"))
}

/// An in-app hash only has `#/owner/name/number`; anything else is
/// dropped by the sanitizer.
fn valid_grenadine_hash(value: &str) -> bool {
    let mut parts = value.split('/');
    parts.next() == Some("#")
        && parts.next().is_some_and(|p| !p.is_empty())
        && parts.next().is_some_and(|p| !p.is_empty())
        && parts
            .next()
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        && parts.next().is_none()
}

/// The icon after an in-app link that opens the same page on GitHub.
/// It's empty: the `.gh-link` CSS draws the icon.
fn gh_link(href: &str) -> String {
    format!(
        "<a class=\"gh-link\" href=\"{}\" target=\"_blank\" title=\"Open on GitHub\" aria-label=\"Open on GitHub\"></a>",
        escape_attr(href)
    )
}

/// `<inner>` is HTML; the text callers put there is escaped first.
/// A link with a `hash` navigates in-app and is followed by an icon that
/// opens the same page on GitHub; other generated links are external, so
/// they open in a new tab.
fn anchor(href: &str, hash: Option<&str>, inner: &str) -> Event<'static> {
    let html = match hash {
        Some(hash) => format!(
            "<a href=\"{}\">{inner}</a>{}",
            escape_attr(hash),
            gh_link(href)
        ),
        None => format!(
            "<a href=\"{}\" target=\"_blank\">{inner}</a>",
            escape_attr(href)
        ),
    };
    Event::InlineHtml(html.into())
}

/// A session that text may refer to by its ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRef {
    /// A UUID.
    pub id: String,
    /// The session's page.
    pub hash: String,
    /// Names the session in the link's tooltip.
    pub title: String,
    /// Whether the text is in the session's own transcript, where its ID
    /// isn't linked.
    pub own: bool,
}

/// How long the short form of a session's ID is, e.g. `47f34647`.
const SHORT_ID: usize = 8;

impl SessionRef {
    fn short_id(&self) -> &str {
        self.id.get(..SHORT_ID).unwrap_or(&self.id)
    }

    /// Whether `text` may refer to the session.
    pub fn may_be_in(&self, text: &str) -> bool {
        text.contains(self.short_id())
    }
}

/// The session with the full or short ID `id`, `None` if several have it.
fn find_session<'a>(id: &str, sessions: &'a [SessionRef]) -> Option<&'a SessionRef> {
    let mut found = sessions.iter().filter(|s| s.id == id || s.short_id() == id);
    found.next().filter(|_| found.next().is_none())
}

/// `<a>` to the session `s` for its `id`, as the text wrote it; just the
/// `id` in the session's own transcript.
fn session_link(s: &SessionRef, id: &str) -> String {
    if s.own {
        return format!("<code>{}</code>", escape(id));
    }
    format!(
        "<a class=\"session-link\" href=\"{}\" title=\"{}\"><code>{}</code></a>",
        escape_attr(&s.hash),
        escape_attr(&s.title),
        escape(id)
    )
}

/// The ID of one of `sessions` at the start of `rest`, which comes after
/// `prev` and is followed by `after`. Never a part of a path, a branch name
/// or a longer token.
fn session_at<'a>(
    prev: Option<char>,
    rest: &str,
    after: &str,
    sessions: &'a [SessionRef],
) -> Option<(usize, &'a SessionRef)> {
    if prev.is_some_and(|c| c.is_alphanumeric() || "_/\\-.#@~".contains(c)) {
        return None;
    }
    let len = rest
        .bytes()
        .take_while(|b| b.is_ascii_hexdigit() || *b == b'-')
        .count();
    let mut following = rest[len..].chars().chain(after.chars());
    let next = following.next();
    // A `.` or `:` may end the sentence or the clause.
    if next.is_some_and(|c| c.is_alphanumeric() || "_/\\-@~".contains(c))
        || (next == Some('.') && following.next().is_some_and(char::is_alphanumeric))
    {
        return None;
    }
    find_session(&rest[..len], sessions).map(|s| (len, s))
}

/// Plain text as HTML, with the IDs of `sessions` linked.
pub fn text_to_html(text: &str, sessions: &[SessionRef]) -> String {
    let mut out = String::new();
    let mut prev = None;
    let mut i = 0;
    while let Some(c) = text[i..].chars().next() {
        match session_at(prev, &text[i..], "", sessions) {
            Some((len, s)) => {
                out += &session_link(s, &text[i..i + len]);
                i += len;
                prev = text[..i].chars().next_back();
            }
            None => {
                out += &escape(c.encode_utf8(&mut [0; 4]));
                i += c.len_utf8();
                prev = Some(c);
            }
        }
    }
    out
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn word_boundary(prev: Option<char>) -> bool {
    prev.is_none_or(|c| !is_word(c))
}

/// A GitHub user or organization name: alphanumerics and single hyphens.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 39
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && !name.ends_with('-')
        && !name.contains("--")
}

fn name_len(s: &str) -> usize {
    s.bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
        .count()
}

/// `@user` or `@org/team` at the start of `rest` (which starts with `@`).
fn mention_at(rest: &str) -> Option<(usize, Event<'static>)> {
    let s = &rest[1..];
    let name = &s[..name_len(s)];
    if !valid_name(name) {
        return None;
    }
    if let Some(t) = s[name.len()..].strip_prefix('/') {
        let team = &t[..name_len(t)];
        if valid_name(team) {
            let link = anchor(
                &format!("https://github.com/orgs/{name}/teams/{team}"),
                None,
                &format!("@{name}/{team}"),
            );
            return Some((1 + name.len() + 1 + team.len(), link));
        }
    }
    let link = anchor(
        &format!("https://github.com/{name}"),
        None,
        &format!("@{name}"),
    );
    Some((1 + name.len(), link))
}

fn digits_len(s: &str) -> usize {
    s.bytes().take_while(|b| b.is_ascii_digit()).count()
}

/// `owner/repo#123` at the start of `rest`.
fn repo_ref_at(rest: &str) -> Option<(usize, Event<'static>)> {
    let owner = &rest[..name_len(rest)];
    if !valid_name(owner) {
        return None;
    }
    let s = rest[owner.len()..].strip_prefix('/')?;
    let name_len = s
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_' || *b == b'.')
        .count();
    let name = &s[..name_len];
    if name.is_empty() || name.starts_with('.') || name.ends_with('.') {
        return None;
    }
    let s = s[name_len..].strip_prefix('#')?;
    let dlen = digits_len(s);
    if dlen == 0 || s[dlen..].chars().next().is_some_and(is_word) {
        return None;
    }
    let n = &s[..dlen];
    let link = anchor(
        &format!("https://github.com/{owner}/{name}/issues/{n}"),
        Some(&format!("#/{owner}/{name}/{n}")),
        &format!("{owner}/{name}#{n}"),
    );
    Some((owner.len() + 1 + name_len + 1 + dlen, link))
}

/// Whether `repo` is an `owner/name` rather than `GENERAL`.
fn is_repo(repo: &str) -> bool {
    repo.contains('/')
}

/// `#123` at the start of `rest` (which starts with `#`). Never in text
/// that belongs to no repository.
fn issue_ref_at(rest: &str, repo: &str) -> Option<(usize, Event<'static>)> {
    if !is_repo(repo) {
        return None;
    }
    let s = &rest[1..];
    let dlen = digits_len(s);
    if dlen == 0 || s[dlen..].chars().next().is_some_and(is_word) {
        return None;
    }
    let n = &s[..dlen];
    let link = anchor(
        &format!("https://github.com/{repo}/issues/{n}"),
        Some(&format!("#/{repo}/{n}")),
        &format!("#{n}"),
    );
    Some((1 + dlen, link))
}

/// A commit SHA at the start of `rest`: 7-40 lowercase hex chars with at
/// least one digit and one letter, so issue numbers and words like
/// `deadbeef` aren't linked. Never in text that belongs to no repository.
fn sha_at(rest: &str, repo: &str) -> Option<(usize, Event<'static>)> {
    if !is_repo(repo) {
        return None;
    }
    let len = rest
        .bytes()
        .take_while(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        .count();
    if !(7..=40).contains(&len) || rest[len..].chars().next().is_some_and(is_word) {
        return None;
    }
    let sha = &rest[..len];
    if !sha.bytes().any(|b| b.is_ascii_digit()) || !sha.bytes().any(|b| (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let link = anchor(
        &format!("https://github.com/{repo}/commit/{sha}"),
        None,
        &format!("<code>{}</code>", &sha[..7]),
    );
    Some((len, link))
}

/// `:shortcode:` at the start of `rest` (which starts with `:`).
fn emoji_at(rest: &str) -> Option<(usize, &'static str)> {
    let s = rest.strip_prefix(':')?;
    let len = s
        .bytes()
        .take_while(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'+' || *b == b'-'
        })
        .count();
    if len == 0 || len > 40 || !s[len..].starts_with(':') {
        return None;
    }
    Some((len + 2, emojis::get_by_shortcode(&s[..len])?.as_str()))
}

/// Emoji are substituted inside link text too, but nothing is linked.
fn emojify(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(c) = text[i..].chars().next() {
        match emoji_at(&text[i..]) {
            Some((end, emoji)) => {
                out += emoji;
                i += end;
            }
            None => {
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
    out
}

/// The text an event adds to its line: none for inline markup, which text
/// continues across, and `None` for what separates the texts around it.
fn adjoining<'a>(event: &'a Event) -> Option<&'a str> {
    match event {
        Event::Text(t) | Event::Code(t) => Some(t),
        Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. })
        | Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link) => {
            Some("")
        }
        _ => None,
    }
}

/// Splits plain text into Text events and generated links for URLs,
/// emails, mentions, issue references, commit SHAs and the IDs of
/// `sessions`. `before` and `after` are what's rendered right next to the
/// text, see `adjoining`.
fn autolink(
    text: &str,
    repo: &str,
    sessions: &[SessionRef],
    before: Option<char>,
    after: &str,
) -> Vec<Event<'static>> {
    let mut finder = LinkFinder::new();
    finder.url_must_have_scheme(false);
    let mut links = finder.links(text).peekable();
    let mut out = Vec::new();
    let mut run = String::new();
    let mut i = 0;
    while i < text.len() {
        while links.peek().is_some_and(|l| l.end() <= i) {
            links.next();
        }
        if links.peek().is_some_and(|l| l.start() == i) {
            let l = links.next().unwrap();
            if !run.is_empty() {
                out.push(Event::Text(std::mem::take(&mut run).into()));
            }
            let href = match l.kind() {
                LinkKind::Email => format!("mailto:{}", l.as_str()),
                _ if l.as_str().starts_with("www.") => format!("https://{}", l.as_str()),
                _ => l.as_str().to_owned(),
            };
            let data = grenadine_hash(&href, true);
            out.push(anchor(&href, data.as_deref(), &escape(l.as_str())));
            i = l.end();
            continue;
        }
        let c = text[i..].chars().next().unwrap();
        let prev = text[..i].chars().next_back();
        let rest = &text[i..];
        if let Some((end, emoji)) = emoji_at(rest) {
            run += emoji;
            i += end;
            continue;
        }
        // `@` can't be part of a `owner/repo#n` token, and `#` needs no
        // leading token; SHAs and repo refs both start on a word char.
        let found = if let Some((end, s)) = session_at(prev.or(before), rest, after, sessions) {
            let link = session_link(s, &rest[..end]);
            Some((end, Event::InlineHtml(link.into())))
        } else if c == '@' && word_boundary(prev) {
            mention_at(rest)
        } else if c == '#' && word_boundary(prev) {
            issue_ref_at(rest, repo)
        } else if is_word(c) {
            if repo_ref_boundary(prev) {
                repo_ref_at(rest).or_else(|| sha_at(rest, repo))
            } else {
                sha_at(rest, repo).filter(|_| word_boundary(prev))
            }
        } else {
            None
        };
        match found {
            Some((end, link)) => {
                if !run.is_empty() {
                    out.push(Event::Text(std::mem::take(&mut run).into()));
                }
                out.push(link);
                i += end;
            }
            None => {
                run.push(c);
                i += c.len_utf8();
            }
        }
    }
    if !run.is_empty() {
        out.push(Event::Text(run.into()));
    }
    out
}

/// A `owner/repo#n` token can't be glued to a preceding word, `/`, `#`,
/// `.` or `-`, so `a/b/c#1` and `x-o/r#1` aren't parsed as references.
fn repo_ref_boundary(prev: Option<char>) -> bool {
    prev.is_none_or(|c| !is_word(c) && c != '/' && c != '#' && c != '.' && c != '-')
}

/// `<pre><code>` for a fenced code block; with a known language the code
/// is highlighted like the diff is.
fn code_block_html(lang: &str, code: &str) -> String {
    let token = lang.split_whitespace().next().unwrap_or_default();
    #[cfg(not(target_arch = "wasm32"))]
    {
        match highlight::highlight_code(token, code) {
            Some(spans) => format!(
                "<pre><code class=\"language-{}\">{spans}</code></pre>",
                escape_attr(token)
            ),
            None => format!("<pre><code>{}</code></pre>", escape(code)),
        }
    }
    // In the browser highlighting runs in the worker, so a block starts
    // out escaped and its `data-hl` elements are filled in when the
    // answer comes; re-renders hit the cache instead.
    #[cfg(target_arch = "wasm32")]
    {
        let plain = || format!("<pre><code>{}</code></pre>", escape(code));
        if token.is_empty() {
            return plain();
        }
        let id = highlight::code_id(token, code);
        if let Some(h) = highlight::cached_code(token, &id) {
            return match h.first() {
                Some(spans) => format!(
                    "<pre><code class=\"language-{}\">{spans}</code></pre>",
                    escape_attr(token)
                ),
                None => plain(),
            };
        }
        let find = id.clone();
        highlight::request_code(token, &id, code, true, move |h| {
            let Some(spans) = h.first() else {
                return;
            };
            let Some(document) = web_sys::window().and_then(|w| w.document()) else {
                return;
            };
            let nodes = document.query_selector_all(&format!("code[data-hl=\"{find}\"]"));
            let Ok(nodes) = nodes else { return };
            for i in 0..nodes.length() {
                if let Some(el) = nodes
                    .item(i)
                    .and_then(|n| n.dyn_into::<web_sys::Element>().ok())
                {
                    el.set_inner_html(spans);
                }
            }
        });
        format!(
            "<pre><code class=\"language-{}\" data-hl=\"{id}\">{}</code></pre>",
            escape_attr(token),
            escape(code)
        )
    }
}

/// Markdown to sanitized HTML. `repo` is the `owner/name` the text belongs
/// to, for `#123` and commit links, or `GENERAL` for none.
pub fn to_html(markdown: &str, repo: &str) -> String {
    to_html_with_sessions(markdown, repo, &[])
}

/// Like `to_html`, with the IDs of `sessions` linked.
pub fn to_html_with_sessions(markdown: &str, repo: &str, sessions: &[SessionRef]) -> String {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
    let mut parser = Parser::new_ext(markdown, options)
        .collect::<Vec<_>>()
        .into_iter();
    let mut events: Vec<Event> = Vec::new();
    // Text inside a link or image is only emoji-expanded; link text the
    // parser produced is never autolinked.
    let mut in_link = false;
    // The current link's `<a>` tag was hand-written, so its End tag is
    // replaced too. For a PR link the GitHub URL is kept so the icon
    // after the link can point at it.
    let mut own_link: Option<(Option<String>, String)> = None;
    // The last character on the line before the current event.
    let mut last = None;
    while let Some(event) = parser.next() {
        let before = last;
        last = adjoining(&event).and_then(|t| t.chars().next_back().or(before));
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                let lang = match &kind {
                    CodeBlockKind::Fenced(lang) => lang.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                let mut code = String::new();
                for e in parser.by_ref() {
                    match e {
                        Event::Text(t) | Event::Code(t) => code.push_str(&t),
                        Event::SoftBreak | Event::HardBreak => code.push('\n'),
                        Event::End(TagEnd::CodeBlock) => break,
                        _ => {}
                    }
                }
                events.push(Event::Html(code_block_html(&lang, &code).into()));
            }
            Event::Start(Tag::Link {
                ref dest_url,
                ref title,
                ..
            }) => {
                in_link = true;
                let external = ["https://", "http://", "mailto:"]
                    .iter()
                    .any(|p| dest_url.starts_with(p));
                if !external {
                    events.push(event);
                    continue;
                }
                // External links get a hand-written tag so that they open
                // in a new tab, and PR links navigate in-app.
                let hash = grenadine_hash(dest_url, false);
                let title = if title.is_empty() {
                    String::new()
                } else {
                    format!(" title=\"{}\"", escape_attr(title))
                };
                let open = match &hash {
                    Some(hash) => format!("<a href=\"{}\"{title}>", escape_attr(hash)),
                    None => format!(
                        "<a href=\"{}\"{title} target=\"_blank\">",
                        escape_attr(dest_url)
                    ),
                };
                own_link = Some((hash, dest_url.to_string()));
                events.push(Event::InlineHtml(open.into()));
            }
            Event::Start(Tag::Image { .. }) => {
                in_link = true;
                events.push(event);
            }
            Event::End(TagEnd::Link) => {
                in_link = false;
                match own_link.take() {
                    Some((hash, url)) => {
                        let mut close = "</a>".to_owned();
                        if hash.is_some() {
                            close += &gh_link(&url);
                        }
                        events.push(Event::InlineHtml(close.into()));
                    }
                    None => events.push(event),
                }
            }
            Event::End(TagEnd::Image) => {
                in_link = false;
                events.push(event);
            }
            Event::SoftBreak => events.push(Event::HardBreak),
            Event::Text(t) if in_link => events.push(Event::Text(emojify(&t).into())),
            Event::Text(t) => {
                // Two characters tell `.txt` from the end of a sentence.
                let after: String = parser
                    .as_slice()
                    .iter()
                    .map_while(adjoining)
                    .flat_map(str::chars)
                    .take(2)
                    .collect();
                events.extend(autolink(&t, repo, sessions, before, &after));
            }
            Event::Code(t) if !in_link => match find_session(&t, sessions) {
                Some(s) => events.push(Event::InlineHtml(session_link(s, &t).into())),
                None => events.push(Event::Code(t)),
            },
            _ => events.push(event),
        }
    }
    let mut out = String::new();
    html::push_html(&mut out, events.into_iter());
    let pages: Vec<String> = sessions.iter().map(|s| s.hash.clone()).collect();
    ammonia::Builder::default()
        .add_generic_attributes(["align"])
        .add_tag_attributes("input", ["type", "checked", "disabled"])
        .add_tag_attributes("a", ["aria-label", "class", "target"])
        .add_tag_attributes("span", ["class"])
        .add_tag_attributes("code", ["class", "data-hl"])
        .add_tags(["input", "details", "summary"])
        .link_rel(Some("noopener noreferrer"))
        .attribute_filter(move |tag, attr, value| match (tag, attr) {
            ("span" | "code", "class")
                if !value.is_empty()
                    && value
                        .split(' ')
                        .all(|c| c.starts_with("sy-") || c.starts_with("language-")) =>
            {
                Some(Cow::Borrowed(value))
            }
            ("a", "class") if value == "gh-link" || value == "session-link" => {
                Some(Cow::Borrowed(value))
            }
            // In-app hashes only ever have `#/owner/name/number` or are
            // the page of one of the sessions.
            ("a", "href")
                if value.starts_with("#/")
                    && (valid_grenadine_hash(value) || pages.iter().any(|p| p == value)) =>
            {
                Some(Cow::Borrowed(value))
            }
            ("a", "target") if value == "_blank" => Some(Cow::Borrowed(value)),
            ("a", "href") if value.starts_with("#/") => None,
            // The attribute that the deferred code-block highlighting
            // looks its element up by: a `code_id` hash.
            ("code", "data-hl")
                if value.len() == 16
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) =>
            {
                Some(Cow::Borrowed(value))
            }
            ("span" | "code", "class") | ("a", "class" | "target") | ("code", "data-hl") => None,
            _ => Some(Cow::Borrowed(value)),
        })
        .clean(&out)
        .to_string()
}

/// Like `to_html_with_sessions`, with the last place where the text has
/// each of `quotes`, themselves Markdown, in a `<mark class="asked">`. A
/// quote that the text doesn't have marks nothing.
pub fn to_html_with_quotes(
    markdown: &str,
    repo: &str,
    sessions: &[SessionRef],
    quotes: &[String],
) -> String {
    let html = to_html_with_sessions(markdown, repo, sessions);
    if quotes.is_empty() {
        return html;
    }
    let text = visible(&html);
    let ranges: Vec<Range<usize>> = quotes
        .iter()
        .filter_map(|quote| {
            // A quote shows as the text does, unless it was cut in the
            // middle of some markup or lost it, which leaves its
            // characters on one side only.
            let quote = visible(&to_html_with_sessions(quote, repo, sessions));
            find_last(&text, &quote)
                .or_else(|| find_last(&without_markup(&text), &without_markup(&quote)))
        })
        .collect();
    mark_ranges(&html, &ranges)
}

/// `text` without the characters that inline markup is made of.
fn without_markup(text: &[Shown]) -> Vec<Shown> {
    text.iter()
        .filter(|s| !"*_`~\\".contains(s.char))
        .cloned()
        .collect()
}

/// A character that HTML shows, and the bytes of the HTML it's in.
#[derive(Clone)]
struct Shown {
    char: char,
    at: Range<usize>,
}

/// Splits HTML into its tags and the texts between them, with whether each
/// is a tag, and where it starts.
fn pieces(html: &str) -> Vec<(bool, usize, &str)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < html.len() {
        let rest = &html[i..];
        let tag = rest.starts_with('<');
        let len = if tag {
            // An attribute's value may have a `>`.
            let mut quoted = false;
            rest.find(|c| {
                quoted ^= c == '"';
                c == '>' && !quoted
            })
            .map_or(rest.len(), |n| n + 1)
        } else {
            rest.find('<').unwrap_or(rest.len())
        };
        out.push((tag, i, &rest[..len]));
        i += len;
    }
    out
}

/// The characters that sanitized HTML shows, without whitespace and with
/// typographic quotes and dashes as their plain ones, for `find_last`. A
/// code block is a single `\0`, which no text matches: its content is
/// replaced once it's highlighted.
fn visible(html: &str) -> Vec<Shown> {
    let mut out = Vec::new();
    let mut in_pre = false;
    for (tag, start, piece) in pieces(html) {
        if tag {
            if piece.starts_with("<pre") {
                in_pre = true;
                out.push(Shown {
                    char: '\0',
                    at: start..start,
                });
            } else if piece.starts_with("</pre") {
                in_pre = false;
            }
            continue;
        }
        if in_pre {
            continue;
        }
        let mut i = 0;
        while let Some(c) = piece[i..].chars().next() {
            let (char, len) = [
                ("&amp;", '&'),
                ("&lt;", '<'),
                ("&gt;", '>'),
                ("&quot;", '"'),
                ("&nbsp;", ' '),
            ]
            .into_iter()
            .find(|(entity, _)| piece[i..].starts_with(entity))
            .map_or((c, c.len_utf8()), |(entity, c)| (c, entity.len()));
            let char = match char {
                '\u{2018}' | '\u{2019}' => '\'',
                '\u{201c}' | '\u{201d}' => '"',
                '\u{2013}' | '\u{2014}' => '-',
                c => c,
            };
            if !char.is_whitespace() {
                out.push(Shown {
                    char,
                    at: start + i..start + i + len,
                });
            }
            i += len;
        }
    }
    out
}

/// The bytes of `text`'s HTML from the start to the end of the last place
/// that shows `quote`.
fn find_last(text: &[Shown], quote: &[Shown]) -> Option<Range<usize>> {
    if quote.is_empty() || quote.iter().any(|q| q.char == '\0') {
        return None;
    }
    text.windows(quote.len())
        .rfind(|w| w.iter().zip(quote).all(|(t, q)| t.char == q.char))
        .map(|w| w[0].at.start..w[w.len() - 1].at.end)
}

/// Wraps the texts of `html` that are in one of `ranges` in marks. Each
/// text gets its own, so that none crosses a tag.
fn mark_ranges(html: &str, ranges: &[Range<usize>]) -> String {
    let mut ranges = ranges.to_vec();
    ranges.sort_by_key(|r| r.start);
    let mut out = String::with_capacity(html.len() + 64);
    for (tag, start, piece) in pieces(html) {
        let end = start + piece.len();
        let mut done = start;
        for r in ranges.iter().filter(|_| !tag) {
            // Ranges may overlap.
            let (from, to) = (r.start.max(done), r.end.min(end));
            // Whitespace between blocks isn't text that shows.
            if from >= to || html[from..to].trim().is_empty() {
                continue;
            }
            out += &html[done..from];
            out += "<mark class=\"asked\">";
            out += &html[from..to];
            out += "</mark>";
            done = to;
        }
        out += &html[done..end];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `markdown` as HTML with `quotes` marked, the marks as `[` and `]`.
    fn quoted(markdown: &str, quotes: &[&str]) -> String {
        let quotes: Vec<String> = quotes.iter().map(|q| (*q).to_owned()).collect();
        to_html_with_quotes(markdown, "o/r", &[], &quotes)
            .replace("<mark class=\"asked\">", "[")
            .replace("</mark>", "]")
            .trim()
            .to_owned()
    }

    #[test]
    fn marks_quotes() {
        for (markdown, quotes, html) in [
            (
                "Two ways. Which one? Or none.",
                &["Which one?"][..],
                "<p>Two ways. [Which one?] Or none.</p>",
            ),
            // Several, in any order, and overlapping.
            ("A? b. C?", &["C?", "A?"], "<p>[A?] b. [C?]</p>"),
            (
                "One two three",
                &["One two", "two three"],
                "<p>[One two][ three]</p>",
            ),
            // The last place counts.
            ("Go? No. Go?", &["Go?"], "<p>Go? No. [Go?]</p>"),
            // Characters that HTML escapes, and typographic ones.
            (
                "Is a<b & c>d?",
                &["Is a<b & c>d?"],
                "<p>[Is a&lt;b &amp; c&gt;d?]</p>",
            ),
            (
                "Don\u{2019}t I \u{2014} ever?",
                &["Don't I - ever?"],
                "<p>[Don\u{2019}t I \u{2014} ever?]</p>",
            ),
            // Nothing to find.
            ("Which one?", &["Which two?", "", " "], "<p>Which one?</p>"),
        ] {
            assert_eq!(quoted(markdown, quotes), html);
        }
    }

    #[test]
    fn marks_quotes_across_markup() {
        // With the message's markup, without it, and cut inside it.
        for quote in ["Use `a_b` or **c**?", "Use a_b or c?", "Use `a_b` or **c"] {
            let h = quoted("So: Use `a_b` or **c**?", &[quote]);
            assert!(
                h.contains("[Use ]<code>[a_b]</code>[ or ]<strong>[c]"),
                "{h}"
            );
        }
        assert_eq!(
            quoted("1. Yes?\n2. No?", &["2. No?"]),
            "<ol>\n<li>Yes?</li>\n<li>[No?]</li>\n</ol>"
        );
        // Across blocks, only the texts are marked.
        assert_eq!(
            quoted("- a\n- b", &["- a\n- b"]),
            "<ul>\n<li>[a]</li>\n<li>[b]</li>\n</ul>"
        );
        let h = quoted("Merge #12\nnow?", &["Merge #12 now?"]);
        assert!(h.starts_with("<p>[Merge ]<a href=\"#/o/r/12\""), "{h}");
        assert!(h.contains(">[#12]</a>"), "{h}");
        assert!(h.ends_with("now?]</p>"), "{h}");
    }

    #[test]
    fn marks_nothing_in_code_blocks() {
        let h = quoted("Go?\n\n```\nGo?\n```", &["Go?"]);
        assert!(h.starts_with("<p>[Go?]</p>"), "{h}");
        assert_eq!(h.matches('[').count(), 1, "{h}");
        assert!(!quoted("a\n\n```\nx\n```\n\nb", &["a b"]).contains('['));
    }

    fn html(markdown: &str) -> String {
        to_html(markdown, "o/r")
    }

    const ID: &str = "47f34647-1253-44e8-85f8-f092b077192b";

    fn session(id: &str, title: &str) -> SessionRef {
        SessionRef {
            id: id.to_owned(),
            hash: format!("#/agents/{id}"),
            title: title.to_owned(),
            own: false,
        }
    }

    fn linked(markdown: &str) -> String {
        to_html_with_sessions(markdown, "o/r", &[session(ID, "Fix it")])
    }

    #[test]
    fn links_session_ids() {
        for id in ["47f34647", ID] {
            for (before, after) in [
                ("Session ", " took over"),
                ("", "."),
                ("(", "…)"),
                ("", "'s"),
                ("**", "**"),
                ("`", "`"),
                ("session:", ", "),
                ("agent/\n", "\n/file"),
                ("a/ *", "* b"),
                ("", "**.** b"),
                ("`x` ", " `x`"),
            ] {
                let h = linked(&format!("{before}{id}{after}"));
                assert!(h.contains(&format!("href=\"#/agents/{ID}\"")), "{h}");
                assert!(h.contains("class=\"session-link\""), "{h}");
                assert!(h.contains("title=\"Fix it\""), "{h}");
                assert!(h.contains(&format!("<code>{id}</code></a>")), "{h}");
                assert!(!h.contains("/commit/"), "{h}");
                assert!(!h.contains("target="), "{h}");
            }
        }
    }

    #[test]
    fn only_links_whole_session_ids() {
        for text in [
            "grenadine/agent/47f34647",
            "47f34647/file",
            "47f34647.txt",
            "47f34647-1253",
            "47f346471",
            "x47f34647",
            "#47f34647",
            "`git log 47f34647`",
            "```\n47f34647\n```",
            "https://example.com/47f34647",
            "[47f34647](https://example.com)",
            "feature~47f34647",
            "47f34647~1",
            // Across inline markup, entities and escapes.
            "`agent/`47f34647",
            "47f34647`/file`",
            "a/*47f34647*",
            "a/***47f34647***",
            "**47f34647**/file",
            "**47f34647**.txt",
            "a&#47;47f34647",
            "47f34647\\_x",
            "47f34647\\-1253",
            "47f34647\\.txt",
        ] {
            let h = linked(text);
            assert!(!h.contains("session-link"), "{text}: {h}");
        }
        assert!(html("47f34647").contains("/commit/47f34647"));
        // Two sessions share the short ID, so only the full ones link.
        let other = "47f34647-0000-44e8-85f8-f092b077192b";
        let both = [session(ID, "a"), session(other, "b")];
        assert!(!to_html_with_sessions("47f34647", "o/r", &both).contains("session-link"));
        let h = to_html_with_sessions(other, "o/r", &both);
        assert!(h.contains(&format!("#/agents/{other}")), "{h}");
    }

    #[test]
    fn own_session_id_is_not_linked() {
        let own = SessionRef {
            own: true,
            ..session(ID, "Fix it")
        };
        for text in ["see 47f34647", "see `47f34647`"] {
            let h = to_html_with_sessions(text, "o/r", std::slice::from_ref(&own));
            assert_eq!(h, "<p>see <code>47f34647</code></p>\n");
        }
    }

    #[test]
    fn session_titles_are_escaped() {
        let s = [session(ID, "\"><b>&")];
        for h in [
            to_html_with_sessions("47f34647", "o/r", &s),
            text_to_html("47f34647", &s),
        ] {
            assert!(!h.contains("<b>"), "{h}");
            assert!(h.contains("title=\"&quot;&gt;&lt;b&gt;&amp;\""), "{h}");
        }
    }

    #[test]
    fn only_known_session_pages_pass() {
        let h = linked("[x](#/agents/cleanup)");
        assert!(!h.contains("href"), "{h}");
    }

    #[test]
    fn links_session_ids_in_plain_text() {
        let s = [session(ID, "Fix it")];
        assert_eq!(
            text_to_html("é <b> **x** & #1", &s),
            "é &lt;b&gt; **x** &amp; #1"
        );
        assert_eq!(
            text_to_html("Leave it with 47f34647?", &s),
            format!(
                "Leave it with <a class=\"session-link\" href=\"#/agents/{ID}\" \
                 title=\"Fix it\"><code>47f34647</code></a>?"
            )
        );
        assert_eq!(text_to_html("agent/47f34647", &s), "agent/47f34647");
    }

    #[test]
    fn soft_breaks_become_line_breaks() {
        assert_eq!(html("a\nb"), "<p>a<br>\nb</p>\n");
    }

    #[test]
    fn links_bare_urls_and_emails() {
        let h = html("see https://example.com/c");
        assert!(h.contains(r#"href="https://example.com/c""#));
        assert!(h.contains(">https://example.com/c</a>"));
        let h = html("see www.example.com/c");
        assert!(h.contains(r#"href="https://www.example.com/c""#), "{h}");
        assert!(h.contains(">www.example.com/c</a>"));
        let h = html("mail a@b.com");
        assert!(h.contains(r#"href="mailto:a@b.com""#));
        assert!(h.contains(">a@b.com</a>"));
    }

    #[test]
    fn urls_in_code_are_not_linked() {
        assert!(!html("`https://a.b`").contains("<a "));
        assert!(!html("```\nhttps://a.b\n```").contains("<a "));
    }

    #[test]
    fn existing_links_are_not_double_linked() {
        assert_eq!(
            html("[x](https://a.b)"),
            "<p><a href=\"https://a.b\" target=\"_blank\" rel=\"noopener noreferrer\">x</a></p>\n"
        );
    }

    #[test]
    fn only_external_links_open_in_new_tabs() {
        assert!(html("[x](https://a.b)").contains(r#"target="_blank""#));
        assert!(!html("[x](#frag)").contains("target"));
        let h = html("a[^1]\n\n[^1]: b");
        assert!(h.contains(r##"href="#1""##));
        assert!(!h.contains("target"));
        let h = html(r#"<a href="https://a.b" target="_top">x</a>"#);
        assert!(h.contains("x</a>"));
        assert!(!h.contains("_top"));
    }

    #[test]
    fn links_mentions_but_not_emails() {
        let h = html("hi @user");
        assert!(h.contains(r#"href="https://github.com/user""#));
        assert!(h.contains(">@user</a>"));
        let h = html("hi @org/team");
        assert!(h.contains(r#"href="https://github.com/orgs/org/teams/team""#));
        assert!(h.contains(">@org/team</a>"));
        let h = html("mail a@b.com");
        assert!(h.contains("mailto:a@b.com"));
        assert!(!h.contains(r#"href="https://github.com/b""#));
    }

    #[test]
    fn links_issue_references() {
        let h = html("#12");
        assert!(
            h.contains(r##"<a href="#/o/r/12" rel="noopener noreferrer">#12</a>"##),
            "{h}"
        );
        assert!(
            h.contains(
                r#"<a class="gh-link" href="https://github.com/o/r/issues/12" target="_blank""#
            ),
            "{h}"
        );
        assert!(h.contains(r#"aria-label="Open on GitHub""#), "{h}");
        let h = html("x/y#34");
        assert!(
            h.contains(r##"<a href="#/x/y/34" rel="noopener noreferrer">x/y#34</a>"##),
            "{h}"
        );
        assert!(
            h.contains(
                r#"<a class="gh-link" href="https://github.com/x/y/issues/34" target="_blank""#
            ),
            "{h}"
        );
    }

    #[test]
    fn text_in_no_repository_links_only_full_references() {
        let h = to_html(
            "#12 and 1a2b3c4d5e but x/y#34",
            grenadine_core::api::GENERAL,
        );
        assert!(!h.contains("github.com/general"));
        assert!(!h.contains("<code>"));
        assert!(h.contains(r#"href="https://github.com/x/y/issues/34""#));
    }

    #[test]
    fn marks_explicit_pull_links_but_not_issue_links() {
        let h = html("[x](https://github.com/o/r/pull/5)");
        assert!(
            h.contains(r##"<a href="#/o/r/5" rel="noopener noreferrer">x</a>"##),
            "{h}"
        );
        assert!(
            h.contains(
                r#"<a class="gh-link" href="https://github.com/o/r/pull/5" target="_blank""#
            ),
            "{h}"
        );
        let h = html("[x](https://github.com/o/r/issues/5)");
        assert!(!h.contains("gh-link"));
        assert!(h.contains(r#"target="_blank""#));
    }

    #[test]
    fn links_commit_shas() {
        let h = html("see abc1234");
        assert!(h.contains(r#"href="https://github.com/o/r/commit/abc1234""#));
        assert!(h.contains("<code>abc1234</code>"));
        for plain in ["deadbeef", "1234567"] {
            assert!(!html(plain).contains("<a "), "{plain} was linked");
        }
        assert!(!html("a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c").contains("<a "));
    }

    #[test]
    fn substitutes_emoji() {
        assert!(html(":tada:").contains('🎉'));
        assert!(html(":nope_xyz:").contains(":nope_xyz:"));
        assert!(html("`:tada:`").contains(":tada:"));
        assert!(html("[:tada:](https://a.b)").contains('🎉'));
    }

    #[test]
    fn highlights_known_code_block_languages() {
        let h = html("```rust\nfn f() {}\n```");
        assert!(h.contains(r#"<code class="language-rust">"#));
        assert!(h.contains("sy-"));
    }

    #[test]
    fn unknown_code_block_languages_stay_plain() {
        let h = html("```unknownlang\nfn f() {}\n```");
        assert!(!h.contains("sy-"));
        assert!(h.contains("fn f() {}"));
    }

    #[test]
    fn strips_scripts_and_bad_classes() {
        assert!(!html("<script>alert(1)</script>").contains("script"));
        assert!(!html("<span class=\"evil\">x</span>").contains("evil"));
        let h = html("<a class=\"evil\" href=\"https://a.b\">x</a>");
        assert!(!h.contains("evil"), "{h}");
        let h = html("<a href=\"#/evil\">x</a>");
        assert!(!h.contains("#/evil"), "{h}");
        assert!(!html("[x](javascript:alert(1))").contains("javascript:"));
    }
}
