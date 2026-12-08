use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::Theme;

/// Converts a markdown string into beautifully styled, wrapped Ratatui Lines with support for:
/// - Bold: `**text**` or `__text__`
/// - Italic: `*text*` or `_text_`
/// - Inline Code: `` `code` ``
/// - Headers: `# `, `## `, `### `, `#### `
/// - Bullet Lists: `- `, `* `, `+ ` -> `  • `
/// - Ordered Lists: `1. `, `2. ` -> `  1. `
/// - Code Blocks: ```` ```lang ... ``` ```` with borders and syntax coloring
/// - Blockquotes: `> ` -> `  ▎ `
/// - Horizontal Rules: `---`
pub fn render_markdown(text: &str, theme: &Theme, max_width: usize) -> Vec<Line<'static>> {
    render_markdown_with_copy(text, theme, max_width, false)
}

pub const CODE_RAIL: &str = "  ▎ ";
pub const CODE_RAIL_WRAPPED: &str = "  ▏ ";
pub const COPY_LABEL: &str = "⧉ copy";

#[derive(Debug, Clone, PartialEq)]
pub struct CodeBlock {
    pub lang: String,
    pub text: String,
}

fn is_fence(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

pub fn code_blocks(text: &str) -> Vec<CodeBlock> {
    let mut blocks = Vec::new();
    let mut open: Option<(String, Vec<&str>)> = None;
    for line in text.lines() {
        if is_fence(line) {
            match open.take() {
                Some((lang, body)) if !body.is_empty() => blocks.push(CodeBlock { lang, text: body.join("\n") }),
                Some(_) => {}
                None => open = Some((line.trim().trim_start_matches(['`', '~']).trim().to_string(), Vec::new())),
            }
        } else if let Some((_, body)) = open.as_mut() {
            body.push(line);
        }
    }
    if let Some((lang, body)) = open {
        if !body.is_empty() {
            blocks.push(CodeBlock { lang, text: body.join("\n") });
        }
    }
    blocks
}

pub fn is_copy_header(line: &str) -> bool {
    line.starts_with(CODE_RAIL) && line.trim_end().ends_with(COPY_LABEL)
}

/// Finds the latest byte offset in `text` right after a completed blank-line separator
/// outside any open code fence or markdown table. Splitting `text` at this offset produces
/// an immutable prefix whose rendered lines never change as additional text streams in.
pub fn safe_markdown_split_point(text: &str) -> usize {
    let mut split = 0usize;
    let mut offset = 0usize;
    let mut in_code_block = false;
    for line in text.split_inclusive('\n') {
        offset += line.len();
        let trimmed = line.trim();
        if is_fence(line) {
            in_code_block = !in_code_block;
            if !in_code_block && line.ends_with('\n') {
                split = offset;
            }
        } else if !in_code_block && trimmed.is_empty() && line.ends_with('\n') {
            split = offset;
        }
    }
    split
}

pub fn render_markdown_with_copy(
    text: &str,
    theme: &Theme,
    max_width: usize,
    copy_buttons: bool,
) -> Vec<Line<'static>> {
    let text = crate::text::expand_tabs(text);
    let text = &*text;
    let mut result_lines = Vec::new();
    let mut in_code_block = false;
    let mut code_block_lang = String::new();
    let mut code_buffer: Vec<String> = Vec::new();
    let effective_width = max_width.max(20);
    let mut table_buffer: Vec<String> = Vec::new();

    let flush_table = |table_buf: &mut Vec<String>, res_lines: &mut Vec<Line<'static>>, theme: &Theme, w: usize| {
        if !table_buf.is_empty() {
            res_lines.extend(render_table(table_buf, theme, w));
            table_buf.clear();
        }
    };

    for line in text.lines() {
        let trimmed = line.trim();

        if is_fence(line) {
            flush_table(&mut table_buffer, &mut result_lines, theme, effective_width);
            if in_code_block {
                in_code_block = false;
                flush_code_block(
                    &code_buffer,
                    &code_block_lang,
                    theme,
                    effective_width,
                    copy_buttons,
                    &mut result_lines,
                );
            } else {
                in_code_block = true;
                code_buffer.clear();
                let lang = trimmed.trim_start_matches(['`', '~']).trim();
                code_block_lang = lang.to_string();
            }
            continue;
        }

        // Inside code block
        if in_code_block {
            code_buffer.push(line.to_string());
            continue;
        }

        // Table Row Buffering
        let is_table_row = trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.len() > 1;
        if is_table_row {
            table_buffer.push(line.to_string());
            continue;
        } else {
            flush_table(&mut table_buffer, &mut result_lines, theme, effective_width);
        }

        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            result_lines.push(Line::from(Span::styled(
                "  ────────────────────────────────────────────────────",
                Style::default().fg(theme.dark_gray),
            )));
            continue;
        }

        if let Some(h1) = line.strip_prefix("# ") {
            if !result_lines.is_empty() && !result_lines.last().map(|l| l.width() == 0).unwrap_or(false) {
                result_lines.push(Line::from(""));
            }
            let spans = parse_inline_spans(h1, theme, Style::default().fg(theme.foreground).add_modifier(Modifier::BOLD));
            result_lines.extend(wrap_spans_with_indent(spans, effective_width, "  ", "  "));
            continue;
        }
        if let Some(h2) = line.strip_prefix("## ") {
            if !result_lines.is_empty() && !result_lines.last().map(|l| l.width() == 0).unwrap_or(false) {
                result_lines.push(Line::from(""));
            }
            let spans = parse_inline_spans(h2, theme, Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD));
            result_lines.extend(wrap_spans_with_indent(spans, effective_width, "  ", "  "));
            continue;
        }
        if let Some(h3) = line.strip_prefix("### ") {
            if !result_lines.is_empty() && !result_lines.last().map(|l| l.width() == 0).unwrap_or(false) {
                result_lines.push(Line::from(""));
            }
            let spans = parse_inline_spans(h3, theme, Style::default().fg(theme.foreground).add_modifier(Modifier::BOLD));
            result_lines.extend(wrap_spans_with_indent(spans, effective_width, "  ", "  "));
            continue;
        }
        if let Some(h4) = line.strip_prefix("#### ") {
            if !result_lines.is_empty() && !result_lines.last().map(|l| l.width() == 0).unwrap_or(false) {
                result_lines.push(Line::from(""));
            }
            let spans = parse_inline_spans(h4, theme, Style::default().fg(theme.gray).add_modifier(Modifier::BOLD));
            result_lines.extend(wrap_spans_with_indent(spans, effective_width, "  ", "  "));
            continue;
        }

        if let Some(quote) = line.strip_prefix("> ") {
            let spans = parse_inline_spans(quote, theme, Style::default().fg(theme.gray).add_modifier(Modifier::ITALIC));
            result_lines.extend(wrap_spans_with_indent(spans, effective_width, "  ▎ ", "  ▎ "));
            continue;
        }

        let bullet_prefixes = ["- ", "* ", "+ "];
        let mut is_bullet = false;
        for prefix in bullet_prefixes {
            let trimmed_lead = line.trim_start();
            if let Some(item_text) = trimmed_lead.strip_prefix(prefix) {
                let leading_spaces = line.len() - trimmed_lead.len();
                let base_indent = " ".repeat(leading_spaces);
                let mut spans = vec![
                    Span::styled("• ", Style::default().fg(theme.accent_cyan)),
                ];
                spans.extend(parse_inline_spans(item_text, theme, Style::default().fg(theme.foreground)));
                let first_pfx = format!("  {}", base_indent);
                let cont_pfx = format!("    {}", base_indent);
                result_lines.extend(wrap_spans_with_indent(spans, effective_width, &first_pfx, &cont_pfx));
                is_bullet = true;
                break;
            }
        }
        if is_bullet {
            continue;
        }

        let trimmed_lead = line.trim_start();
        if let Some(dot_idx) = trimmed_lead.find(". ") {
            if let Ok(num) = trimmed_lead[..dot_idx].parse::<usize>() {
                let leading_spaces = line.len() - trimmed_lead.len();
                let base_indent = " ".repeat(leading_spaces);
                let item_text = &trimmed_lead[dot_idx + 2..];
                let num_str = format!("{}. ", num);
                let num_len = num_str.chars().count();
                let mut spans = vec![
                    Span::styled(num_str, Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD)),
                ];
                spans.extend(parse_inline_spans(item_text, theme, Style::default().fg(theme.foreground)));
                let first_pfx = format!("  {}", base_indent);
                let cont_pfx = format!("  {}{}", base_indent, " ".repeat(num_len));
                result_lines.extend(wrap_spans_with_indent(spans, effective_width, &first_pfx, &cont_pfx));
                continue;
            }
        }

        if trimmed.is_empty() {
            result_lines.push(Line::from(""));
            continue;
        }
        let spans = parse_inline_spans(line, theme, Style::default().fg(theme.foreground));
        result_lines.extend(wrap_spans_with_indent(spans, effective_width, "  ", "  "));
    }

    // Flush any remaining table at the end of text
    flush_table(&mut table_buffer, &mut result_lines, theme, effective_width);

    // Flush an unclosed code block (missing closing fence)
    if in_code_block {
        flush_code_block(
            &code_buffer,
            &code_block_lang,
            theme,
            effective_width,
            copy_buttons,
            &mut result_lines,
        );
    }

    result_lines
}

