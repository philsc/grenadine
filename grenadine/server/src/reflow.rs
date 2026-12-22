//! Rewraps markdown at a fixed width. GitHub's squash merge hard-wraps a
//! PR's body at 72 columns for the commit message, splitting long lines
//! without joining short ones, which leaves one-word lines in paragraphs
//! and list items without their indent. A body whose lines already fit is
//! left alone.

/// The longest line GitHub's squash merge leaves whole when it makes a
/// PR's description the commit's message.
pub const COMMIT_WIDTH: usize = 72;

/// `text` with every paragraph and list item that has a line over `width`
/// chars rewrapped at `width`. Code, headings, tables, quotes, HTML, link
/// definitions and trailers are kept as they are, as are paragraphs and
/// items that already fit.
pub fn reflow(text: &str, width: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let trailers = trailers_start(&lines);
    let mut out: Vec<String> = Vec::new();
    // The block whose lines are all kept, up to the one that ends it.
    let mut code: Option<CodeBlock> = None;
    // The columns where the text of the open list items starts, outermost
    // first.
    let mut items: Vec<usize> = Vec::new();
    // Whether the last line belongs to a paragraph or list item.
    let mut in_paragraph = false;
    // Whether an HTML block started since the last blank line.
    let mut in_html = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(c) = code {
            out.push(line.to_owned());
            if c.ends_at(line) {
                code = None;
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
        if trimmed.is_empty() {
            out.push(String::new());
            in_paragraph = false;
            in_html = false;
            i += 1;
            continue;
        }
        let blanks = line.len() - trimmed.len();
        let indent = columns(&line[..blanks]);
        items.retain(|text| *text <= indent);
        // Indented code, which can't follow a paragraph's line directly.
        if !in_paragraph && indent >= items.last().unwrap_or(&0) + 4 {
            out.push(line.to_owned());
            i += 1;
            continue;
        }
        let marker = list_marker(trimmed);
        let text = trimmed[marker.unwrap_or(0)..].trim_start();
        if let Some(m) = marker {
            let pad = trimmed.len() - m - text.len();
            // With more spaces than that, the item starts with code.
            items.push(indent + m + if pad < 4 { pad } else { 0 });
        }
        let html = if in_html && marker.is_none() {
            text.starts_with('<')
        } else {
            starts_html_block(text) || is_lone_tag(text)
        };
        code = match fence_marker(text) {
            Some((c, len)) => Some(CodeBlock::Fence(c, len)),
            None if html && leaves_raw_tag_open(text) => Some(CodeBlock::RawTag),
            None => None,
        };
        if code.is_none() && !html && !ends_table(text) && is_delimiter_row(lines.get(i + 1)) {
            // A table: this line has its header, and its rows may start with
            // any text.
            let start = i;
            i += 2;
            while i < lines.len() && !lines[i].trim().is_empty() {
                if ends_table(lines[i].trim_start()) {
                    break;
                }
                i += 1;
            }
            out.extend(lines[start..i].iter().map(|l| (*l).to_owned()));
            in_paragraph = false;
            continue;
        }
        if is_stray_trailer(line) {
            // Joined with the lines around it, it wouldn't be one anymore.
            out.push(line.to_owned());
            i += 1;
            while i < lines.len() && continues_trailer(lines[i]) {
                out.push(lines[i].to_owned());
                i += 1;
            }
            in_paragraph = true;
            continue;
        }
        if code.is_some()
            || (in_paragraph && is_heading_underline(trimmed))
            || is_link_definition(text)
            || (marker.is_none() && (html || is_verbatim(trimmed)))
        {
            out.push(line.to_owned());
            in_paragraph = false;
            in_html |= html;
            i += 1;
            continue;
        }
        // A paragraph or list item: this line and the ones that continue
        // it, up to a blank line or the start of another block.
        in_paragraph = true;
        let hang = " ".repeat(indent + marker.unwrap_or(0));
        let prefix = match footnote_marker(text) {
            // The note's text has to start on the marker's line.
            Some(f) => line[..line.len() - text.len() + f].to_owned(),
            None => line[..blanks + marker.unwrap_or(0)].to_owned(),
        };
        let start = i;
        i += 1;
        while i < lines.len() && i < trailers {
            let t = lines[i].trim_start();
            if t.is_empty() || list_marker(t).is_some() || fence_marker(t).is_some() {
                break;
            }
            if is_verbatim(t)
                || is_heading_underline(t)
                || starts_html_block(t)
                || (in_html && t.starts_with('<'))
            {
                break;
            }
            // A link definition can't really interrupt a paragraph, but the
            // lines before it may be the end of another one.
            if is_link_definition(t)
                || footnote_marker(t).is_some()
                || is_delimiter_row(lines.get(i + 1))
                || is_stray_trailer(lines[i])
            {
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

/// An agent's `text` as a PR's description: without blank lines around it,
/// and wrapped for GitHub's squash merge. Only whole lines go from the
/// top: the first line's indent makes it code.
pub fn wrap_description(text: &str) -> String {
    let text = text.trim_end();
    let start = text
        .split_inclusive('\n')
        .take_while(|l| l.trim().is_empty())
        .map(str::len)
        .sum();
    reflow(&text[start..], COMMIT_WIDTH)
}

/// Tells an agent which lines of a wrapped description are still too long,
/// if any. `of` says which description, to follow "These lines".
pub fn overlong_hint(of: &str, description: &str) -> Option<String> {
    let long = overlong(description, COMMIT_WIDTH);
    (!long.is_empty()).then(|| {
        format!(
            "These lines{of} are over {COMMIT_WIDTH} columns and can't be wrapped automatically, \
             so GitHub's squash merge may break them. Shorten them if you can:\n{}",
            long.join("\n")
        )
    })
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
        if i >= trailers {
            if !line.starts_with([' ', '\t']) {
                clear = is_clear_trailer(line);
            }
        } else if !continues_trailer(line) {
            clear = is_stray_trailer(line);
        }
        if !clear && line.chars().count() > width {
            out.push(line);
        }
    }
    out
}

/// Where the trailers at the end of `lines` start: the last paragraph, when
/// it starts with a `Token: value` trailer and every other line is one too,
/// continues one by being indented without being a list item, or is git's
/// "(cherry picked from commit ...)". The only paragraph needs a clear
/// trailer too, since it's more likely prose such as "Note: ...".
/// `lines.len()` when there are none.
fn trailers_start(lines: &[&str]) -> usize {
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(0, |e| e + 1);
    let start = lines[..end]
        .iter()
        .rposition(|l| l.trim().is_empty())
        .map_or(0, |blank| blank + 1);
    let last = &lines[start..end];
    let has_body = lines[..start].iter().any(|l| !l.trim().is_empty());
    let belongs = |l: &str| is_trailer(l) || continues_trailer(l) || l.starts_with(CHERRY_PICK);
    if last.first().is_some_and(|l| is_trailer(l))
        && last.iter().all(|l| belongs(l))
        && (has_body || last.iter().any(|l| is_clear_trailer(l)))
    {
        start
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

/// Whether a line is a trailer even outside of the ones at the end, e.g.
/// next to "Fixes #12". A hyphen in the token isn't enough there, since
/// prose can start with "Follow-ups: ": the token has to end in "-by", or
/// the value has to be a single word.
fn is_stray_trailer(line: &str) -> bool {
    line.starts_with(CHERRY_PICK)
        || (is_clear_trailer(line)
            && line.split_once(": ").is_some_and(|(token, value)| {
                token.to_ascii_lowercase().ends_with("-by") || value.split_whitespace().count() == 1
            }))
}

/// Whether a line below a trailer goes on with its value: it's indented, but
/// not a list item.
fn continues_trailer(line: &str) -> bool {
    let trimmed = line.trim_start();
    line.starts_with([' ', '\t']) && !trimmed.is_empty() && list_marker(trimmed).is_none()
}

fn is_trailer(line: &str) -> bool {
    line.split_once(": ").is_some_and(|(token, value)| {
        !token.is_empty()
            && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !value.trim().is_empty()
    })
}

/// A block whose lines are all code, blank ones included.
#[derive(Clone, Copy)]
enum CodeBlock {
    /// Opened by a run of this character that's this long.
    Fence(char, usize),
    /// Opened by one of `RAW_TAGS`.
    RawTag,
}

impl CodeBlock {
    /// Whether `line` is the block's last. A fence ends at a run at least as
    /// long as the one that opened it, with nothing after it.
    fn ends_at(self, line: &str) -> bool {
        match self {
            CodeBlock::Fence(c, len) => {
                let run = line.trim();
                run.len() >= len && run.chars().all(|r| r == c)
            }
            CodeBlock::RawTag => closes_raw_tag(line),
        }
    }
}

/// The character and length of the fence that opens a fenced code block, if
/// `trimmed` starts one. With another backtick after a run of them, it's a
/// code span instead.
fn fence_marker(trimmed: &str) -> Option<(char, usize)> {
    let c = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let rest = trimmed.trim_start_matches(c);
    let len = trimmed.len() - rest.len();
    (len >= 3 && (c == '~' || !rest.contains('`'))).then_some((c, len))
}

/// The width of a line's leading whitespace, with tab stops every four
/// columns as in CommonMark.
fn columns(blanks: &str) -> usize {
    blanks.chars().fold(0, |n, c| match c {
        '\t' => n / 4 * 4 + 4,
        _ => n + 1,
    })
}

/// The length of the list marker `trimmed` starts with, the space after it
/// included: 2 for "- ", 4 for "10. ". A thematic break such as "* * *" has
/// none.
fn list_marker(trimmed: &str) -> Option<usize> {
    if is_thematic_break(trimmed) {
        return None;
    }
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
        || is_thematic_break(trimmed)
}

/// Whether a line is a thematic break: three or more of the same "-", "*" or
/// "_", with or without spaces between them.
fn is_thematic_break(trimmed: &str) -> bool {
    let mut marks = trimmed.chars().filter(|c| !matches!(c, ' ' | '\t'));
    let Some(first @ ('-' | '*' | '_')) = marks.next() else {
        return false;
    };
    let mut others = 0;
    marks.all(|c| {
        others += 1;
        c == first
    }) && others >= 2
}

/// Whether a line of only "=" would make the paragraph above it a heading.
/// Underlines of "-" count as thematic breaks.
fn is_heading_underline(trimmed: &str) -> bool {
    let line = trimmed.trim_end();
    !line.is_empty() && line.chars().all(|c| c == '=')
}

/// Whether a line is the one below a table's header, such as "--- | :-:".
fn is_delimiter_row(line: Option<&&str>) -> bool {
    line.is_some_and(|l| {
        l.contains('|')
            && l.contains('-')
            && l.trim()
                .chars()
                .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
    })
}

/// Whether a line starts a block that can't be a table's header or row.
fn ends_table(trimmed: &str) -> bool {
    !trimmed.starts_with('|') && starts_block(trimmed)
}

/// The label of the link or footnote definition that `trimmed` may start
/// with, and what comes after its "]:".
fn definition(trimmed: &str) -> Option<(&str, &str)> {
    let (label, rest) = trimmed.strip_prefix('[')?.split_once("]:")?;
    (!label.trim().is_empty() && !label.contains(['[', ']'])).then_some((label, rest))
}

/// Whether a line is a link definition such as `[1]: https://example.com
/// "Title"`. Its URL or title may also follow on the next lines, but with
/// any other text it's prose.
fn is_link_definition(trimmed: &str) -> bool {
    let Some((label, rest)) = definition(trimmed) else {
        return false;
    };
    let rest = rest.trim();
    if rest.is_empty() {
        return true;
    }
    if label.starts_with('^') {
        return false;
    }
    let end = match rest.strip_prefix('<') {
        Some(url) => url.find('>').map(|at| at + 2),
        None => rest.find([' ', '\t']),
    };
    let title = rest[end.unwrap_or(rest.len())..].trim_start();
    let close = match title.chars().next() {
        None => return true,
        Some(c @ ('"' | '\'')) => c,
        Some('(') => ')',
        Some(_) => return false,
    };
    title[1..]
        .find(close)
        .is_none_or(|at| at + 2 == title.len())
}

/// The length of the footnote marker `trimmed` starts with, the spaces after
/// it included: 6 for "[^1]: ". `None` if the note has no text there.
fn footnote_marker(trimmed: &str) -> Option<usize> {
    let (label, rest) = definition(trimmed)?;
    let text = rest.trim_start();
    let name = label.strip_prefix('^')?;
    (!name.is_empty() && !name.contains([' ', '\t']) && !text.is_empty())
        .then_some(trimmed.len() - text.len())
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

/// The tags whose text is kept up to the closing tag, blank lines included,
/// from CommonMark's HTML block condition 1.
const RAW_TAGS: &[&str] = &["pre", "script", "style", "textarea"];

/// Whether a line of an HTML block opens one of `RAW_TAGS` without closing
/// it. Tags in a comment don't count.
fn leaves_raw_tag_open(line: &str) -> bool {
    if line.starts_with("<!") {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    lower
        .match_indices('<')
        .rfind(|(at, _)| {
            RAW_TAGS.iter().any(|tag| {
                lower[at + 1..]
                    .strip_prefix(tag)
                    .is_some_and(|r| r.is_empty() || r.starts_with([' ', '\t', '>']))
            })
        })
        .is_some_and(|(at, _)| !closes_raw_tag(&lower[at..]))
}

fn closes_raw_tag(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    RAW_TAGS
        .iter()
        .any(|tag| lower.contains(&format!("</{tag}>")))
}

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
/// after a tag that would start an HTML block if it were alone, or text that
/// would be a link definition.
fn wrap(text: &str, lead: &str, hang: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = lead.to_owned();
    let mut empty = true;
    for word in words(text) {
        let len = line.chars().count() + word.chars().count() + usize::from(!empty);
        let keep = lines.is_empty() && {
            let so_far = &line[lead.len()..];
            is_lone_tag(so_far) || is_link_definition(so_far)
        };
        if !empty && len > width && !keep {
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
/// word: `git branch --list` isn't split across lines. Backticks that no
/// later run of the same length closes are plain text.
fn words(text: &str) -> Vec<String> {
    let runs: Vec<usize> = text
        .split(|c| c != '`')
        .map(str::len)
        .filter(|len| *len > 0)
        .collect();
    // How many of the runs came before.
    let mut seen = 0;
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
            seen += 1;
            if open == 0 {
                if runs[seen..].contains(&run) {
                    open = run;
                }
            } else if open == run {
                open = 0;
            }
        }
        joining = open != 0;
    }
    // A line that started with one of these would become a list item,
    // quote, heading and so on, or underline the text above it as one, so
    // each stays with the word before it.
    let mut joined: Vec<String> = Vec::with_capacity(out.len());
    for word in out {
        match joined.last_mut() {
            Some(last) if starts_block(&word) || is_heading_underline(&word) => {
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
        || definition(word).is_some_and(|(label, _)| label.starts_with('^'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fits(text: &str) -> bool {
        text.lines().all(|l| l.chars().count() <= 72)
    }

    /// Whitespace-only lines go from the top, but the first line keeps its
    /// indent, which makes it code.
    #[test]
    fn descriptions_lose_the_blank_lines_around_them() {
        assert_eq!(
            wrap_description(" \n\t\n    code\n\ntext \n \n"),
            "    code\n\ntext"
        );
        assert_eq!(overlong_hint("", "short"), None);
        let hint = overlong_hint(" of x", &"y".repeat(80)).unwrap();
        assert!(
            hint.starts_with("These lines of x are over 72 columns"),
            "{hint}"
        );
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
    fn keeps_underlined_headings_and_thematic_breaks() {
        let long = "word ".repeat(20);
        let wrapped = reflow(&long, 72);
        for line in [
            "=====", "=", "===  ", "-----", "* * *", "- - -", "_ _ _", "***",
        ] {
            let body = format!("Title\n{line}\n{long}\nmore");
            let expected = format!("Title\n{line}\n{wrapped} more");
            assert_eq!(reflow(&body, 72), expected);
        }
        // The text above a line is still wrapped, without the line.
        assert_eq!(
            reflow(&format!("{long}\n===\nText"), 72),
            format!("{wrapped}\n===\nText")
        );
        assert_eq!(
            reflow(&format!("- {long}\n* * *\nText"), 72),
            format!("{}\n* * *\nText", reflow(&format!("- {long}"), 72))
        );
        // Prose that has such a word doesn't become a heading.
        let prose = reflow(
            &format!("{}abcdefgh = {}", "word ".repeat(12), "x".repeat(70)),
            72,
        );
        assert!(prose.lines().all(|l| l != "="), "{prose}");
        // Other list items that start with a mark are still items.
        let item = reflow(&format!("* * * {long}"), 72);
        assert!(fits(&item) && item.contains("\n  word"), "{item}");
    }

    /// Joining the lines of code would be silent, since the result fits.
    #[test]
    fn keeps_the_lines_of_code_blocks() {
        let long = "arg ".repeat(20);
        let code = format!("first line\n{long}\nlast line");
        let indented = |by: &str| format!("{by}{}", code.replace('\n', &format!("\n{by}")));
        for body in [
            // Raw HTML, with a blank line, attributes, or inside other tags.
            format!("<pre>\n{code}\n\n{code}\n</pre>"),
            format!("Text.\n<PRE lang=\"sh\">{code}\n\n{code}</PRE>"),
            format!("<details><pre>\n{code}\n\n{code}\n</pre></details>"),
            format!("- <pre>\n{}\n  </pre>", indented("  ")),
            format!("<textarea>\n{code}\n</textarea>"),
            // Fences that only end at one that's long enough and bare.
            format!("````\n```\n{code}\n```\n{code}\n````"),
            format!("~~~~\n~~~\n{code}\n~~~~~"),
            format!("```\n```sh\n{code}\n```"),
            format!("- ```sh\n{}\n  ```", indented("  ")),
            // Indented code, in list items too.
            format!("- item\n\n{}", indented("      ")),
            format!("- item\n\n{}\n\n{}", indented("      "), indented("      ")),
            format!("10. item\n\n{}", indented("        ")),
            format!("- item\n  - nested\n\n{}", indented("        ")),
            format!("- item\n  - nested\n\n  Text.\n\n{}", indented("      ")),
            format!("- item\n\n{}", indented("      - ")),
            format!("- item\n\n{}", indented("\t\t")),
            format!("Text.\n\n{}", indented("\t")),
            format!("- item\n\nText.\n\n{}", indented("    ")),
        ] {
            assert_eq!(reflow(&body, 72), body);
            // What comes after the block is still wrapped.
            let out = reflow(&format!("{body}\n\nMore {long}"), 72);
            let more = out.strip_prefix(&format!("{body}\n\n"));
            assert!(more.is_some_and(fits), "{out}");
        }
    }

    /// Paragraphs of list items aren't code, however deep the item is.
    #[test]
    fn wraps_paragraphs_in_list_items() {
        let long = "word ".repeat(20);
        for lead in [
            "- item\n\n  ",
            "- item\n\n    ",
            "-   item\n\n       ",
            "1. item\n\n    ",
            "- item\n  - nested\n\n    ",
            "- item\n    - nested\n\n        ",
            "- item\n\n  - nested ",
            "- item\n\n\t",
            "- item\n  ```\n  code\n  ```\n  ",
            "```code``` ",
            "<pre>code</pre>\n",
        ] {
            let out = reflow(&format!("{lead}{long}"), 72);
            assert!(fits(&out), "{out}");
            assert_eq!(reflow(&out, 72), out);
        }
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

    /// A line such as "Fixes #12" isn't a trailer, so the paragraph it's in
    /// isn't one of trailers. The real ones in it are still kept.
    #[test]
    fn keeps_trailers_next_to_other_lines() {
        let long = "word ".repeat(20);
        let by = "Co-authored-by: Someone With A Long Name <someone.with.a.long.name@example.com>";
        let url = format!("Session-Url: https://example.com/{}", "x".repeat(70));
        let pick = format!("(cherry picked from commit {})", "0123456789".repeat(5));
        for trailers in [
            format!("Fixes #12\n{by}\nAssisted-By: Claude"),
            format!("{by}\nFixes #12\nAssisted-By: Claude"),
            format!("Fixes #12\n{by}\n  and more {long}\n{url}\n{pick}\nFixes #13"),
        ] {
            for body in [
                trailers.clone(),
                format!("Text.\n\n{trailers}"),
                format!("Text.\n\n{trailers}\n\nMore text."),
                format!("- item\n\n{trailers}\n- item"),
            ] {
                assert_eq!(reflow(&body, 72), body);
                assert!(overlong(&body, 72).is_empty(), "{body}");
            }
        }
        // The prose around them is still wrapped, on its own.
        let out = reflow(&format!("Text {long}\n{by}\nMore {long}"), 72);
        let (before, after) = out.split_once(&format!("\n{by}\n")).expect(&out);
        assert!(fits(before) && fits(after), "{out}");
        // So is prose that only starts like a trailer.
        let out = reflow(&format!("Follow-ups: {long}\n\nMore text."), 72);
        assert!(fits(&out), "{out}");
    }

    /// A commit message can be trailers alone, after its title. A lone
    /// paragraph without a clear one is prose.
    #[test]
    fn keeps_trailers_without_a_body() {
        let long = "word ".repeat(20);
        let trailers = format!("Fixes: #12\nCo-authored-by: Someone {long}<someone@example.com>");
        assert_eq!(reflow(&trailers, 72), trailers);
        let trailers = format!("\n{trailers}\n");
        assert_eq!(reflow(&trailers, 72), trailers);
        assert!(fits(&reflow(&format!("Note: {long}"), 72)));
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

    /// A backtick that nothing closes doesn't start a code span.
    #[test]
    fn wraps_text_with_a_stray_backtick() {
        let long = "word ".repeat(20);
        for body in [
            format!("A stray ` here. {long}"),
            format!("A `stray one {long}\n{long}\n{long}"),
            format!("Two `` and then ` or ``` too. {long}"),
        ] {
            let out = reflow(&body, 72);
            assert!(fits(&out), "{out}");
            assert_eq!(reflow(&out, 72), out);
        }
        // The spans after it stay whole.
        let body = "A stray `` and more words to push the span past the edge: `git branch -a`.";
        assert_eq!(
            reflow(body, 72),
            "A stray `` and more words to push the span past the edge:\n`git branch -a`."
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
            "[^2]:",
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

    /// A definition with more text after its URL isn't one anymore.
    #[test]
    fn keeps_link_definitions() {
        let url = format!("https://example.com/{}", "x".repeat(70));
        for body in [
            format!("[1]: {url}\n[2]: https://example.com/b\n[3]: https://example.com/c"),
            format!("[1]: https://example.com/b\n[a b]: <{url}> \"A title\"\n[3]: /c (Title)"),
            format!("[1]:\n{url}\n[2]: https://example.com/b"),
            format!("[1]: {url}\n  'A title'\n[2]: https://example.com/b"),
            format!("- [1]: {url}\n  [2]: https://example.com/b"),
        ] {
            assert_eq!(reflow(&body, 72), body);
        }
        let long = "word ".repeat(20);
        let defs = "[1]: https://example.com/a\n[2]: https://example.com/b";
        let out = reflow(&format!("Text {long}\n{defs}\nMore {long}"), 72);
        assert!(fits(&out), "{out}");
        assert!(out.contains(&format!("\n{defs}\nMore")), "{out}");
    }

    /// Prose that starts like a link definition is wrapped, but never so
    /// that its first line becomes one, which would hide it.
    #[test]
    fn wraps_prose_that_starts_like_a_link_definition() {
        let long = "word ".repeat(20);
        assert!(fits(&reflow(&format!("[note]: {long}"), 72)));
        let start = format!("[1]: https://example.com/{} has", "x".repeat(70));
        let out = reflow(&format!("{start} {long}"), 72);
        assert_eq!(out.lines().next(), Some(start.as_str()));
        assert!(fits(out.split_once('\n').unwrap().1), "{out}");
        assert_eq!(reflow(&out, 72), out);
    }

    #[test]
    fn wraps_each_footnote_on_its_own() {
        let long = "word ".repeat(20);
        let url = format!("https://example.com/{}", "x".repeat(70));
        let body = format!("Text {long}\n[^1]: One {long}\n[^b]: Two\n[^3]: {url} {long}");
        let out = reflow(&body, 72);
        let starts: Vec<_> = out.lines().filter(|l| l.starts_with("[^")).collect();
        assert_eq!(starts.len(), 3, "{out}");
        assert!(starts[0].starts_with("[^1]: One word"));
        assert_eq!(starts[1], "[^b]: Two");
        // A marker without text on its line would be an empty note.
        assert_eq!(starts[2], format!("[^3]: {url}"));
        assert_eq!(overlong(&out, 72), [starts[2]]);
        assert_eq!(reflow(&out, 72), out);
    }

    #[test]
    fn keeps_tables_without_leading_pipes() {
        let long = "word ".repeat(20);
        for table in [
            format!("Name | What\n--- | ---\na | {long}\nb | short"),
            format!("Name | {long}\n:-- | --:\na | b\nb | short"),
            format!("| Name | What |\n|---|---|\na | {long}\n| b | c |\nd | {long}"),
            format!("- Name | What\n  --- | ---\n  a | {long}\n  b | short"),
        ] {
            assert_eq!(reflow(&table, 72), table);
            // The text around it is still wrapped, and a block ends it.
            let out = reflow(&format!("Text {long}\n{table}\n- Item {long}"), 72);
            let (before, after) = out.split_once(&format!("\n{table}\n")).expect(&out);
            assert!(fits(before) && fits(after), "{out}");
        }
        let code = format!("a | b\n--- | ---\nc | d\n```\ncode\n\n{long}\ncode\n```");
        assert_eq!(reflow(&code, 72), code);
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
