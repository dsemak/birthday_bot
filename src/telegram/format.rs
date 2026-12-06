//! Escaping HTML builder for outgoing messages and the message splitter.
//!
//! [`Html`] can only be built from escaped text, so user data never becomes markup. Spans hold
//! unescaped text and tags never cross spans, so the splitter can cut anywhere without breaking
//! a tag or entity. Lengths are UTF-16 code units after entity parsing, as Telegram counts them.

use std::fmt;

use unicode_segmentation::UnicodeSegmentation;

/// Maximum message length in UTF-16 code units after entity parsing.
pub const MAX_MESSAGE_UTF16: usize = 4096;

/// Text style of a span; flags combine and render in a fixed tag order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Style {
    /// `<b>`.
    pub bold: bool,
    /// `<i>`.
    pub italic: bool,
    /// `<u>`.
    pub underline: bool,
    /// `<s>`.
    pub strikethrough: bool,
    /// `<code>` (monospace).
    pub code: bool,
}

impl Style {
    /// No formatting.
    const PLAIN: Self = Self {
        bold: false,
        italic: false,
        underline: false,
        strikethrough: false,
        code: false,
    };
    /// Bold only.
    const BOLD: Self = Self {
        bold: true,
        ..Self::PLAIN
    };
    /// Monospace only.
    const CODE: Self = Self {
        code: true,
        ..Self::PLAIN
    };

    /// Tags of the style in opening order.
    fn tags(self) -> impl DoubleEndedIterator<Item = &'static str> {
        [
            (self.bold, "b"),
            (self.italic, "i"),
            (self.underline, "u"),
            (self.strikethrough, "s"),
            (self.code, "code"),
        ]
        .into_iter()
        .filter_map(|(on, tag)| on.then_some(tag))
    }
}

/// One styled piece of a line; `text` is unescaped and contains no `\n`.
#[derive(Clone, PartialEq, Eq)]
struct Span {
    style: Style,
    text: String,
}

/// One line of a message: a sequence of spans without line breaks.
#[derive(Clone, PartialEq, Eq, Default)]
struct Line {
    spans: Vec<Span>,
}

impl Line {
    fn utf16_len(&self) -> usize {
        self.spans.iter().map(|span| utf16_len(&span.text)).sum()
    }

    fn push(&mut self, style: Style, text: &str) {
        if text.is_empty() {
            return;
        }
        match self.spans.last_mut() {
            Some(last) if last.style == style => last.text.push_str(text),
            _ => self.spans.push(Span {
                style,
                text: text.to_owned(),
            }),
        }
    }

    fn is_blank(&self) -> bool {
        self.spans
            .iter()
            .all(|span| span.text.chars().all(char::is_whitespace))
    }
}

/// HTML message text built only from escaped fragments.
///
/// `Debug` hides the text and there is no `Display`: it usually contains personal data.
#[derive(Clone, PartialEq, Eq)]
pub struct Html {
    /// Completed lines before the current one.
    head: Vec<Line>,
    /// Current line; an empty message is one empty line.
    last: Line,
}

impl Default for Html {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Html {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Html")
            .field("lines", &self.line_count())
            .field("utf16_len", &self.utf16_len())
            .finish_non_exhaustive()
    }
}

impl Html {
    /// Empty message.
    pub fn new() -> Self {
        Self {
            head: Vec::new(),
            last: Line::default(),
        }
    }

    fn from_line_vec(mut lines: Vec<Line>) -> Self {
        let last = lines.pop().unwrap_or_default();
        Self { head: lines, last }
    }

    fn lines(&self) -> impl Iterator<Item = &Line> {
        self.head.iter().chain(std::iter::once(&self.last))
    }

    /// Plain text, escaped on render; line breaks start new lines.
    pub fn text(text: &str) -> Self {
        Self::styled(text, Style::PLAIN)
    }

    /// Escaped bold text.
    pub fn bold(text: &str) -> Self {
        Self::styled(text, Style::BOLD)
    }

    /// Escaped monospace text.
    pub fn code(text: &str) -> Self {
        Self::styled(text, Style::CODE)
    }

    /// Escaped text with `style`; every line gets its own tags.
    pub fn styled(text: &str, style: Style) -> Self {
        let mut html = Self::new();
        html.push_styled(text, style);
        html
    }