/// Renders a buffered code block as a closed box that sizes itself to the
/// widest content line (capped at `max_width`), so short snippets produce
/// compact frames instead of stretching across the whole terminal.
fn flush_code_block(
    buf: &[String],
    lang: &str,
    theme: &Theme,
    max_width: usize,
    copy_button: bool,
    result: &mut Vec<Line<'static>>,
) {
    if buf.is_empty() {
        return;
    }
    let rail = |glyph: &'static str| Span::styled(glyph, Style::default().fg(theme.dark_gray));
    let lang_span = || Span::styled(lang.to_string(), Style::default().fg(theme.gray).add_modifier(Modifier::ITALIC));
    if copy_button {
        let mut header = vec![rail(CODE_RAIL)];
        if !lang.is_empty() {
            header.push(lang_span());
            header.push(Span::raw("  "));
        }
        header.push(Span::styled(COPY_LABEL, Style::default().fg(theme.dark_gray)));
        result.push(Line::from(header));
    } else if !lang.is_empty() {
        result.push(Line::from(vec![rail(CODE_RAIL), lang_span()]));
    }
    let inner = max_width.saturating_sub(4).max(1);
    for line in buf {
        let rows = wrap_code_spans(colorize_code_line(line, lang, theme), inner);
        if rows.is_empty() {
            result.push(Line::from(rail(CODE_RAIL)));
        }
        for (idx, row) in rows.into_iter().enumerate() {
            let mut spans = vec![rail(if idx == 0 { CODE_RAIL } else { CODE_RAIL_WRAPPED })];
            spans.extend(row);
            result.push(Line::from(spans));
        }
    }
}

/// Wraps a list of spans with distinct first-line and continuation indents (hanging indent),
/// ensuring wrapped bullet points, numbered lists, and quotes align cleanly.
pub fn wrap_spans_with_indent(
    spans: Vec<Span<'static>>,
    max_width: usize,
    first_line_indent: &str,
    continuation_indent: &str,
) -> Vec<Line<'static>> {
    if max_width < 10 {
        let mut line = Vec::new();
        if !first_line_indent.is_empty() {
            line.push(Span::raw(first_line_indent.to_string()));
        }
        line.extend(spans);
        return vec![Line::from(line)];
    }

    let mut lines = Vec::new();
    let mut current_line = Vec::new();
    let mut current_len = 0;

    let first_len = unicode_width::UnicodeWidthStr::width(first_line_indent);
    let cont_len = unicode_width::UnicodeWidthStr::width(continuation_indent);

    if first_len > 0 {
        current_line.push(Span::raw(first_line_indent.to_string()));
        current_len += first_len;
    }

    for span in spans {
        let style = span.style;
        let text = span.content;

        let words: Vec<&str> = text.split(' ').collect();
        for (i, word) in words.iter().enumerate() {
            let is_first = i == 0;
            let word_len = unicode_width::UnicodeWidthStr::width(*word);
            let need_space = !is_first;
            let added_len = word_len + if need_space { 1 } else { 0 };

            let current_indent_len = if lines.is_empty() { first_len } else { cont_len };

            if word_len + cont_len > max_width && max_width > cont_len + 4 {
                if current_len > current_indent_len {
                    lines.push(Line::from(std::mem::take(&mut current_line)));
                    current_line.push(Span::raw(continuation_indent.to_string()));
                    current_len = cont_len;
                }
                let mut piece = String::new();
                for ch in word.chars() {
                    let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                    if current_len + cw > max_width {
                        if !piece.is_empty() {
                            current_line.push(Span::styled(std::mem::take(&mut piece), style));
                        }
                        lines.push(Line::from(std::mem::take(&mut current_line)));
                        current_line.push(Span::raw(continuation_indent.to_string()));
                        current_len = cont_len;
                    }
                    piece.push(ch);
                    current_len += cw;
                }
                if !piece.is_empty() {
                    current_line.push(Span::styled(piece, style));
                }
                continue;
            }

            if current_len + added_len > max_width && current_len > current_indent_len {
                lines.push(Line::from(std::mem::take(&mut current_line)));
                current_len = 0;
                if cont_len > 0 {
                    current_line.push(Span::raw(continuation_indent.to_string()));
                    current_len += cont_len;
                }
                if !word.is_empty() {
                    current_line.push(Span::styled(word.to_string(), style));
                    current_len += word_len;
                }
            } else {
                if need_space {
                    current_line.push(Span::styled(" ", style));
                    current_len += 1;
                }
                if !word.is_empty() {
                    current_line.push(Span::styled(word.to_string(), style));
                    current_len += word_len;
                }
            }
        }
    }

    if !current_line.is_empty() {
        lines.push(Line::from(current_line));
    }

    if lines.is_empty() {
        lines.push(Line::from(""));
    }

    lines
}

