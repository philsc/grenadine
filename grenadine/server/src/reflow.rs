//! Rewraps markdown at a fixed width. GitHub's squash merge hard-wraps a
//! PR's body at 72 columns for the commit message, splitting long lines
//! without joining short ones, which leaves one-word lines in paragraphs
//! and list items without their indent. A body whose lines already fit is
//! left alone.

/// The longest line GitHub's squash merge leaves whole when it makes a
/// PR's description the commit's message.
pub const COMMIT_WIDTH: usize = 72;

/// `text` with every paragraph and list item that has a line over `width`
/// chars rewrapped at `width`. Code, headings, tables, quotes, HTML and the
/// trailers at the end are kept as they are, as are paragraphs and items
/// that already fit.
pub fn reflow(text: &str, width: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let trailers = trailers_start(&lines);
    let mut out: Vec<String> = Vec::new();
    let mut fence: Option<&str> = None;
    let mut in_list = false;
    // Whether an HTML block started since the last blank line.
    let mut in_html = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(f) = fence {
            out.push(line.to_owned());
            if line.trim_start().starts_with(f) {
                fence = None;
            }
            i += 1;
            continue;
        }
        if i >= trailers {
            out.push(line.to_owned());
            i += 1;
            continue;
        }
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if trimmed.is_empty() {
            out.push(String::new());
            in_html = false;
            i += 1;
            continue;
        }
        if let Some(f) = fence_marker(trimmed) {
            fence = Some(f);
            out.push(line.to_owned());
            i += 1;
            continue;
        }
        let marker = list_marker(trimmed);
        let html = if in_html {
            trimmed.starts_with('<')
        } else {
            starts_html_block(trimmed) || is_lone_tag(trimmed)
        };
        if marker.is_none() && (html || is_verbatim(trimmed) || (indent >= 4 && !in_list)) {
            out.push(line.to_owned());
            in_list = false;
            in_html |= html;
            i += 1;
            continue;
        }
        // A paragraph or list item: this line and the ones that continue
        // it, up to a blank line or the start of another block.
        let (prefix, hang) = match marker {
            Some(m) => {
                in_list = true;
                let prefix = line[..indent + m].to_owned();
                let hang = " ".repeat(prefix.chars().count());
                (prefix, hang)
            }
            None => {
                if indent == 0 {
                    in_list = false;
                }
                let prefix = " ".repeat(indent);
                (prefix.clone(), prefix)
            }
        };
        let start = i;
        i += 1;
        while i < lines.len() && i < trailers {
            let t = lines[i].trim_start();
            if t.is_empty() || list_marker(t).is_some() || fence_marker(t).is_some() {
                break;
            }
            if is_verbatim(t) || starts_html_block(t) || (in_html && t.starts_with('<')) {
                break;
            }
            i += 1;
        }
        let unit = &lines[start..i];
        if unit.iter().all(|l| l.chars().count() <= width) {
            out.extend(unit.iter().map(|l| (*l).to_owned()));
            continue;
        }
        let mut first = true;
        for (segment, hard_break) in segments(unit, prefix.len()) {
            let lead = if first { &prefix } else { &hang };
            first = false;
            let mut wrapped = wrap(&segment, lead, &hang, width);
            if let Some(last) = wrapped.last_mut() {
                last.push_str(hard_break);
            }
            out.extend(wrapped);
        }
    }
    let mut s = out.join("\n");
    if text.ends_with('\n') {
        s.push('\n');
    }
    s
}

/// The lines of `text` over `width` chars, leaving out the clear trailers.
/// After `reflow` those are the ones it can't break, such as code and URLs,
/// and the ones it left alone since they may be trailers, such as a last
/// paragraph that starts with "Note: ".
pub fn overlong(text: &str, width: usize) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().collect();
    let trailers = trailers_start(&lines);
    // Whether the trailer that an indented line continues is a clear one.
    let mut clear = false;
    let mut out = Vec::new();
    for (i, line) in lines.into_iter().enumerate() {
        if i >= trailers && !line.starts_with([' ', '\t']) {
            clear = is_clear_trailer(line);
        }
        if !clear && line.chars().count() > width {
            out.push(line);
        }
    }
    out
}

