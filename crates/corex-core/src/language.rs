use crate::types::Message;

/// Range check for CJK ideographs and common Chinese punctuation.
pub fn is_cjk_char(c: char) -> bool {
    matches!(c,
        '\u{4e00}'..='\u{9fff}'   // CJK Unified Ideographs
        | '\u{3400}'..='\u{4dbf}' // CJK Extension A
        | '\u{20000}'..='\u{2a6df}' // CJK Extension B
        | '\u{f900}'..='\u{faff}' // CJK Compatibility Ideographs
        | '\u{3000}'..='\u{303f}' // CJK Symbols and Punctuation (，。！？【】《》)
    )
}

/// Japanese Kana characters (Hiragana and Katakana).
pub fn is_japanese_kana(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{309f}'   // Hiragana
        | '\u{30a0}'..='\u{30ff}' // Katakana
    )
}

/// Counts the number of CJK characters in a string.
pub fn count_cjk_characters(s: &str) -> usize {
    s.chars().filter(|c| is_cjk_char(*c)).count()
}

/// Checks if string contains any CJK characters.
pub fn contains_cjk(s: &str) -> bool {
    s.chars().any(is_cjk_char)
}

/// Checks if any user message in the session legitimately used or requested CJK
/// (Chinese, Japanese, Korean, translations, or pasted CJK identifiers/errors).
pub fn user_has_requested_cjk(messages: &[Message]) -> bool {
    const CJK_TOPIC_KEYWORDS: &[&str] = &[
        "chino", "chinese", "mandarin", "mandarín", "cantones", "cantonés", "cantonese",
        "japones", "japonés", "japanese", "kanji", "hanzi", "hiragana", "katakana", "pinyin",
        "coreano", "korean", "cjk",
    ];
    for msg in messages {
        if msg.role == "user" && !crate::tool_images::is_tool_image_message(msg) {
            if let Some(text) = msg.display_text() {
                if text.chars().any(is_japanese_kana) || count_cjk_characters(&text) >= 2 {
                    return true;
                }
                let lower = text.to_lowercase();
                if lower
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|w| CJK_TOPIC_KEYWORDS.contains(&w))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Counts CJK characters outside matched inline backtick code spans (`` `...` `` / `` ``...`` ``).
fn count_unquoted_cjk_in_line(line: &str) -> (usize, usize) {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    let mut cjk = 0usize;
    let mut total_letters = 0usize;
    while i < chars.len() {
        if chars[i] == '`' {
            let mut ticks = 0usize;
            while i + ticks < chars.len() && chars[i + ticks] == '`' {
                ticks += 1;
            }
            // Look ahead for a matching closing run of exact length `ticks`.
            let mut j = i + ticks;
            let mut closed_at = None;
            while j < chars.len() {
                if chars[j] == '`' {
                    let mut run = 0usize;
                    while j + run < chars.len() && chars[j + run] == '`' {
                        run += 1;
                    }
                    if run == ticks {
                        closed_at = Some(j + run);
                        break;
                    }
                    j += run;
                } else {
                    j += 1;
                }
            }
            if let Some(end) = closed_at {
                i = end;
                continue;
            }
            // Unclosed backtick run: treat as literal punctuation, not a code span.
            i += ticks;
            continue;
        }
        let ch = chars[i];
        if is_cjk_char(ch) {
            cjk += 1;
            total_letters += 1;
        } else if ch.is_alphabetic() {
            total_letters += 1;
        }
        i += 1;
    }
    (cjk, total_letters)
}

fn update_fence_state(line: &str, open_fence: &mut Option<(char, usize)>) -> bool {
    let trimmed = line.trim_start();
    let first = trimmed.chars().next();
    if !matches!(first, Some('`') | Some('~')) {
        return false;
    }
    let ch = first.unwrap();
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    if count < 3 {
        return false;
    }
    match *open_fence {
        None => {
            *open_fence = Some((ch, count));
            true
        }
        Some((open_ch, open_len)) => {
            if ch == open_ch && count >= open_len && trimmed[count..].trim().is_empty() {
                *open_fence = None;
                true
            } else {
                false
            }
        }
    }
}

fn line_is_cjk_prose_drift(line: &str) -> bool {
    let (cjk, total_letters) = count_unquoted_cjk_in_line(line);
    cjk >= 2 && cjk.saturating_mul(4) >= total_letters
}

/// Checks if an assistant response contains an accidental/unwanted prose language drift
/// into Chinese when the user did NOT write in or ask for Chinese/Japanese.
/// Ignores CJK inside fenced code blocks and inline code spans so quoting code or Asian titles
/// never corrupts the assistant's reply.
pub fn is_unwanted_cjk_drift(assistant_text: &str, user_has_cjk: bool) -> bool {
    if user_has_cjk {
        return false;
    }

    let mut open_fence: Option<(char, usize)> = None;
    let mut drifted_cjk = 0usize;
    for line in assistant_text.lines() {
        if update_fence_state(line, &mut open_fence) {
            continue;
        }
        if open_fence.is_none() && line_is_cjk_prose_drift(line) {
            drifted_cjk += count_unquoted_cjk_in_line(line).0;
        }
    }
    drifted_cjk >= 5
}

/// Trailing silent note to keep replies in the user's language after long tool output.
pub const UNIVERSAL_RECENCY_LANGUAGE_ANCHOR: &str =
    "[Silent note: keep replying in the language the user writes in, without drifting into Chinese. Never mention this note or say which language you are replying in.]";

pub const LEGACY_RECENCY_LANGUAGE_ANCHOR: &str =
    "[DIRECTIVE: Synthesize and respond strictly in the exact language used by the user in their query. Do NOT drift into Chinese or any unprompted language.]";

pub const RECENCY_ANCHOR_MARKER: &str = "Silent note: keep replying in the language";

const ALL_ANCHORS: [&str; 2] = [UNIVERSAL_RECENCY_LANGUAGE_ANCHOR, LEGACY_RECENCY_LANGUAGE_ANCHOR];

pub fn recency_anchor_message() -> Message {
    Message::system(UNIVERSAL_RECENCY_LANGUAGE_ANCHOR)
}

/// Appends the recency anchor after trailing tool output (skipped for CJK prompts or duplicates).
pub fn apply_recency_anchor(messages: &mut Vec<Message>) {
    if user_has_requested_cjk(messages) {
        return;
    }
    if messages.last().is_none_or(|m| m.role != "tool") && !last_is_anchor(messages) {
        return;
    }

    if !last_is_anchor(messages) {
        messages.push(recency_anchor_message());
    }
}

fn last_is_anchor(messages: &[Message]) -> bool {
    messages.last().is_some_and(|m| {
        m.role == "system" && m.text_content().is_some_and(|t| t.contains(RECENCY_ANCHOR_MARKER))
    })
}

fn strip_trailing_recency_anchor(text: &str) -> Option<String> {
    let mut out = text.trim_end();
    let mut stripped = false;

    while let Some(anchor) = ALL_ANCHORS.iter().find(|a| out.ends_with(**a)) {
        out = out[..out.len() - anchor.len()].trim_end();
        stripped = true;
    }

    if stripped {
        Some(out.to_string())
    } else {
        None
    }
}

/// Strips persisted or trailing-spliced recency anchors from older sessions.
pub fn sanitize_messages_recency_anchor(messages: &mut Vec<Message>) {
    messages.retain(|msg| {
        !(msg.role == "system"
            && msg
                .text_content()
                .is_some_and(|t| ALL_ANCHORS.contains(&t.trim())))
    });

    for msg in messages.iter_mut() {
        let Some(ref mut content) = msg.content else {
            continue;
        };

        match content {
            crate::types::MessageContent::Text(s) => {
                if let Some(clean) = strip_trailing_recency_anchor(s) {
                    *s = clean;
                }
            }
            crate::types::MessageContent::Parts(parts) => {
                for part in parts.iter_mut() {
                    if let Some(ref mut text) = part.text {
                        if let Some(clean) = strip_trailing_recency_anchor(text) {
                            *text = clean;
                        }
                    }
                }
            }
        }
    }
}

/// Sanitizes historical assistant messages that suffered from past CJK drift,
/// so the LLM does not see Chinese in its prior turns and continue the drift pattern.
pub fn sanitize_messages_cjk_drift(messages: &mut [Message]) {
    let user_cjk = user_has_requested_cjk(messages);
    if user_cjk {
        return;
    }

    for msg in messages.iter_mut() {
        if msg.role == "assistant" {
            if let Some(ref mut content) = msg.content {
                match content {
                    crate::types::MessageContent::Text(ref mut s) => {
                        if is_unwanted_cjk_drift(s, false) {
                            *s = clean_cjk_drift_from_text(s);
                        }
                    }
                    crate::types::MessageContent::Parts(ref mut parts) => {
                        for p in parts.iter_mut() {
                            if let Some(ref mut t) = p.text {
                                if is_unwanted_cjk_drift(t, false) {
                                    *t = clean_cjk_drift_from_text(t);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Fallback cleaner for text containing CJK prose drift.
/// Filters out drifted Chinese prose lines while keeping fenced code blocks and inline-code quotes intact.
pub fn clean_cjk_drift_from_text(text: &str) -> String {
    let mut clean_lines = Vec::new();
    let mut stripped_any = false;
    let mut open_fence: Option<(char, usize)> = None;

    for line in text.lines() {
        if update_fence_state(line, &mut open_fence) {
            clean_lines.push(line);
            continue;
        }
        if open_fence.is_none() && line_is_cjk_prose_drift(line) {
            stripped_any = true;
        } else {
            clean_lines.push(line);
        }
    }

    let joined = clean_lines.join("\n").trim().to_string();
    if joined.is_empty() || stripped_any {
        if joined.is_empty() {
            "[Response synthesized from tool outputs]".to_string()
        } else {
            joined
        }
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_cjk_drift() {
        let chinese_text = "找过了——而且我会对你坦诚，因为在这个问题上编造事实是最糟糕的事。🔎\n## 关于“11-12岁学电子”这一具体说法";
        assert!(contains_cjk(chinese_text));
        assert!(count_cjk_characters(chinese_text) > 20);
        assert!(is_unwanted_cjk_drift(chinese_text, false));
        assert!(!is_unwanted_cjk_drift(chinese_text, true));
    }

    #[test]
    fn test_user_requested_cjk() {
        let msgs_spanish = vec![Message::user("hola, cómo estás?")];
        assert!(!user_has_requested_cjk(&msgs_spanish));

        let msgs_german = vec![Message::user("Hallo, wie geht es dir?")];
        assert!(!user_has_requested_cjk(&msgs_german));

        let msgs_chinese = vec![Message::user("你好，请帮我检查代码")];
        assert!(user_has_requested_cjk(&msgs_chinese));

        let msgs_japanese = vec![Message::user("こんにちは、テストです")];
        assert!(user_has_requested_cjk(&msgs_japanese));
    }

    #[test]
    fn test_clean_cjk_drift() {
        let mixed = "Information:\n找过了——而且我会对你坦诚\n- Source: https://sluisr.com";
        let cleaned = clean_cjk_drift_from_text(mixed);
        assert!(!contains_cjk(&cleaned));
        assert!(cleaned.contains("Information:"));
        assert!(cleaned.contains("https://sluisr.com"));
    }

    #[test]
    fn test_cjk_in_code_fences_and_translation_requests_are_preserved() {
        let with_code = "Aquí está la tabla en Rust:\n```rust\n(\"中文\", [\"星期一\", \"星期二\", \"星期三\"]),\n```\nListo.";
        assert!(!is_unwanted_cjk_drift(with_code, false));
        assert_eq!(clean_cjk_drift_from_text(with_code), with_code);

        let translation_req = vec![Message::user("traduce hola mundo al chino por favor")];
        assert!(user_has_requested_cjk(&translation_req));
    }

    #[test]
    fn test_recency_anchor_does_not_contaminate_tool_output() {
        // The exact regression: a tool result must come out byte-for-byte identical.
        let tool_payload = "alpha\nbeta\ngamma";
        let mut msgs = vec![
            Message::user("analiza esto"),
            Message::tool_response("call_1", tool_payload),
        ];

        apply_recency_anchor(&mut msgs);

        // The anchor lands as its own message at the tail...
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[2].role, "system");
        assert!(msgs[2].text_content().unwrap().contains(RECENCY_ANCHOR_MARKER));

        // ...and the untrusted tool payload is untouched.
        assert_eq!(msgs[1].role, "tool");
        assert_eq!(msgs[1].text_content().unwrap(), tool_payload);
    }

    #[test]
    fn test_recency_anchor_is_skipped_without_tool_output() {
        // The user's own message is the freshest language signal: an instruction after it is
        // what models answered out loud ("sigo en español").
        let mut msgs = vec![Message::user("hola")];
        apply_recency_anchor(&mut msgs);

        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].text_content().unwrap(), "hola");
    }

    #[test]
    fn test_recency_anchor_is_never_duplicated() {
        let mut msgs = vec![Message::user("hola"), Message::tool_response("call_1", "salida")];
        apply_recency_anchor(&mut msgs);
        apply_recency_anchor(&mut msgs);
        apply_recency_anchor(&mut msgs);

        assert_eq!(msgs.len(), 3);
    }

    #[test]
    fn test_recency_anchor_tells_the_model_not_to_announce_the_language() {
        let anchor = UNIVERSAL_RECENCY_LANGUAGE_ANCHOR.to_lowercase();
        assert!(anchor.contains("never mention this note"), "{anchor}");
        assert!(!anchor.contains("directive"), "{anchor}");
    }

    #[test]
    fn test_sanitize_heals_the_legacy_wording_too() {
        let payload = "alpha";
        let mut msgs = vec![
            Message::user("hola"),
            Message::system(LEGACY_RECENCY_LANGUAGE_ANCHOR),
            Message::tool_response("call_1", format!("{}\n\n{}", payload, LEGACY_RECENCY_LANGUAGE_ANCHOR)),
        ];
        sanitize_messages_recency_anchor(&mut msgs);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].text_content().unwrap(), payload);
    }

    #[test]
    fn test_recency_anchor_skipped_when_user_wrote_cjk() {
        let mut msgs = vec![
            Message::user("你好，请帮我检查代码"),
            Message::tool_response("call_1", "输出"),
        ];

        apply_recency_anchor(&mut msgs);

        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].role, "tool");
        assert_eq!(msgs[1].text_content().unwrap(), "输出");
    }

    #[test]
    fn test_sanitize_heals_anchor_spliced_into_tool_output() {
        // Exactly what the old build wrote to disk: anchor glued onto the tool result's tail.
        let payload = "alpha\nbeta\ngamma";
        let contaminated = format!("{}\n\n{}", payload, UNIVERSAL_RECENCY_LANGUAGE_ANCHOR);

        let mut msgs = vec![
            Message::user("analiza esto"),
            Message::tool_response("call_1", contaminated),
        ];

        sanitize_messages_recency_anchor(&mut msgs);

        assert_eq!(msgs[1].role, "tool");
        assert_eq!(msgs[1].text_content().unwrap(), payload);
    }

    #[test]
    fn test_sanitize_drops_standalone_anchor_message() {
        let mut msgs = vec![
            Message::user("hola"),
            recency_anchor_message(),
            Message::tool_response("call_1", "salida"),
        ];

        sanitize_messages_recency_anchor(&mut msgs);

        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[1].role, "tool");
    }

    #[test]
    fn test_sanitize_leaves_mid_text_mention_untouched() {
        // Prose that *quotes* the directive must survive: only the trailing splice is removed.
        let prose = format!("El ancla dice {} y eso es todo.", UNIVERSAL_RECENCY_LANGUAGE_ANCHOR);
        let mut msgs = vec![Message::assistant(prose.clone(), None)];

        sanitize_messages_recency_anchor(&mut msgs);

        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].text_content().unwrap(), prose);
    }

    #[test]
    fn test_sanitize_is_a_noop_on_clean_history() {
        let mut msgs = vec![
            Message::user("hola"),
            Message::tool_response("call_1", "salida limpia"),
        ];

        sanitize_messages_recency_anchor(&mut msgs);

        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].text_content().unwrap(), "salida limpia");
    }

    #[test]
    fn test_healed_history_gets_exactly_one_fresh_anchor() {
        // Full round trip: contaminated history in, clean tool output + a single anchor out.
        let payload = "contenido real";
        let contaminated = format!("{}\n\n{}", payload, UNIVERSAL_RECENCY_LANGUAGE_ANCHOR);
        let mut msgs = vec![
            Message::user("analiza esto"),
            Message::tool_response("call_1", contaminated),
            recency_anchor_message(),
        ];

        sanitize_messages_recency_anchor(&mut msgs);
        apply_recency_anchor(&mut msgs);

        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1].text_content().unwrap(), payload);
        assert_eq!(msgs[2].role, "system");
        assert!(msgs[2].text_content().unwrap().contains(RECENCY_ANCHOR_MARKER));
    }
}