/// Wraps a list of spans so that no line exceeds `max_width` visible characters,
/// preserving indentation and span styling.
// Code rows continue on the wrapped rail so copying joins the pieces again.
pub fn fit_lines(lines: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    use unicode_width::UnicodeWidthStr;
    if width < 8 || lines.iter().all(|l| l.width() <= width) {
        return lines;
    }
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        if line.width() <= width {
            out.push(line);
            continue;
        }
        let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        let margin: String = plain.chars().take_while(|c| matches!(c, ' ' | '│' | '▎' | '▏')).collect();
        let prefix = if margin.starts_with(CODE_RAIL.trim_end()) {
            CODE_RAIL_WRAPPED.to_string()
        } else if margin.is_empty() || margin.ends_with(' ') {
            margin
        } else {
            format!("{margin} ")
        };
        let prefix = if prefix.width() * 2 > width { String::new() } else { prefix };
        let prefix_style = line.spans.first().map(|s| s.style).unwrap_or_default();
        let mut current: Vec<Span<'static>> = Vec::new();
        let mut used = 0;
        for span in line.spans {
            let mut piece = String::new();
            for ch in span.content.chars() {
                let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                if used + cw > width && used > prefix.width() {
                    if !piece.is_empty() {
                        current.push(Span::styled(std::mem::take(&mut piece), span.style));
                    }
                    out.push(Line::from(std::mem::take(&mut current)).style(line.style));
                    if !prefix.is_empty() {
                        current.push(Span::styled(prefix.clone(), prefix_style));
                    }
                    used = prefix.width();
                }
                piece.push(ch);
                used += cw;
            }
            if !piece.is_empty() {
                current.push(Span::styled(piece, span.style));
            }
        }
        if !current.is_empty() {
            out.push(Line::from(current).style(line.style));
        }
    }
    out
}

pub fn wrap_spans(
    spans: Vec<Span<'static>>,
    max_width: usize,
    indent: &str,
) -> Vec<Line<'static>> {
    wrap_spans_with_indent(spans, max_width, indent, indent)
}

/// Parses inline markdown tokens: `**bold**`, `*italic*`, `` `code` `` into Spans.
fn parse_inline_spans(
    input: &str,
    theme: &Theme,
    base_style: Style,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut chars = input.chars().peekable();
    let mut buffer = String::new();

    while let Some(ch) = chars.next() {
        if ch == '`' {
            if !buffer.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut buffer), base_style));
            }
            let mut code = String::new();
            while let Some(&next_ch) = chars.peek() {
                if next_ch == '`' {
                    chars.next();
                    break;
                }
                code.push(chars.next().unwrap());
            }
            spans.push(Span::styled(
                format!(" {} ", code),
                Style::default().fg(theme.accent_cyan).bg(theme.code_bg),
            ));
            continue;
        }

        if (ch == '*' && chars.peek() == Some(&'*')) || (ch == '_' && chars.peek() == Some(&'_')) {
            chars.next(); // consume second delimiter
            if !buffer.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut buffer), base_style));
            }
            let mut bold_text = String::new();
            let delim = ch;
            while let Some(next_ch) = chars.next() {
                if next_ch == delim && chars.peek() == Some(&delim) {
                    chars.next(); // consume second delim
                    break;
                }
                bold_text.push(next_ch);
            }
            spans.push(Span::styled(
                bold_text,
                base_style
                    .fg(theme.foreground)
                    .add_modifier(Modifier::BOLD),
            ));
            continue;
        }

        if (ch == '*' || ch == '_') && chars.peek() != Some(&' ') {
            if !buffer.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut buffer), base_style));
            }
            let mut italic_text = String::new();
            let delim = ch;
            for next_ch in chars.by_ref() {
                if next_ch == delim {
                    break;
                }
                italic_text.push(next_ch);
            }
            spans.push(Span::styled(
                italic_text,
                base_style.add_modifier(Modifier::ITALIC),
            ));
            continue;
        }

        if ch == '[' {
            let mut lookahead = chars.clone();
            let mut label = String::new();
            let mut found_close_bracket = false;
            for next_ch in lookahead.by_ref() {
                if next_ch == ']' {
                    found_close_bracket = true;
                    break;
                }
                if next_ch == '\n' || label.len() > 300 {
                    break;
                }
                label.push(next_ch);
            }

            if found_close_bracket && lookahead.peek() == Some(&'(') {
                lookahead.next(); // consume '('
                let mut url = String::new();
                let mut found_close_paren = false;
                for next_ch in lookahead.by_ref() {
                    if next_ch == ')' {
                        found_close_paren = true;
                        break;
                    }
                    if next_ch == '\n' || next_ch == ' ' || url.len() > 500 {
                        break;
                    }
                    url.push(next_ch);
                }

                if found_close_paren
                    && (url.starts_with("http://")
                        || url.starts_with("https://")
                        || url.starts_with("mailto:")
                        || url.starts_with('/')
                        || url.starts_with('#'))
                {
                    chars = lookahead;

                    if !buffer.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut buffer), base_style));
                    }

                    let link_style = Style::default()
                        .fg(theme.accent_blue)
                        .add_modifier(Modifier::UNDERLINED);

                    let clean_label = label.trim();
                    let clean_url = url.trim();

                    let norm_url = clean_url
                        .trim_start_matches("https://")
                        .trim_start_matches("http://")
                        .trim_start_matches("www.")
                        .trim_end_matches('/');
                    let norm_label = clean_label
                        .trim_start_matches("https://")
                        .trim_start_matches("http://")
                        .trim_start_matches("www.")
                        .trim_end_matches('/');

                    if clean_label.is_empty() || norm_url == norm_label {
                        // Label is identical to the URL -> render as single clean clickable link
                        spans.push(Span::styled(clean_url.to_string(), link_style));
                    } else {
                        // Single contiguous styled link token so table wrap never splits brackets
                        spans.push(Span::styled(format!("[{}]({})", clean_label, clean_url), link_style));
                    }
                    continue;
                }
            }
        }

        if ch == 'h' {
            let mut lookahead = chars.clone();
            let mut prefix = String::from("h");
            for _ in 0..7 {
                if let Some(next_ch) = lookahead.next() {
                    prefix.push(next_ch);
                    if prefix == "https://" || prefix == "http://" {
                        break;
                    }
                } else {
                    break;
                }
            }
            if prefix == "https://" || prefix == "http://" {
                if !buffer.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut buffer), base_style));
                }
                let mut url = prefix;
                chars = lookahead;
                while let Some(&next_ch) = chars.peek() {
                    if next_ch.is_whitespace() || next_ch == ')' || next_ch == ']' || next_ch == '>' || next_ch == '"' || next_ch == '\'' || next_ch == '│' || next_ch == '|' {
                        break;
                    }
                    url.push(chars.next().unwrap());
                }
                let mut trailing_punct = String::new();
                while url.ends_with('.') || url.ends_with(',') || url.ends_with(';') {
                    trailing_punct.insert(0, url.pop().unwrap());
                }
                spans.push(Span::styled(
                    url,
                    Style::default().fg(theme.accent_blue).add_modifier(Modifier::UNDERLINED),
                ));
                if !trailing_punct.is_empty() {
                    buffer.push_str(&trailing_punct);
                }
                continue;
            }
        }

        if ch == '@' && !buffer.is_empty() {
            let user_part_bytes: usize = buffer
                .chars()
                .rev()
                .take_while(|c| c.is_alphanumeric() || *c == '.' || *c == '_' || *c == '+' || *c == '-')
                .map(|c| c.len_utf8())
                .sum();

            if user_part_bytes > 0 {
                let mut lookahead = chars.clone();
                let mut domain = String::new();
                while let Some(&next_ch) = lookahead.peek() {
                    if next_ch.is_whitespace() || next_ch == ')' || next_ch == ']' || next_ch == '>' || next_ch == '"' || next_ch == '\'' || next_ch == '│' || next_ch == '|' || next_ch == ',' || next_ch == ';' {
                        break;
                    }
                    domain.push(lookahead.next().unwrap());
                }

                if domain.contains('.') && domain.split('.').next_back().map(|ext| ext.len() >= 2).unwrap_or(false) {
                    chars = lookahead;
                    let split_idx = buffer.len() - user_part_bytes;
                    let user_part: String = buffer.drain(split_idx..).collect();
                    if !buffer.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut buffer), base_style));
                    }
                    let email = format!("{}@{}", user_part, domain);
                    spans.push(Span::styled(
                        email,
                        Style::default().fg(theme.accent_blue).add_modifier(Modifier::UNDERLINED),
                    ));
                    continue;
                }
            }
        }

        buffer.push(ch);
    }

    if !buffer.is_empty() {
        spans.push(Span::styled(buffer, base_style));
    }

    spans
}

