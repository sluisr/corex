use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::Theme;

/// Solid, static satin-gray style for the geometric "C" emblem (see [`emblem`]).
fn chevron_style() -> Style {
    Style::default()
        .fg(Color::Rgb(155, 165, 178))
        .add_modifier(Modifier::BOLD)
}

fn chevron_style_for(theme: &Theme) -> Style {
    if theme.text_on_selected == Color::Black {
        Style::default().fg(theme.muted).add_modifier(Modifier::BOLD)
    } else {
        chevron_style()
    }
}

/// The two rows of the "C" emblem, in the glyphs this terminal draws as a solid shape.
///
/// `◢◤ / ◥◣` only join into one chevron where the terminal draws those shapes itself (kitty).
/// Taken from a font, they are small centred triangles with gaps between them (Alacritty,
/// Termux). Alacritty draws the sextants (U+1FB00-1FB3B) itself, and block quadrants
/// (U+2596-259F) fill the cell in practically every terminal and font.
pub fn emblem() -> (&'static str, &'static str) {
    static EMBLEM: std::sync::OnceLock<(&'static str, &'static str)> = std::sync::OnceLock::new();
    *EMBLEM.get_or_init(|| emblem_for(&outer_terminal_name()))
}

fn emblem_for(term: &str) -> (&'static str, &'static str) {
    if term.contains("kitty") {
        ("◢◤", "◥◣")
    } else if term.contains("alacritty") {
        ("🬵🬆", "🬊🬱")
    } else {
        ("▗▞▘", "▝▚▖")
    }
}

/// Name of the terminal on screen. Each terminal sets `$TERM` afresh, while `KITTY_WINDOW_ID`
/// and the like leak into terminals launched from it, so `$TERM` wins. Inside tmux `$TERM`
/// names tmux itself, so tmux is asked for the terminal of its client.
fn outer_terminal_name() -> String {
    let term = std::env::var("TERM").unwrap_or_default();
    if term.contains("kitty") || term.contains("alacritty") {
        return term;
    }
    if std::env::var_os("TMUX").is_some() {
        let client = std::process::Command::new("tmux")
            .args(["display-message", "-p", "#{client_termname}"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
        if let Ok(out) = client {
            let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if out.status.success() && !name.is_empty() {
                return name;
            }
        }
    } else if std::env::var_os("ALACRITTY_WINDOW_ID").is_some() {
        // Alacritty without its terminfo installed reports a generic `xterm-256color`.
        return "alacritty".to_string();
    }
    term
}

pub fn shorten_model_for_mobile(model: &str) -> String {
    if model.contains("claude-3-7-sonnet") {
        "Claude 3.7".to_string()
    } else if model.contains("claude-3-5-sonnet") {
        "Claude 3.5".to_string()
    } else if model.contains("claude-3-5-haiku") {
        "Claude Haiku".to_string()
    } else if model.contains("gemini-3.8-flash") {
        "Gemini 3.8F".to_string()
    } else if model.contains("gemini-3.5-flash-lite") {
        "Gemini 3.5FL".to_string()
    } else if model.contains("gemini-3.5-flash") {
        "Gemini 3.5F".to_string()
    } else if model.contains("gemini-flash-latest") {
        "Gemini Flash".to_string()
    } else if model.contains("gemini-2.5-flash") {
        "Gemini 2.5F".to_string()
    } else if model.contains("gemini-2.0-flash") {
        "Gemini 2.0F".to_string()
    } else if model.contains("gemini-1.5-pro") {
        "Gemini 1.5P".to_string()
    } else if model.contains("deepseek-flash") || model.contains("deepseek-v4.1-flash") {
        "DeepSeek Flash".to_string()
    } else if model.contains("deepseek-pro") || model.contains("deepseek-v4-pro") {
        "DeepSeek Pro".to_string()
    } else if model.contains("llama-3.3-70b") {
        "Llama 3.3".to_string()
    } else if model.contains("codestral") {
        "Codestral".to_string()
    } else if model.len() > 18 {
        format!("{}…", corex_core::types::safe_truncate_str(model, 16))
    } else {
        model.to_string()
    }
}

fn pack_segments(emblem: Span<'static>, segments: Vec<Vec<Span<'static>>>, sep: Color, width: usize) -> Vec<Line<'static>> {
    let seg_width = |seg: &[Span<'static>]| seg.iter().map(|s| s.width()).sum::<usize>();
    let mut lines = Vec::new();
    let mut current = vec![Span::raw("  "), emblem, Span::raw("  ")];
    let mut used = 2 + current[1].width() + 2;
    let mut empty = true;
    for seg in segments {
        let w = seg_width(&seg);
        if !empty && used + 3 + w > width {
            lines.push(Line::from(std::mem::take(&mut current)));
            current.push(Span::raw(" ".repeat(BANNER_TEXT_COLUMN)));
            used = BANNER_TEXT_COLUMN;
            empty = true;
        }
        if !empty {
            current.push(Span::styled(" · ", Style::default().fg(sep)));
            used += 3;
        }
        used += w;
        current.extend(seg);
        empty = false;
    }
    lines.push(Line::from(current));
    lines
}

pub const BANNER_TEXT_COLUMN: usize = 6;

pub const BANNER_MUTED: Color = Color::Rgb(120, 130, 142);

pub fn render_gradient_logo(
    version: &str,
    model: &str,
    authenticated: bool,
    local_mode: bool,
    update_notice: Option<&str>,
) -> Vec<Line<'static>> {
    render_gradient_logo_adaptive(version, model, authenticated, local_mode, update_notice, 120)
}

pub fn render_gradient_logo_adaptive(
    version: &str,
    model: &str,
    authenticated: bool,
    local_mode: bool,
    update_notice: Option<&str>,
    max_width: usize,
) -> Vec<Line<'static>> {
    render_gradient_logo_themed(
        version,
        model,
        authenticated,
        local_mode,
        update_notice,
        max_width,
        &Theme::dark(),
    )
}