    /// Appends styled text; `\r\n` and a lone `\r` start new lines like `\n`.
    pub fn push_styled(&mut self, text: &str, style: Style) -> &mut Self {
        // Clients may render a `\r` as a line break the splitter would not see.
        let normalized;
        let text = if text.contains('\r') {
            normalized = text.replace("\r\n", "\n").replace('\r', "\n");
            normalized.as_str()
        } else {
            text
        };
        for (index, piece) in text.split('\n').enumerate() {
            if index > 0 {
                self.newline();
            }
            self.last.push(style, piece);
        }
        self
    }

    /// Appends escaped plain text.
    pub fn push_text(&mut self, text: &str) -> &mut Self {
        self.push_styled(text, Style::PLAIN)
    }

    /// Appends escaped bold text.
    pub fn push_bold(&mut self, text: &str) -> &mut Self {
        self.push_styled(text, Style::BOLD)
    }

    /// Appends a message; its first line continues the current line.
    pub fn push(&mut self, other: Html) -> &mut Self {
        let Html { head, last } = other;
        let mut rest = head.into_iter().chain(std::iter::once(last));
        if let Some(first) = rest.next() {
            for span in first.spans {
                self.last.push(span.style, &span.text);
            }
        }
        for line in rest {
            self.head.push(std::mem::replace(&mut self.last, line));
        }
        self
    }

    /// Starts a new line.
    pub fn newline(&mut self) -> &mut Self {
        self.head.push(std::mem::take(&mut self.last));
        self
    }

    /// Builder form of [`Html::push`].
    #[must_use]
    pub fn and(mut self, other: Html) -> Self {
        self.push(other);
        self
    }

    /// Builder form of [`Html::newline`] followed by [`Html::push`].
    #[must_use]
    pub fn line(mut self, other: Html) -> Self {
        self.newline();
        self.push(other);
        self
    }

    /// No visible characters; Telegram rejects such a text.
    pub fn is_blank(&self) -> bool {
        self.lines().all(Line::is_blank)
    }

    /// Number of lines, at least one.
    pub fn line_count(&self) -> usize {
        self.head.len() + 1
    }

    /// Length as Telegram counts it against [`MAX_MESSAGE_UTF16`].
    pub fn utf16_len(&self) -> usize {
        self.lines().map(Line::utf16_len).sum::<usize>() + self.head.len()
    }

    /// Visible text without markup, lines joined by `\n`.
    #[cfg(test)]
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for (index, line) in self.lines().enumerate() {
            if index > 0 {
                out.push('\n');
            }
            for span in &line.spans {
                out.push_str(&span.text);
            }
        }
        out
    }

    /// Telegram HTML for `ParseMode::Html`.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (index, line) in self.lines().enumerate() {
            if index > 0 {
                out.push('\n');
            }
            for span in &line.spans {
                for tag in span.style.tags() {
                    out.push('<');
                    out.push_str(tag);
                    out.push('>');
                }
                escape_into(&span.text, &mut out);
                for tag in span.style.tags().rev() {
                    out.push_str("</");
                    out.push_str(tag);
                    out.push('>');
                }
            }
        }
        out
    }
}

fn escape_into(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            other => out.push(other),
        }
    }
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// Splits a message into parts of at most `limit` UTF-16 units (minimum 2).
///
/// Cuts between lines, or inside an overlong line at grapheme boundaries with tags re-opened.
/// Whitespace-only parts are dropped, since Telegram rejects them.
pub fn split_message(html: &Html, limit: usize) -> Vec<Html> {
    let limit = limit.max(2);
    let mut parts: Vec<Html> = Vec::new();
    let mut current: Vec<Line> = Vec::new();
    let mut current_len = 0usize;

    let flush = |parts: &mut Vec<Html>, current: &mut Vec<Line>, len: &mut usize| {
        if !current.is_empty() {
            let part = Html::from_line_vec(std::mem::take(current));
            if !part.is_blank() {
                parts.push(part);
            }
        }
        *len = 0;
    };

    for line in html.lines() {
        let line_len = line.utf16_len();
        let needed = if current.is_empty() {
            line_len
        } else {
            current_len + 1 + line_len
        };
        if needed <= limit {
            current.push(line.clone());
            current_len = needed;
            continue;
        }
        flush(&mut parts, &mut current, &mut current_len);
        if line_len <= limit {
            current.push(line.clone());
            current_len = line_len;
            continue;
        }
        let mut chunks = split_line(line, limit);
        // The tail of a long line may share a part with the next lines.
        let tail = chunks.pop();
        for chunk in chunks {
            current.push(chunk);
            flush(&mut parts, &mut current, &mut current_len);
        }
        if let Some(tail) = tail {
            current_len = tail.utf16_len();
            current.push(tail);
        }
    }
    flush(&mut parts, &mut current, &mut current_len);
    parts
}