fn colorize_code_line(line: &str, lang: &str, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let trimmed = line.trim_start();

    if lang == "diff" || lang == "patch" {
        if line.starts_with('+') && !line.starts_with("+++") {
            spans.push(Span::styled(line.to_string(), Style::default().fg(theme.diff_added_fg)));
            return spans;
        } else if line.starts_with('-') && !line.starts_with("---") {
            spans.push(Span::styled(line.to_string(), Style::default().fg(theme.diff_removed_fg)));
            return spans;
        } else if line.starts_with("@@") {
            spans.push(Span::styled(line.to_string(), Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD)));
            return spans;
        } else if line.starts_with("---") || line.starts_with("+++") {
            spans.push(Span::styled(line.to_string(), Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD)));
            return spans;
        }
    }

    // Simple fast syntax highlighting heuristics
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("/*") || trimmed.starts_with("--") {
        spans.push(Span::styled(line.to_string(), Style::default().fg(theme.gray).add_modifier(Modifier::ITALIC)));
        return spans;
    }

    if (lang == "bash" || lang == "sh" || lang == "shell")
        && trimmed.starts_with('$') {
            spans.push(Span::styled("$ ", Style::default().fg(theme.accent_yellow).add_modifier(Modifier::BOLD)));
            spans.push(Span::styled(trimmed[1..].trim_start().to_string(), Style::default().fg(theme.text_strong)));
            return spans;
        }

    spans.push(Span::styled(line.to_string(), Style::default().fg(theme.foreground)));
    spans
}

fn split_markdown_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let mut cells = Vec::new();
    let mut current_cell = String::new();
    let mut chars = trimmed.chars().peekable();

    if chars.peek() == Some(&'|') {
        chars.next();
    }

    let mut is_escaped = false;
    let mut in_inline_code = false;

    for c in chars {
        if is_escaped {
            if c == '|' {
                current_cell.push('|');
            } else {
                current_cell.push('\\');
                current_cell.push(c);
            }
            is_escaped = false;
        } else if c == '\\' {
            is_escaped = true;
        } else if c == '`' {
            in_inline_code = !in_inline_code;
            current_cell.push(c);
        } else if c == '|' && !in_inline_code {
            cells.push(current_cell.trim().to_string());
            current_cell.clear();
        } else {
            current_cell.push(c);
        }
    }

    if is_escaped {
        current_cell.push('\\');
    }

    let trailing = current_cell.trim();
    if !trailing.is_empty() {
        cells.push(trailing.to_string());
    }

    cells
}