/// Where the trailers at the end of `lines` start: the last paragraph, when
/// another paragraph comes before it, it starts with a `Token: value`
/// trailer and every other line is one too, continues one by being
/// indented without being a list item, or is git's "(cherry picked from
/// commit ...)". `lines.len()` when there are none.
fn trailers_start(lines: &[&str]) -> usize {
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(0, |e| e + 1);
    let Some(blank) = lines[..end].iter().rposition(|l| l.trim().is_empty()) else {
        return lines.len();
    };
    let last = &lines[blank + 1..end];
    let has_body = lines[..blank].iter().any(|l| !l.trim().is_empty());
    let belongs = |l: &str| {
        is_trailer(l)
            || (l.starts_with([' ', '\t']) && list_marker(l.trim_start()).is_none())
            || l.starts_with(CHERRY_PICK)
    };
    if has_body && last.first().is_some_and(|l| is_trailer(l)) && last.iter().all(|l| belongs(l)) {
        blank + 1
    } else {
        lines.len()
    }
}

/// How the line starts that `git cherry-pick -x` adds.
const CHERRY_PICK: &str = "(cherry picked from commit ";

/// Whether a line of the trailers can't be prose such as "Note: ...": its
/// token has a hyphen, as in "Reviewed-by", or it's git's cherry-pick line.
fn is_clear_trailer(line: &str) -> bool {
    line.starts_with(CHERRY_PICK)
        || (is_trailer(line) && line.split(':').next().is_some_and(|t| t.contains('-')))
}

fn is_trailer(line: &str) -> bool {
    line.split_once(": ").is_some_and(|(token, value)| {
        !token.is_empty()
            && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !value.trim().is_empty()
    })
}

/// The fence that opens a fenced code block, if `trimmed` starts one.
fn fence_marker(trimmed: &str) -> Option<&'static str> {
    if trimmed.starts_with("```") {
        Some("```")
    } else if trimmed.starts_with("~~~") {
        Some("~~~")
    } else {
        None
    }
}

/// The length of the list marker `trimmed` starts with, the space after it
/// included: 2 for "- ", 4 for "10. ".
fn list_marker(trimmed: &str) -> Option<usize> {
    if ["- ", "* ", "+ "].iter().any(|m| trimmed.starts_with(m)) {
        return Some(2);
    }
    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
    let rest = &trimmed[digits..];
    (digits > 0 && (rest.starts_with(". ") || rest.starts_with(") "))).then_some(digits + 2)
}

/// Whether a line is one of the blocks that's never rewrapped: a heading,
/// table row, quote or thematic break. HTML has checks of its own, since it
/// depends on the lines before it.
fn is_verbatim(trimmed: &str) -> bool {
    is_heading(trimmed)
        || trimmed.starts_with('|')
        || trimmed.starts_with('>')
        || (trimmed.len() >= 3 && trimmed.chars().all(|c| c == '-' || c == '*' || c == '_'))
}

/// Whether a line is a heading: one to six "#" and then a space or nothing,
/// unlike "#12".
fn is_heading(trimmed: &str) -> bool {
    let rest = trimmed.trim_start_matches('#');
    (1..=6).contains(&(trimmed.len() - rest.len()))
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
}

/// The tags that start an HTML block even in the middle of a paragraph,
/// from CommonMark's HTML block conditions 1 and 6. Others, such as
/// "<br>", don't.
#[rustfmt::skip]
const BLOCK_TAGS: &[&str] = &[
    "address", "article", "aside", "base", "basefont", "blockquote", "body",
    "caption", "center", "col", "colgroup", "dd", "details", "dialog", "dir",
    "div", "dl", "dt", "fieldset", "figcaption", "figure", "footer", "form",
    "frame", "frameset", "h1", "h2", "h3", "h4", "h5", "h6", "head", "header",
    "hr", "html", "iframe", "legend", "li", "link", "main", "menu", "menuitem",
    "nav", "noframes", "ol", "optgroup", "option", "p", "param", "pre",
    "script", "search", "section", "style", "summary", "table", "tbody", "td",
    "textarea", "tfoot", "th", "thead", "title", "tr", "track", "ul",
];

/// Whether a line starting with `text` would end the paragraph before it and
/// start an HTML block: a block tag, a comment or a declaration, but not an
/// autolink or an inline tag. The line's first word is enough to tell.
fn starts_html_block(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('<') else {
        return false;
    };
    if rest.starts_with(['!', '?']) {
        return true;
    }
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    let (tag, after) = rest.split_at(end);
    (after.is_empty() || after.starts_with([' ', '\t', '>']) || after.starts_with("/>"))
        && BLOCK_TAGS.iter().any(|t| t.eq_ignore_ascii_case(tag))
}