pub fn render_gradient_logo_themed(
    version: &str,
    model: &str,
    authenticated: bool,
    local_mode: bool,
    update_notice: Option<&str>,
    max_width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();

    // Top padding line
    lines.push(Line::from(""));

    let cyan = theme.accent_cyan;
    let muted_gray = theme.muted;
    let sep_gray = theme.border_dim;

    let engine_mode = if local_mode { " (Local)" } else { "" };
    let is_compact = max_width < 65;

    let chevron = chevron_style_for(theme);
    let (emblem_top, emblem_bottom) = emblem();

    let muted = Style::default().fg(muted_gray);
    let local_tag = || Span::styled(engine_mode, Style::default().fg(theme.success));
    let title = vec![
        Span::styled("Corex", Style::default().fg(Color::Reset).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" v{}", version), muted),
    ];
    lines.extend(pack_segments(
        Span::styled(emblem_top, chevron),
        vec![title, vec![Span::styled("sluisr", muted)]],
        sep_gray,
        max_width,
    ));

    let shown_model = if is_compact { shorten_model_for_mobile(model) } else { model.to_string() };
    let mut model_seg = vec![Span::styled(shown_model, Style::default().fg(cyan))];
    if local_mode {
        model_seg.push(local_tag());
    }
    let mut segments = vec![model_seg, vec![Span::styled("/help", muted)], vec![Span::styled("/model", muted)]];
    if !authenticated && !local_mode {
        segments.push(vec![Span::styled(if is_compact { "/key" } else { "/key to connect" }, muted)]);
    }
    lines.extend(pack_segments(Span::styled(emblem_bottom, chevron), segments, sep_gray, max_width));

    // Optional: Update notice
    if let Some(newer) = update_notice {
        if is_compact {
            lines.push(Line::from(vec![
                Span::styled("  Update: ", Style::default().fg(theme.warning).add_modifier(Modifier::BOLD)),
                Span::styled(format!("v{} → v{} ", version, newer), Style::default().fg(cyan).add_modifier(Modifier::BOLD)),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::styled("  Update available: ", Style::default().fg(theme.warning).add_modifier(Modifier::BOLD)),
                Span::styled(format!("v{} → v{} ", version, newer), Style::default().fg(cyan).add_modifier(Modifier::BOLD)),
                Span::styled("(run 'cx update' or update your terminal)", Style::default().fg(muted_gray)),
            ]));
        }
    }

    // Bottom padding line for clean breathing room above chat feed
    lines.push(Line::from(""));

    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chevron_style_is_solid_satin_gray() {
        assert_eq!(chevron_style().fg, Some(Color::Rgb(155, 165, 178)));
    }

    #[test]
    fn test_render_gradient_logo_no_bullet() {
        let lines = render_gradient_logo("0.2.0", "deepseek-flash", false, false, None);
        let full_text: String = lines.iter().flat_map(|l| l.spans.iter().map(|s| s.content.as_ref())).collect();
        
        // Assert no bullet glyphs like ● or ✦ at startup
        assert!(!full_text.contains('●'));
        assert!(!full_text.contains('✦'));
        assert!(full_text.contains("Corex"));
        assert!(full_text.contains("v0.2.0"));
        assert!(full_text.contains("deepseek-flash"));
        assert!(full_text.contains("/help"));
        assert!(full_text.contains("/model"));
        let (top, bottom) = emblem();
        assert!(full_text.contains(top));
        assert!(full_text.contains(bottom));
    }

    #[test]
    fn test_emblem_matches_what_the_terminal_draws() {
        // kitty draws the wedges itself; Alacritty draws sextants; quadrants fill any cell.
        assert_eq!(emblem_for("xterm-kitty"), ("◢◤", "◥◣"));
        assert_eq!(emblem_for("alacritty"), ("🬵🬆", "🬊🬱"));
        assert_eq!(emblem_for("xterm-256color"), ("▗▞▘", "▝▚▖"));
        assert_eq!(emblem_for(""), ("▗▞▘", "▝▚▖"));
    }
}