/// Hard-wraps a code line at `max_width` columns. Unlike prose, every character counts:
/// indentation and runs of spaces are kept, since dropping them changes what the code means.
fn wrap_code_spans(spans: Vec<Span<'static>>, max_width: usize) -> Vec<Vec<Span<'static>>> {
    if max_width == 0 {
        return vec![Vec::new()];
    }
    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut width = 0usize;
    for span in spans {
        let mut chunk = String::new();
        for ch in span.content.chars() {
            let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if width + w > max_width && width > 0 {
                if !chunk.is_empty() {
                    current.push(Span::styled(std::mem::take(&mut chunk), span.style));
                }
                lines.push(std::mem::take(&mut current));
                width = 0;
            }
            chunk.push(ch);
            width += w;
        }
        if !chunk.is_empty() {
            current.push(Span::styled(chunk, span.style));
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn wrap_cell_spans(spans: Vec<Span<'static>>, max_width: usize) -> Vec<Vec<Span<'static>>> {
    if max_width == 0 {
        return vec![Vec::new()];
    }

    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    let mut current_line: Vec<Span<'static>> = Vec::new();
    let mut current_line_width = 0usize;

    for span in spans {
        let text = span.content.into_owned();
        let style = span.style;

        // Split text into tokens: words and spaces
        let mut tokens: Vec<&str> = Vec::new();
        let mut start = 0;
        let bytes = text.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b' ' {
                if i > start {
                    tokens.push(&text[start..i]);
                }
                tokens.push(" ");
                start = i + 1;
            }
        }
        if start < text.len() {
            tokens.push(&text[start..]);
        }

        for token in tokens {
            if token == " " {
                if current_line_width > 0 && current_line_width < max_width {
                    current_line.push(Span::styled(" ", style));
                    current_line_width += 1;
                }
                continue;
            }

            let token_w = unicode_width::UnicodeWidthStr::width(token);
            if current_line_width + token_w <= max_width {
                current_line.push(Span::styled(token.to_string(), style));
                current_line_width += token_w;
            } else if token_w > max_width {
                // Token is wider than the column itself (e.g. long unbroken URL)
                let mut chunk = String::new();
                let mut chunk_w = 0usize;

                for c in token.chars() {
                    let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                    if current_line_width + chunk_w + cw > max_width {
                        if !chunk.is_empty() {
                            current_line.push(Span::styled(std::mem::take(&mut chunk), style));
                        }
                        if !current_line.is_empty() {
                            lines.push(std::mem::take(&mut current_line));
                        }
                        current_line_width = 0;
                        chunk_w = 0;
                    }
                    chunk.push(c);
                    chunk_w += cw;
                }
                if !chunk.is_empty() {
                    current_line.push(Span::styled(chunk, style));
                    current_line_width += chunk_w;
                }
            } else {
                // Token fits on the next line
                if !current_line.is_empty() {
                    lines.push(std::mem::take(&mut current_line));
                }
                current_line.push(Span::styled(token.to_string(), style));
                current_line_width = token_w;
            }
        }
    }

    if !current_line.is_empty() {
        lines.push(current_line);
    }

    if lines.is_empty() {
        lines.push(Vec::new());
    }

    lines
}

fn render_table(rows: &[String], theme: &Theme, max_width: usize) -> Vec<Line<'static>> {
    let mut grid: Vec<Vec<String>> = rows.iter().map(|r| split_markdown_row(r)).collect();

    if grid.is_empty() {
        return Vec::new();
    }

    // Determine canonical column count from header or delimiter row
    let num_cols = if let Some(sep_idx) = grid.iter().position(|r| {
        !r.is_empty()
            && r.iter().any(|cell| cell.contains('-'))
            && r.iter().all(|cell| cell.chars().all(|c| c == '-' || c == ':' || c == ' '))
    }) {
        if sep_idx > 0 && !grid[0].is_empty() {
            grid[0].len()
        } else {
            grid[sep_idx].len()
        }
    } else {
        grid.first().map(|r| r.len()).unwrap_or(0)
    };

    if num_cols == 0 {
        return Vec::new();
    }

    // Normalize each row to have EXACTLY num_cols so rows never deform borders
    for row in grid.iter_mut() {
        let is_sep = !row.is_empty()
            && row.iter().any(|cell| cell.contains('-'))
            && row.iter().all(|cell| cell.chars().all(|c| c == '-' || c == ':' || c == ' '));
        if is_sep {
            if row.len() > num_cols {
                row.truncate(num_cols);
            } else {
                while row.len() < num_cols {
                    row.push("---".to_string());
                }
            }
        } else if row.len() > num_cols {
            let tail = row.split_off(num_cols - 1);
            row.push(tail.join(" | "));
        } else {
            while row.len() < num_cols {
                row.push(String::new());
            }
        }
    }

    let mut col_widths = vec![0; num_cols];
    for row in &grid {
        let is_separator = !row.is_empty()
            && row.iter().any(|cell| cell.contains('-'))
            && row.iter().all(|cell| cell.chars().all(|c| c == '-' || c == ':' || c == ' '));
        if is_separator {
            continue;
        }
        for (i, cell) in row.iter().enumerate() {
            if i < num_cols {
                let cell_spans = parse_inline_spans(cell, theme, Style::default());
                let cell_width: usize = cell_spans.iter().map(|s| s.width()).sum();
                col_widths[i] = col_widths[i].max(cell_width);
            }
        }
    }

    // Proportionally shrink columns if total table width exceeds max_width
    let border_padding_width = 3 + 3 * num_cols;
    let avail_content_width = max_width.saturating_sub(border_padding_width).max(num_cols);
    let mut total_col_width: usize = col_widths.iter().sum();

    if total_col_width > avail_content_width {
        let min_col_width = (avail_content_width / num_cols.max(1)).clamp(1, 8);
        // Iteratively shrink the widest columns until total fits within avail_content_width
        while total_col_width > avail_content_width {
            let max_w = *col_widths.iter().max().unwrap_or(&0);
            if max_w <= min_col_width {
                break;
            }

            // Find the second widest column width (or min_col_width)
            let second_max = col_widths
                .iter()
                .copied()
                .filter(|&w| w < max_w)
                .max()
                .unwrap_or(min_col_width)
                .max(min_col_width);

            // How many columns share the maximum width?
            let count_max = col_widths.iter().filter(|&&w| w == max_w).count();
            let excess = total_col_width - avail_content_width;

            let target_reduction_per_col = (max_w - second_max).max(1);
            let needed_reduction_per_col = excess.div_ceil(count_max);
            let reduce_by = target_reduction_per_col.min(needed_reduction_per_col).max(1);

            let mut reduced_any = false;
            for w in col_widths.iter_mut() {
                if *w == max_w && *w > min_col_width {
                    let actual_dec = reduce_by.min(*w - min_col_width);
                    if actual_dec > 0 {
                        *w -= actual_dec;
                        total_col_width -= actual_dec;
                        reduced_any = true;
                    }
                }
            }

            if !reduced_any {
                break;
            }
        }
    }

    let mut result_lines = Vec::new();
    let mut is_header_row = true;
    for row in grid {
        let is_separator = !row.is_empty()
            && row.iter().any(|cell| cell.contains('-'))
            && row.iter().all(|cell| cell.chars().all(|c| c == '-' || c == ':' || c == ' '));
        
        if is_separator {
            is_header_row = false;
            let mut sep_line = String::new();
            for &w in &col_widths {
                sep_line.push_str(&"─".repeat(w + 2));
                sep_line.push('┼');
            }
            if !sep_line.is_empty() {
                sep_line.pop();
            }
            result_lines.push(Line::from(vec![
                Span::styled("  ├", Style::default().fg(theme.dark_gray)),
                Span::styled(sep_line, Style::default().fg(theme.dark_gray)),
                Span::styled("┤", Style::default().fg(theme.dark_gray)),
            ]));
        } else {
            let base_cell_style = if is_header_row {
                Style::default().fg(theme.accent_blue).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.foreground)
            };

            let mut wrapped_cells = Vec::new();
            for (i, cell) in row.iter().enumerate() {
                if i >= num_cols {
                    break;
                }
                let target_w = col_widths[i];
                let cell_spans = parse_inline_spans(cell, theme, base_cell_style);
                let cell_lines = wrap_cell_spans(cell_spans, target_w);
                wrapped_cells.push(cell_lines);
            }

            let row_height = wrapped_cells.iter().map(|cl| cl.len()).max().unwrap_or(1);
            for sub_row_idx in 0..row_height {
                let mut line_spans = vec![Span::styled("  │", Style::default().fg(theme.dark_gray))];
                for (i, cell_lines) in wrapped_cells.iter().enumerate() {
                    let target_w = col_widths[i];
                    let sub_spans = cell_lines.get(sub_row_idx).cloned().unwrap_or_default();
                    let actual_w: usize = sub_spans.iter().map(|s| s.width()).sum();
                    let pad = target_w.saturating_sub(actual_w);

                    line_spans.push(Span::raw(" "));
                    line_spans.extend(sub_spans);
                    if pad > 0 {
                        line_spans.push(Span::raw(" ".repeat(pad)));
                    }
                    line_spans.push(Span::raw(" "));
                    line_spans.push(Span::styled("│", Style::default().fg(theme.dark_gray)));
                }
                result_lines.push(Line::from(line_spans));
            }
        }
    }

    result_lines
}

/// Converts a Ratatui Span with styling into a string with standard ANSI escape sequences.
pub fn span_to_ansi(span: &Span) -> String {
    let mut prefix = String::new();

    if span.style.add_modifier.contains(Modifier::BOLD) {
        prefix.push_str("\x1b[1m");
    }
    if span.style.add_modifier.contains(Modifier::DIM) {
        prefix.push_str("\x1b[2m");
    }
    if span.style.add_modifier.contains(Modifier::ITALIC) {
        prefix.push_str("\x1b[3m");
    }
    if span.style.add_modifier.contains(Modifier::UNDERLINED) {
        prefix.push_str("\x1b[4m");
    }

    if let Some(fg) = span.style.fg {
        match fg {
            Color::Reset => prefix.push_str("\x1b[39m"),
            Color::Black => prefix.push_str("\x1b[30m"),
            Color::Red => prefix.push_str("\x1b[31m"),
            Color::Green => prefix.push_str("\x1b[32m"),
            Color::Yellow => prefix.push_str("\x1b[33m"),
            Color::Blue => prefix.push_str("\x1b[34m"),
            Color::Magenta => prefix.push_str("\x1b[35m"),
            Color::Cyan => prefix.push_str("\x1b[36m"),
            Color::Gray => prefix.push_str("\x1b[37m"),
            Color::DarkGray => prefix.push_str("\x1b[90m"),
            Color::LightRed => prefix.push_str("\x1b[91m"),
            Color::LightGreen => prefix.push_str("\x1b[92m"),
            Color::LightYellow => prefix.push_str("\x1b[93m"),
            Color::LightBlue => prefix.push_str("\x1b[94m"),
            Color::LightMagenta => prefix.push_str("\x1b[95m"),
            Color::LightCyan => prefix.push_str("\x1b[96m"),
            Color::White => prefix.push_str("\x1b[97m"),
            Color::Rgb(r, g, b) => prefix.push_str(&format!("\x1b[38;2;{};{};{}m", r, g, b)),
            Color::Indexed(i) => prefix.push_str(&format!("\x1b[38;5;{}m", i)),
        }
    }

    if let Some(bg) = span.style.bg {
        match bg {
            Color::Reset => prefix.push_str("\x1b[49m"),
            Color::Black => prefix.push_str("\x1b[40m"),
            Color::Red => prefix.push_str("\x1b[41m"),
            Color::Green => prefix.push_str("\x1b[42m"),
            Color::Yellow => prefix.push_str("\x1b[43m"),
            Color::Blue => prefix.push_str("\x1b[44m"),
            Color::Magenta => prefix.push_str("\x1b[45m"),
            Color::Cyan => prefix.push_str("\x1b[46m"),
            Color::Gray => prefix.push_str("\x1b[47m"),
            Color::DarkGray => prefix.push_str("\x1b[100m"),
            Color::LightRed => prefix.push_str("\x1b[101m"),
            Color::LightGreen => prefix.push_str("\x1b[102m"),
            Color::LightYellow => prefix.push_str("\x1b[103m"),
            Color::LightBlue => prefix.push_str("\x1b[104m"),
            Color::LightMagenta => prefix.push_str("\x1b[105m"),
            Color::LightCyan => prefix.push_str("\x1b[106m"),
            Color::White => prefix.push_str("\x1b[107m"),
            Color::Rgb(r, g, b) => prefix.push_str(&format!("\x1b[48;2;{};{};{}m", r, g, b)),
            Color::Indexed(i) => prefix.push_str(&format!("\x1b[48;5;{}m", i)),
        }
    }

    if prefix.is_empty() {
        span.content.to_string()
    } else {
        format!("{}{}\x1b[0m", prefix, span.content)
    }
}

/// Converts a Ratatui Line into an ANSI-formatted string.
pub fn line_to_ansi(line: &Line) -> String {
    line.spans.iter().map(span_to_ansi).collect()
}

/// Renders markdown directly into ANSI-formatted text suitable for terminal stdout.
pub fn render_markdown_to_ansi(text: &str, theme: &Theme, max_width: usize) -> String {
    let lines = render_markdown(text, theme, max_width);
    lines.iter().map(line_to_ansi).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_markdown_table() {
        let text = "## 📊 Breakdown of the 53 GB\n\n| Directory | Size | Description |\n|---|---|---|\n| `tmux-server-26992.log` | **12 GB** | ⚠️ Verbose tmux log (growing) |\n| `Projects/` | 13 GB | web-app (7.9G: node_modules 3.6G + build android 4G), corex/target 2.5G |\n";
        let theme = Theme::default();
        let lines = render_markdown(text, &theme, 100);
        for (i, line) in lines.iter().enumerate() {
            let s: String = line.spans.iter().map(|span| span.content.as_ref()).collect();
            println!("Line {}: {}", i, s);
        }
    }

    #[test]
    fn test_markdown_table_escaped_pipes() {
        let text = "| Field | Value |\n|---|---|\n| Handle | sluisr |\n| GitHub Bio | sluisr 🌌 \\| kernel enthusiast \\| 🛡️ cyber-sec \\| 🎧 jumpstyle & monster vibes \\| > stay arch |\n";
        let theme = Theme::default();
        let lines = render_markdown(text, &theme, 120);
        assert!(!lines.is_empty());
        // Verify separator line has only 1 cross '┼' (meaning 2 columns)
        let sep: String = lines[1].spans.iter().map(|s| s.content.as_ref()).collect();
        let cross_count = sep.chars().filter(|&c| c == '┼').count();
        assert_eq!(cross_count, 1, "Expected 2 columns (1 cross ┼), but got: {}", sep);
        // Verify all lines end with right border
        for line in &lines {
            let s: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(s.ends_with('│') || s.ends_with('┤'), "Line missing right border: {}", s);
        }
    }

    #[test]
    fn test_markdown_table_wide_middle_column() {
        let theme = Theme::default();
        let text = "| Vector | Test | Result |\n|---|---|---|\n| LFI on hidden scripts | ?file/page/inc/… = php://filter/…resource=fun.php in 7 send/*.php | ❌ ignored |\n| Fuzz POST fields | 7 endpoints × 35 names ( page,file,include,tpl,view,load,path,url,func,callback… ) with php://filter | ❌ 0 results |\n";
        let max_width = 100;
        let lines = render_markdown(text, &theme, max_width);

        // Verify table was rendered and no line exceeds max_width
        assert!(!lines.is_empty());
        for line in &lines {
            let w = line.width();
            assert!(w <= max_width, "table line width {} exceeds max_width {}", w, max_width);
            let s: String = line.spans.iter().map(|sp| sp.content.as_ref()).collect();
            // Verify right border is intact
            assert!(s.ends_with('│') || s.ends_with('┤'), "table line missing right border: {}", s);
        }

        // Verify the Result column was NOT crushed
        let table_str: String = lines.iter().flat_map(|l| l.spans.iter().map(|s| s.content.as_ref())).collect();
        assert!(table_str.contains("Result"), "Result header was crushed: {}", table_str);
        assert!(table_str.contains("ignored"), "ignored was crushed: {}", table_str);
    }

    fn plain(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn code_blocks_carry_a_rail_and_their_language() {
        let theme = Theme::default();
        let text = "```rust\nlet first_line = content.lines().next();\nlet short = 1;\n```\n";
        let lines = render_markdown(text, &theme, 60);
        assert_eq!(lines.len(), 3, "label + two code rows");
        assert_eq!(plain(&lines[0]), "  ▎ rust");
        assert!(plain(&lines[1]).starts_with("  ▎ let first_line"));
        for line in &lines {
            let text = plain(line);
            assert!(text.starts_with("  ▎ "), "every row hangs off the rail: {text:?}");
            assert!(!text.contains(['╭', '╮', '╰', '╯', '│']), "no box: {text:?}");
            assert!(line.width() <= 60);
        }
    }

    #[test]
    fn copyable_blocks_get_a_header_and_match_the_extracted_text() {
        let text = "Run this:\n```bash\nsudo apt update\nsudo apt upgrade -y\n```\nThen:\n```\n```\n~~~\nreboot\n~~~\n";
        let lines: Vec<String> = render_markdown_with_copy(text, &Theme::default(), 80, true).iter().map(plain).collect();
        let headers: Vec<&String> = lines.iter().filter(|l| is_copy_header(l)).collect();
        assert_eq!(headers, vec!["  ▎ bash  ⧉ copy", "  ▎ ⧉ copy"], "{lines:#?}");
        assert_eq!(
            code_blocks(text),
            vec![
                CodeBlock { lang: "bash".into(), text: "sudo apt update\nsudo apt upgrade -y".into() },
                CodeBlock { lang: String::new(), text: "reboot".into() },
            ]
        );
    }

    #[test]
    fn an_unclosed_block_is_still_a_block() {
        assert_eq!(code_blocks("```sh\nls -la\n"), vec![CodeBlock { lang: "sh".into(), text: "ls -la".into() }]);
    }

    #[test]
    fn wrapped_code_rows_use_a_rail_of_their_own() {
        let text = format!("```\n{}\n```\n", "x".repeat(70));
        let lines: Vec<String> = render_markdown(&text, &Theme::default(), 40).iter().map(plain).collect();
        assert!(lines[0].starts_with(CODE_RAIL) && lines[1].starts_with(CODE_RAIL_WRAPPED), "{lines:#?}");
    }

    #[test]
    fn a_block_without_language_has_no_label_row() {
        let lines = render_markdown("```\n~/.cargo/bin/cx\n```\n", &Theme::default(), 120);
        assert_eq!(lines.len(), 1);
        assert_eq!(plain(&lines[0]), "  ▎ ~/.cargo/bin/cx");
    }

    #[test]
    fn test_markdown_code_block_wraps_long_lines_without_truncation() {
        let theme = Theme::default();
        let long_line = "Oct 20 09:47 unknown[92.118.39.202-234] SASL LOGIN failed sasl_username=marketing, ftpuser, noreply, backup, public, postmaster";
        let text = format!("```log\n{}\n```\n", long_line);
        let max_width: usize = 50;
        let lines = render_markdown(&text, &theme, max_width);

        let full_text: String = lines.iter().map(plain).collect();
        assert!(!full_text.contains('…'), "code block truncated with ellipsis: {}", full_text);
        assert!(full_text.contains("postmaster"), "end of log line missing: {}", full_text);
        assert!(full_text.contains("marketing"), "start of log line missing: {}", full_text);
        for line in &lines {
            assert!(line.width() <= max_width);
        }
    }

    #[test]
    fn test_hanging_indent_bullets_and_headers() {
        let theme = Theme::default();
        let text = "## Highlights ✅\n- Highly capable CPU: The processor is efficient with solid power for its class.\n";
        let lines = render_markdown(text, &theme, 40);

        // Header should not contain raw literal "## " or geometric bullets
        let header_str: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(!header_str.contains("##"), "header contains raw hashes: {}", header_str);
        assert!(!header_str.contains('◆'), "header contains geometric bullet: {}", header_str);
        assert!(!header_str.contains('▸'), "header contains geometric bullet: {}", header_str);
        assert!(header_str.contains("Highlights"), "header text missing: {}", header_str);

        // First bullet line starts with "  • " (4 visible chars)
        let bullet_line1: String = lines[1].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(bullet_line1.starts_with("  • "), "bullet line 1 missing prefix: {}", bullet_line1);

        // Wrapped bullet line 2 MUST have hanging indent of 4 spaces ("    "), not 2 or 6
        if lines.len() > 2 {
            let bullet_line2: String = lines[2].spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(bullet_line2.starts_with("    "), "hanging indent missing: {}", bullet_line2);
            assert!(!bullet_line2.starts_with("     "), "over-indented: {}", bullet_line2);
        }
    }

    #[test]
    fn test_markdown_table_cell_wrapping_preserves_full_content() {
        let theme = Theme::default();
        let text = "| Project | Description | Link |\n|---|---|---|\n| DeepSeek CLI | Unofficial adaptation of Gemini CLI for DeepSeek API. | [GitHub](https://github.com/sluisr/deepseek-cli) · [npm](https://npmjs.com/@sluisr/deepseek-cli) |\n";
        let max_width = 80;
        let lines = render_markdown(text, &theme, max_width);
        assert!(!lines.is_empty());

        let table_str: String = lines.iter().flat_map(|l| l.spans.iter().map(|s| s.content.as_ref())).collect();
        // Content should NOT be truncated with ellipsis
        assert!(!table_str.contains('…'), "Table content should wrap, not truncate with ellipsis: {}", table_str);
        assert!(table_str.contains("Unofficial"), "Description missing start: {}", table_str);
        assert!(table_str.contains("DeepSeek"), "Description missing end: {}", table_str);
        assert!(table_str.contains("sluisr/deepseek-cli"), "URL segment missing: {}", table_str);
        assert!(table_str.contains("@sluisr/d"), "npm link segment missing: {}", table_str);

        // All table rows must have intact right borders
        for line in &lines {
            let s: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(s.ends_with('│') || s.ends_with('┤'), "Line missing border: {}", s);
        }
    }

    #[test]
    fn test_markdown_inline_url_and_email_styling() {
        let theme = Theme::default();
        let spans = parse_inline_spans(
            "Visit [sluisr.com](https://sluisr.com), channel https://www.youtube.com/@sluisr_ or write to contact@sluisr.com",
            &theme,
            Style::default(),
        );

        // 1. [sluisr.com](https://sluisr.com) rendered as single clean link https://sluisr.com
        let link_span = spans.iter().find(|s| s.content == "https://sluisr.com").expect("clean link missing");
        assert_eq!(link_span.style.fg, Some(theme.accent_blue));
        assert!(link_span.style.add_modifier.contains(Modifier::UNDERLINED));

        // 2. Standalone YouTube URL
        let yt_span = spans.iter().find(|s| s.content == "https://www.youtube.com/@sluisr_").expect("youtube url missing");
        assert_eq!(yt_span.style.fg, Some(theme.accent_blue));
        assert!(yt_span.style.add_modifier.contains(Modifier::UNDERLINED));

        // 3. Email contact@sluisr.com
        let mail_span = spans.iter().find(|s| s.content == "contact@sluisr.com").expect("email missing");
        assert_eq!(mail_span.style.fg, Some(theme.accent_blue));
        assert!(mail_span.style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn test_markdown_multibyte_utf8_email_no_panic() {
        let theme = Theme::default();
        let spans = parse_inline_spans(
            "Contact: josé@empresa.es, ñoño@dominio.com or 張三@example.org",
            &theme,
            Style::default(),
        );
        assert!(spans.iter().any(|s| s.content == "josé@empresa.es"));
        assert!(spans.iter().any(|s| s.content == "ñoño@dominio.com"));
        assert!(spans.iter().any(|s| s.content == "張三@example.org"));
    }
}


#[cfg(test)]
mod code_block_tests {
    use super::*;

    fn rows(md: &str, width: usize) -> Vec<String> {
        render_markdown(md, &Theme::detect(), width)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn code_blocks_keep_their_indentation() {
        let out = rows("```python\ndef add(a, b):\n    if a:\n        return a + b\n```", 80);
        assert!(out.iter().any(|r| r == "  ▎     if a:"), "{out:#?}");
        assert!(out.iter().any(|r| r == "  ▎         return a + b"), "{out:#?}");
    }

    #[test]
    fn long_code_lines_wrap_without_losing_characters() {
        let line = format!("    x = \"{}\"", "a".repeat(60));
        let out = rows(&format!("```\n{line}\n```"), 40);
        let body: String = out.iter().filter_map(|r| r.strip_prefix(CODE_RAIL).or_else(|| r.strip_prefix(CODE_RAIL_WRAPPED))).collect();
        assert_eq!(body.trim_end(), line, "{out:#?}");
    }

    #[test]
    fn incremental_split_matches_full_render_across_every_streaming_prefix() {
        let sample = "# Title\n\nIntro paragraph with **bold** and `code`.\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n## Next\n\n- item 1\n- item 2\n";
        let theme = Theme::detect();
        for end in 0..=sample.len() {
            if !sample.is_char_boundary(end) {
                continue;
            }
            let prefix = &sample[..end];
            let split = safe_markdown_split_point(prefix);
            let full = render_markdown(prefix, &theme, 60);
            let mut incremental = render_markdown(&prefix[..split], &theme, 60);
            incremental.extend(render_markdown(&prefix[split..], &theme, 60));
            assert_eq!(incremental, full, "mismatch at prefix end={end}, split={split}");
        }
    }

    #[test]
    fn a_word_wider_than_the_line_is_split_on_its_own_rows() {
        let spans = vec![Span::raw("see https://example.com/a/very/long/path/that/never/ends now")];
        let rows: Vec<String> = wrap_spans_with_indent(spans, 20, "  ", "  ")
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(rows[0], "  see");
        assert!(rows.iter().all(|r| unicode_width::UnicodeWidthStr::width(r.as_str()) <= 20), "{rows:#?}");
        let joined: String = rows.iter().map(|r| r.trim_start()).collect::<Vec<_>>().join("");
        assert!(joined.contains("https://example.com/a/very/long/path/that/never/ends"), "{rows:#?}");
    }

    #[test]
    fn fit_lines_keeps_the_gutter_and_the_code_rail() {
        let log = Line::from(vec![Span::raw("    │ "), Span::raw("x".repeat(30))]);
        let code = Line::from(vec![Span::raw(CODE_RAIL), Span::raw("y".repeat(30))]);
        let rows: Vec<String> = fit_lines(vec![log, code], 20)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(rows.iter().all(|r| unicode_width::UnicodeWidthStr::width(r.as_str()) <= 20), "{rows:#?}");
        assert!(rows[1].starts_with("    │ x"), "{rows:#?}");
        assert!(rows.iter().any(|r| r.starts_with(CODE_RAIL_WRAPPED)), "{rows:#?}");
    }

    #[test]
    fn narrow_multi_column_table_preserves_right_borders() {
        let md = "| Col1 | Col2 | Col3 | Col4 | Col5 |\n|---|---|---|---|---|\n| alpha | beta | gamma | delta | epsilon |";
        let theme = Theme::default();
        let lines = render_markdown(md, &theme, 40);
        for line in &lines {
            let s: String = line.spans.iter().map(|sp| sp.content.as_ref()).collect();
            if !s.trim().is_empty() {
                assert!(unicode_width::UnicodeWidthStr::width(s.as_str()) <= 40, "overflowed 40 cols: {s:?}");
                assert!(s.ends_with('│') || s.ends_with('┤'), "table line lost right border: {s:?}");
            }
        }
    }
}