/// Whether a line is a single tag of any kind, such as "<br>" or
/// "<picture>". That starts an HTML block too, but only where a paragraph
/// could start, not in the middle of one (CommonMark's condition 7).
fn is_lone_tag(line: &str) -> bool {
    let Some(rest) = line.trim_end().strip_prefix('<') else {
        return false;
    };
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let after = rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '-');
    // An autolink's first word goes on with another character, e.g. ":".
    if !rest.starts_with(|c: char| c.is_ascii_alphabetic())
        || !after.starts_with([' ', '\t', '/', '>'])
    {
        return false;
    }
    // The tag ends at the first ">" outside of a quoted attribute.
    let mut quote = None;
    for (i, c) in after.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '>' => return i + 1 == after.len(),
            None => {}
        }
    }
    false
}

/// The text of a paragraph or list item, with the first line's `prefix`
/// bytes left off, split at its hard line breaks. Each piece comes with
/// the break that ends it: two spaces, a backslash, or "" for the last.
fn segments(unit: &[&str], prefix: usize) -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for (n, line) in unit.iter().enumerate() {
        let text = if n == 0 {
            &line[prefix..]
        } else {
            line.trim_start()
        };
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(text.trim_end());
        if let Some(t) = cur.strip_suffix('\\') {
            cur.truncate(t.len());
            out.push((std::mem::take(&mut cur), "\\"));
        } else if text.ends_with("  ") {
            out.push((std::mem::take(&mut cur), "  "));
        }
    }
    if !cur.is_empty() || out.is_empty() {
        out.push((cur, ""));
    }
    out
}

/// `text` wrapped at `width`, the first line after `lead` and the others
/// after `hang`. A word longer than a line gets a line of its own, except
/// after a tag that would start an HTML block if it were alone.
fn wrap(text: &str, lead: &str, hang: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = lead.to_owned();
    let mut empty = true;
    for word in words(text) {
        let len = line.chars().count() + word.chars().count() + usize::from(!empty);
        let lone_tag = lines.is_empty() && is_lone_tag(&line[lead.len()..]);
        if !empty && len > width && !lone_tag {
            lines.push(std::mem::replace(&mut line, hang.to_owned()));
            empty = true;
        }
        if !empty {
            line.push(' ');
        }
        line.push_str(&word);
        empty = false;
    }
    lines.push(line);
    lines
}

/// The words of `text`, split on spaces, except that a code span stays one
/// word: `git branch --list` isn't split across lines.
fn words(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    // The length of the backtick run that opened the code span we're in.
    let mut open = 0;
    let mut joining = false;
    for word in text.split_whitespace() {
        if joining {
            let last = out.last_mut().unwrap();
            last.push(' ');
            last.push_str(word);
        } else {
            out.push(word.to_owned());
        }
        let mut chars = word.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '`' {
                continue;
            }
            let mut run = 1;
            while chars.next_if_eq(&'`').is_some() {
                run += 1;
            }
            if open == 0 {
                open = run;
            } else if open == run {
                open = 0;
            }
        }
        joining = open != 0;
    }
    // A line that started with one of these would become a list item,
    // quote, heading and so on, so each stays with the word before it.
    let mut joined: Vec<String> = Vec::with_capacity(out.len());
    for word in out {
        match joined.last_mut() {
            Some(last) if starts_block(&word) => {
                last.push(' ');
                last.push_str(&word);
            }
            _ => joined.push(word),
        }
    }
    joined
}