/// Cuts one line into chunks of at most `limit` UTF-16 code units.
fn split_line(line: &Line, limit: usize) -> Vec<Line> {
    let mut chunks = Vec::new();
    let mut chunk = Line::default();
    let mut chunk_len = 0usize;
    for span in &line.spans {
        for grapheme in span.text.graphemes(true) {
            let len = utf16_len(grapheme);
            if len > limit {
                // Only absurd combining sequences get here: fall back to chars.
                for c in grapheme.chars() {
                    let mut buf = [0u8; 4];
                    push_piece(
                        &mut chunks,
                        &mut chunk,
                        &mut chunk_len,
                        limit,
                        span.style,
                        c.encode_utf8(&mut buf),
                    );
                }
                continue;
            }
            push_piece(
                &mut chunks,
                &mut chunk,
                &mut chunk_len,
                limit,
                span.style,
                grapheme,
            );
        }
    }
    if !chunk.spans.is_empty() {
        chunks.push(chunk);
    }
    chunks
}

fn push_piece(
    chunks: &mut Vec<Line>,
    chunk: &mut Line,
    chunk_len: &mut usize,
    limit: usize,
    style: Style,
    piece: &str,
) {
    let len = utf16_len(piece);
    if *chunk_len + len > limit && !chunk.spans.is_empty() {
        chunks.push(std::mem::take(chunk));
        *chunk_len = 0;
    }
    chunk.push(style, piece);
    *chunk_len += len;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character special in HTML or MarkdownV2.
    const SPECIAL: &str = "<>&\"'_*[]()~`#+-=|{}.!";

    /// Joins messages, each starting on a new line.
    fn join_lines<I>(lines: I) -> Html
    where
        I: IntoIterator<Item = Html>,
    {
        let mut html = Html::new();
        for (index, line) in lines.into_iter().enumerate() {
            if index > 0 {
                html.newline();
            }
            html.push(line);
        }
        html
    }

    #[test]
    fn text_escapes_html_special_characters() {
        insta::assert_snapshot!(
            Html::text(SPECIAL).render(),
            @r#"&lt;&gt;&amp;"'_*[]()~`#+-=|{}.!"#
        );
    }

    #[test]
    fn markup_in_user_data_is_rendered_literally() {
        let html = Html::text("Имя ")
            .and(Html::bold("<b>Зюзя</b> & <a href=\"x\">"))
            .and(Html::text(" (@zz_test)"));
        insta::assert_snapshot!(
            html.render(),
            @r#"Имя <b>&lt;b&gt;Зюзя&lt;/b&gt; &amp; &lt;a href="x"&gt;</b> (@zz_test)"#
        );
    }

    #[test]
    fn every_style_escapes_its_text() {
        let html = join_lines([
            Html::bold(SPECIAL),
            Html::styled(
                SPECIAL,
                Style {
                    italic: true,
                    ..Style::PLAIN
                },
            ),
            Html::styled(
                SPECIAL,
                Style {
                    underline: true,
                    ..Style::PLAIN
                },
            ),
            Html::styled(
                SPECIAL,
                Style {
                    strikethrough: true,
                    ..Style::PLAIN
                },
            ),
            Html::code(SPECIAL),
            Html::styled(
                "&",
                Style {
                    bold: true,
                    italic: true,
                    code: true,
                    ..Style::PLAIN
                },
            ),
        ]);
        insta::assert_snapshot!(html.render(), @r#"
        <b>&lt;&gt;&amp;"'_*[]()~`#+-=|{}.!</b>
        <i>&lt;&gt;&amp;"'_*[]()~`#+-=|{}.!</i>
        <u>&lt;&gt;&amp;"'_*[]()~`#+-=|{}.!</u>
        <s>&lt;&gt;&amp;"'_*[]()~`#+-=|{}.!</s>
        <code>&lt;&gt;&amp;"'_*[]()~`#+-=|{}.!</code>
        <b><i><code>&amp;</code></i></b>
        "#);
    }

    #[test]
    fn url_is_plain_text_without_link_markup() {
        let html = Html::text("https://example.com/?a=1&b=<2>");
        insta::assert_snapshot!(
            html.render(),
            @"https://example.com/?a=1&amp;b=&lt;2&gt;"
        );
    }

    #[test]
    fn lone_cr_is_normalized() {
        for (input, lines) in [("a\rb", 2), ("a\r\nb\rc", 3), ("\r", 2), ("a\r\r\nb", 3)] {
            let html = Html::text(input);
            let rendered = html.render();
            assert!(!rendered.contains('\r'), "{input:?}");
            assert_eq!(html.line_count(), lines, "{input:?}");
            assert_eq!(rendered.split('\n').count(), html.line_count(), "{input:?}");
        }
    }

    #[test]
    fn multiline_style_reopens_tags_per_line() {
        let html = Html::bold("a\nb\r\nc");
        assert_eq!(html.render(), "<b>a</b>\n<b>b</b>\n<b>c</b>");
        assert_eq!(html.line_count(), 3);
    }

    #[test]
    fn html_debug_hides_text() {
        let html = Html::text("Zyxwvut Qponml");
        let debug = format!("{html:?}");
        assert!(!debug.contains("Zyxwvut"), "{debug}");
        assert!(debug.contains("utf16_len"), "{debug}");
    }

    #[test]
    fn length_is_utf16_after_entity_parsing() {
        // `&` is one character for Telegram although it renders as `&amp;`.
        assert_eq!(Html::text("&<>").utf16_len(), 3);
        // An emoji outside the BMP is two UTF-16 code units.
        assert_eq!(Html::text("🎂").utf16_len(), 2);
        assert_eq!(Html::bold("ab").utf16_len(), 2);
        // A line break counts as one character.
        assert_eq!(Html::text("a\nb").utf16_len(), 3);
        assert_eq!(Html::new().utf16_len(), 0);
    }

    #[test]
    fn short_message_is_one_part() {
        let html = Html::text("🎂 Сегодня день рождения:\n• Тест Тестов");
        let parts = split_message(&html, MAX_MESSAGE_UTF16);
        assert_eq!(parts, vec![html]);
    }

    #[test]
    fn blank_message_has_no_parts() {
        assert!(split_message(&Html::new(), MAX_MESSAGE_UTF16).is_empty());
        assert!(split_message(&Html::text(" \n \n"), MAX_MESSAGE_UTF16).is_empty());
        assert!(Html::text(" \n\t").is_blank());
        assert!(!Html::text(" x ").is_blank());
    }

    /// Reminder-like message whose names expand on escaping.
    fn reminder(count: usize) -> Html {
        let mut html = Html::text("🎂 Сегодня день рождения:");
        for index in 0..count {
            html.newline();
            html.push_text("• ");
            html.push_bold(&format!("Тест<&> Тестович №{index:04} ❤️"));
            html.push_text(&format!(" (@synthetic_user_{index:04})"));
        }
        html
    }

    fn assert_part_is_well_formed(part: &Html, limit: usize) {
        assert!(part.utf16_len() <= limit, "part too long");
        assert!(!part.is_blank());
        let rendered = part.render();
        // Every `&` starts one of the three entities we emit.
        for (index, _) in rendered.match_indices('&') {
            let rest = &rendered[index..];
            assert!(
                rest.starts_with("&lt;") || rest.starts_with("&gt;") || rest.starts_with("&amp;"),
                "broken entity at {index}"
            );
        }
        // Tags are balanced: opening and closing counts match.
        for tag in ["b", "i", "u", "s", "code"] {
            let open = rendered.matches(&format!("<{tag}>")).count();
            let close = rendered.matches(&format!("</{tag}>")).count();
            assert_eq!(open, close, "unbalanced <{tag}>");
        }
    }

    fn record_lines(parts: &[Html]) -> Vec<String> {
        parts
            .iter()
            .flat_map(|part| {
                part.plain_text()
                    .lines()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|line| line.starts_with("• "))
            .collect()
    }

    #[test]
    fn split_300_records_without_loss_or_repeat() {
        let html = reminder(300);
        assert!(html.utf16_len() > MAX_MESSAGE_UTF16);
        let parts = split_message(&html, MAX_MESSAGE_UTF16);
        assert!(parts.len() >= 2, "got {} parts", parts.len());
        for part in &parts {
            assert_part_is_well_formed(part, MAX_MESSAGE_UTF16);
        }
        let expected: Vec<String> = html
            .plain_text()
            .lines()
            .filter(|line| line.starts_with("• "))
            .map(str::to_owned)
            .collect();
        assert_eq!(expected.len(), 300);
        assert_eq!(record_lines(&parts), expected);
        // Parts joined at the cuts give back the original text.
        let joined: Vec<String> = parts.iter().map(Html::plain_text).collect();
        assert_eq!(joined.join("\n"), html.plain_text());
    }

    #[test]
    fn split_1000_records_keeps_entities_and_tags_intact() {
        let html = reminder(1000);
        let parts = split_message(&html, MAX_MESSAGE_UTF16);
        assert!(parts.len() >= 3);
        for part in &parts {
            assert_part_is_well_formed(part, MAX_MESSAGE_UTF16);
        }
        assert_eq!(record_lines(&parts).len(), 1000);
    }

    #[test]
    fn cuts_only_at_line_boundaries_when_lines_fit() {
        let html = join_lines([Html::text("aaaa"), Html::bold("bbbb"), Html::text("cccc")]);
        // "aaaa\nbbbb" is 9 units; adding "\ncccc" would make 14.
        let parts = split_message(&html, 10);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].render(), "aaaa\n<b>bbbb</b>");
        assert_eq!(parts[1].render(), "cccc");
    }

    #[test]
    fn long_line_is_cut_inside_and_tags_are_reopened() {
        let html = Html::text("xx")
            .and(Html::bold("<<<<<<"))
            .and(Html::text("yy"));
        let parts = split_message(&html, 4);
        let rendered: Vec<String> = parts.iter().map(Html::render).collect();
        assert_eq!(
            rendered,
            vec!["xx<b>&lt;&lt;</b>", "<b>&lt;&lt;&lt;&lt;</b>", "yy",]
        );
        for part in &parts {
            assert_part_is_well_formed(part, 4);
        }
        let joined: String = parts.iter().map(Html::plain_text).collect();
        assert_eq!(joined, html.plain_text());
    }

    #[test]
    fn long_line_tail_shares_part_with_next_line() {
        let html = join_lines([Html::text("abcdefg"), Html::text("h")]);
        let parts = split_message(&html, 5);
        let plain: Vec<String> = parts.iter().map(Html::plain_text).collect();
        assert_eq!(plain, vec!["abcde", "fg\nh"]);
    }

    #[test]
    fn never_cuts_inside_a_surrogate_pair_or_grapheme() {
        // Each family emoji is one grapheme of 11 UTF-16 units.
        let family = "👨‍👩‍👧‍👦";
        assert_eq!(utf16_len(family), 11);
        let html = Html::text(&family.repeat(3));
        let parts = split_message(&html, 12);
        assert_eq!(parts.len(), 3);
        for part in &parts {
            assert_eq!(part.plain_text(), family);
        }
        // A non-BMP char alone with the minimal limit stays whole.
        let parts = split_message(&Html::text("🎂🎂"), 1);
        let plain: Vec<String> = parts.iter().map(Html::plain_text).collect();
        assert_eq!(plain, vec!["🎂", "🎂"]);
    }

    #[test]
    fn whitespace_only_parts_are_dropped() {
        let html = join_lines([Html::text("aaaa"), Html::text("    "), Html::text("bbbb")]);
        let parts = split_message(&html, 4);
        let plain: Vec<String> = parts.iter().map(Html::plain_text).collect();
        assert_eq!(plain, vec!["aaaa", "bbbb"]);
    }

    #[test]
    fn builder_merges_adjacent_spans_of_same_style() {
        let mut html = Html::text("a");
        html.push_text("b").push_bold("c").push_bold("d");
        assert_eq!(html.render(), "ab<b>cd</b>");
        assert_eq!(Html::default(), Html::new());
    }

    mod props {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn split_preserves_text_and_respects_limit(
                lines in proptest::collection::vec("[a-zа-я<>& 🎂]{0,40}", 0..40),
                limit in 2usize..64,
            ) {
                let html = join_lines(lines.iter().map(|l| Html::bold(l)));
                let parts = split_message(&html, limit);
                for part in &parts {
                    prop_assert!(part.utf16_len() <= limit);
                    prop_assert!(!part.is_blank());
                }
                // Non-blank characters are neither lost nor repeated.
                let original: String = html.plain_text().chars().filter(|c| !c.is_whitespace()).collect();
                let joined: String = parts
                    .iter()
                    .flat_map(|p| p.plain_text().chars().collect::<Vec<_>>())
                    .filter(|c| !c.is_whitespace())
                    .collect();
                prop_assert_eq!(joined, original);
            }
        }
    }
}