/// Whether a line starting with `word` would start a block other than a
/// paragraph. This has to be exact about words that can come in long runs,
/// such as "#12,", since the words it holds for can't be split.
fn starts_block(word: &str) -> bool {
    list_marker(&format!("{word} ")).is_some()
        || is_verbatim(word)
        || starts_html_block(word)
        || fence_marker(word).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fits(text: &str) -> bool {
        text.lines().all(|l| l.chars().count() <= 72)
    }

    #[test]
    fn wraps_paragraphs_and_lists() {
        let body = "\
The page learns a session's status from an `AgentsChanged` refetch, separately from the transcript events. Right after a turn ended, a click on a wrap-up button could:

- reach the server before its run loop had cleared `running`, so `wrap_up` answered 409 \"the session is busy\", or
- be dropped.

Assisted-By: Claude
";
        assert_eq!(
            reflow(body, 72),
            "\
The page learns a session's status from an `AgentsChanged` refetch,
separately from the transcript events. Right after a turn ended, a click
on a wrap-up button could:

- reach the server before its run loop had cleared `running`, so
  `wrap_up` answered 409 \"the session is busy\", or
- be dropped.

Assisted-By: Claude
"
        );
    }

    #[test]
    fn rewraps_a_line_just_too_long() {
        let body = "\
A paragraph whose first line is just one character too long for GitHub's.
It goes on here.";
        assert_eq!(
            reflow(body, 72),
            "\
A paragraph whose first line is just one character too long for
GitHub's. It goes on here."
        );
    }

    #[test]
    fn joins_lazy_continuations_into_the_item() {
        // What GitHub's own wrapping makes of an unwrapped list item.
        let body = "\
- **Server:** `wrap_up` now accepts a wrap-up while a turn runs. The run
loop goes on with it when its turns are done, which it already did for wrap-ups.";
        assert_eq!(
            reflow(body, 72),
            "\
- **Server:** `wrap_up` now accepts a wrap-up while a turn runs. The run
  loop goes on with it when its turns are done, which it already did for
  wrap-ups."
        );
    }

    #[test]
    fn leaves_text_that_fits() {
        let body = "\
The picker now starts on General, and the session gets an empty
directory of its own. A repository can still be picked by hand.

## Testing

- `bazel test //grenadine/server/... //grenadine/testing:ui_test`, with
  `CleanupTest` checking that the picker shows General
- Not tried.

Assisted-By: Claude
";
        assert_eq!(reflow(body, 72), body);
    }

    #[test]
    fn keeps_code_tables_headings_and_trailers() {
        let long = "word ".repeat(20);
        let body = format!(
            "\
# A heading that is {long}

```
code that is {long}
```

    indented code {long}

| a table | {long} |
|---|---|

> a quote {long}

Text.

Assisted-By: Claude
Co-authored-by: Someone With A Long Name <someone.with.a.long.name@example.com>"
        );
        assert_eq!(reflow(&body, 72), body);
    }

    #[test]
    fn keeps_folded_and_cherry_pick_trailers() {
        let long = "word ".repeat(20);
        let body = format!(
            "\
Text.

Reviewed-by: Someone {long}
  who goes on {long}
(cherry picked from commit 0123456789012345678901234567890123456789 {long})
Assisted-By: Claude"
        );
        assert_eq!(reflow(&body, 72), body);
        assert!(overlong(&body, 72).is_empty());
    }

    /// A last paragraph that may be trailers isn't wrapped, but its long
    /// lines are named.
    #[test]
    fn finds_long_lines_that_only_look_like_trailers() {
        let long = "word ".repeat(20);
        let note = format!("Note: {long}");
        let more = format!("  more {long}");
        let body = format!("Text.\n\n{note}\n{more}\nReviewed-by: {long}\n  and {long}");
        assert_eq!(reflow(&body, 72), body);
        assert_eq!(overlong(&body, 72), [note.as_str(), more.as_str()]);
    }

    #[test]
    fn wraps_a_last_paragraph_with_a_nested_list() {
        let long = "word ".repeat(20);
        let body = format!("Text.\n\nFollow-ups: {long}\n  - an item {long}");
        assert!(fits(&reflow(&body, 72)));
    }

    #[test]
    fn finds_the_lines_it_cannot_break() {
        let long = "word ".repeat(20);
        let code = format!("    code {long}");
        let body = format!("{long}\n\n{code}\n\nAssisted-By: Claude {long}");
        assert_eq!(overlong(&reflow(&body, 72), 72), [code.as_str()]);
    }

    #[test]
    fn keeps_long_words_and_code_spans_whole() {
        let url = format!("https://example.com/{}", "x".repeat(70));
        let body = format!("See {url} for more. Then run `git branch --contains` on the branch.");
        let out = reflow(&body, 72);
        assert_eq!(
            out,
            format!("See\n{url}\nfor more. Then run `git branch --contains` on the branch.")
        );
        let body =
            "Some more words to push the span past the edge: `git branch --contains abc`. More.";
        assert_eq!(
            reflow(body, 72),
            "Some more words to push the span past the edge:\n`git branch --contains abc`. More."
        );
    }

    #[test]
    fn indents_numbered_items_by_their_marker() {
        let body = format!("10. {}", "word ".repeat(20).trim_end());
        let out = reflow(&body, 72);
        assert!(fits(&out));
        assert_eq!(
            out.lines().nth(1).unwrap(),
            format!("    {}", "word ".repeat(7).trim_end())
        );
    }

    #[test]
    fn keeps_hard_breaks() {
        let body = format!(
            "First line{}  \nSecond line {}",
            " word".repeat(13),
            "word ".repeat(14).trim_end()
        );
        let out = reflow(&body, 72);
        assert!(fits(&out));
        let lines: Vec<_> = out.lines().collect();
        assert_eq!(lines[1], "word  ");
        assert!(lines[2].starts_with("Second line"), "{out}");
    }

    /// A word that would make a list item, quote or heading at the start of
    /// a line never starts one.
    #[test]
    fn never_starts_a_line_with_a_block_marker() {
        for marker in [
            "-",
            "+",
            "*",
            ">",
            ">x",
            "2.",
            "3)",
            "#",
            "######",
            "|",
            "---",
            "```",
            "<div>",
            "</details>",
            "<details",
            "<!--",
        ] {
            for pad in 0..8 {
                let body = format!(
                    "{}{} {marker} tail of the sentence goes on",
                    "word ".repeat(13),
                    "x".repeat(pad)
                );
                let out = reflow(&body, 72);
                for line in out.lines().skip(1) {
                    assert!(!starts_block(line.split(' ').next().unwrap()), "{out}");
                }
                assert_eq!(reflow(&out, 72), out);
            }
        }
    }

    /// Words that only look like a block marker can start a line, so a run
    /// of them still wraps.
    #[test]
    fn wraps_runs_of_words_that_start_no_block() {
        for word in [
            "#380,",
            "#######",
            "<foo@example.com>",
            "<https://example.com>",
            "<br>",
            "<T>",
        ] {
            let run = vec![word; 20].join(" ");
            for body in [format!("Part of the stack {run}"), format!("- Item {run}")] {
                let out = reflow(&body, 72);
                assert!(fits(&out), "{out}");
                assert_eq!(out.split_whitespace().count(), body.split(' ').count());
                assert_eq!(reflow(&out, 72), out);
            }
        }
    }

    /// Lines that start with an autolink or an inline tag belong to their
    /// paragraph, so text that was wrapped before one is rewrapped whole.
    #[test]
    fn rewraps_lines_that_start_with_inline_html() {
        for word in ["<foo@example.com>", "<https://example.com>", "<br>", "<T>"] {
            let run = vec![word; 20].join(" ");
            let once = reflow(&format!("Part of the stack {run}"), 72);
            let edited = once.replacen("Part", "This is a much longer opening for part", 1);
            assert_eq!(
                reflow(&edited, 72),
                reflow(&edited.replace('\n', " "), 72),
                "{word}"
            );
        }
        let long = "word ".repeat(20);
        for start in [
            "<kbd>Enter</kbd> does this.",
            "<https://example.com>",
            "<T> is",
        ] {
            assert!(fits(&reflow(&format!("{start} {long}"), 72)), "{start}");
        }
    }

    #[test]
    fn keeps_html_blocks() {
        let long = "x".repeat(70);
        for body in [
            format!("<br>\n<img alt=\"a > b\" src=\"{long}\">"),
            format!("<img alt=\"a > b\" src=\"{long}\">"),
            format!("<picture>\n<source srcset=\"{long}\"> <img src=\"{long}\">\n</picture>"),
            format!("<div align=\"center\"> <img src=\"{long}\"> </div>"),
            format!("<!-- a comment {long} -->"),
        ] {
            assert_eq!(reflow(&body, 72), body);
        }
        let body = format!("Text {long} more\n<details open>\n<summary>S</summary>");
        assert!(reflow(&body, 72).ends_with("more\n<details open>\n<summary>S</summary>"));
    }

    /// Alone on the first line, the tag would start an HTML block, and the
    /// markdown after it would show as it is.
    #[test]
    fn never_leaves_a_tag_alone_on_the_first_line() {
        let tag = format!("<img src=\"{}\">", "x".repeat(55));
        for lead in ["", "- "] {
            let body = format!("{lead}{tag} shows **this** and more");
            let out = reflow(&body, 72);
            assert!(out.starts_with(&format!("{lead}{tag} shows\n")), "{out}");
            assert_eq!(reflow(&out, 72), out);
        }
    }

    #[test]
    fn wraps_a_paragraph_that_starts_with_an_issue() {
        let long = "word ".repeat(20);
        assert!(fits(&reflow(&format!("#12 did this. {long}"), 72)));
        assert!(fits(&reflow(&format!("Text\n#12 did this. {long}"), 72)));
        let heading = format!("## Heading {long}");
        assert_eq!(reflow(&heading, 72), heading);
    }

    #[test]
    fn is_idempotent() {
        let body = format!("{}\n\n- {}", "word ".repeat(40), "item ".repeat(40));
        let once = reflow(&body, 72);
        assert!(fits(&once));
        assert_eq!(reflow(&once, 72), once);
    }
}
