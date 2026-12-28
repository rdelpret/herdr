use super::*;

const TAB_SCROLL_BUTTON_WIDTH: u16 = 3;
const MIN_TAB_STRIP_WIDTH: u16 =
    MIN_TAB_WIDTH + NEW_TAB_WIDTH + TAB_SCROLL_BUTTON_WIDTH.saturating_mul(2);

pub(crate) fn render_tab_bar(
    buffer: &mut Buffer,
    area: Rect,
    snapshot: &ClientShellSnapshot,
    config: &ClientShellConfig,
    tab_scroll: &mut usize,
    reveal_focused_tab: &mut bool,
    tab_drag_insert_index: Option<usize>,
    hits: &mut ShellHitMap,
) {
    let palette = &config.palette;
    buffer.set_style(area, Style::default().bg(palette.panel_bg));
    let tabs = snapshot
        .tabs
        .iter()
        .filter(|tab| Some(tab.workspace_id.as_str()) == snapshot.focused_workspace_id.as_deref())
        .collect::<Vec<_>>();
    let desired_widths = tabs
        .iter()
        .map(|tab| {
            let label = shown_tab_label(snapshot, tab);
            display_width(&label).saturating_add(4).max(MIN_TAB_WIDTH)
        })
        .collect::<Vec<_>>();
    let content = tab_bar_content_area(snapshot, area);
    let mouse_chrome = config.mouse_capture;
    let new_tab_width = if mouse_chrome { NEW_TAB_WIDTH } else { 0 };
    let desired_total = desired_widths
        .iter()
        .copied()
        .fold(0_u16, u16::saturating_add)
        .saturating_add(tabs.len().saturating_sub(1).min(u16::MAX as usize) as u16)
        .saturating_add(new_tab_width);
    let overflow =
        desired_total > content.width && (!mouse_chrome || content.width >= MIN_TAB_STRIP_WIDTH);
    let available = if overflow && mouse_chrome {
        content
            .width
            .saturating_sub(NEW_TAB_WIDTH)
            .saturating_sub(TAB_SCROLL_BUTTON_WIDTH.saturating_mul(2))
    } else {
        content.width.saturating_sub(new_tab_width)
    };
    let max_scroll = max_tab_scroll(&desired_widths, available);
    if !overflow {
        *tab_scroll = 0;
    } else if *reveal_focused_tab {
        if let Some(focused) = tabs.iter().position(|tab| tab.focused) {
            *tab_scroll = centered_tab_scroll(focused, &desired_widths, available).min(max_scroll);
        }
    } else {
        *tab_scroll = (*tab_scroll).min(max_scroll);
    }
    *reveal_focused_tab = false;

    let mut x = content.x;
    let tab_right = if overflow && mouse_chrome {
        hits.tab_scroll_left = Rect::new(
            content.x,
            content.y,
            TAB_SCROLL_BUTTON_WIDTH.min(content.width),
            1,
        );
        put_text(
            buffer,
            hits.tab_scroll_left.x,
            content.y,
            hits.tab_scroll_left.width,
            " < ",
            Style::default()
                .fg(if *tab_scroll > 0 {
                    palette.overlay1
                } else {
                    palette.overlay0
                })
                .bg(palette.surface0),
        );
        x = hits.tab_scroll_left.right();
        content
            .right()
            .saturating_sub(NEW_TAB_WIDTH + TAB_SCROLL_BUTTON_WIDTH)
    } else {
        content.right().saturating_sub(new_tab_width)
    };

    let mut first_visible = None;
    let mut last_visible = None;
    for (index, tab) in tabs.iter().enumerate().skip(*tab_scroll) {
        let name = shown_tab_label(snapshot, tab);
        let desired = desired_widths[index];
        let remaining = tab_right.saturating_sub(x);
        let width = desired.min(remaining);
        if width == 0 {
            break;
        }
        let rect = Rect::new(x, area.y, width, 1);
        let style = if let Some(bg) = tab_token_color(snapshot, &tab.tab_id, TAB_BG_TOKEN) {
            // A pane in this tab colored it (pane metadata token `tab_bg`, optional `tab_fg`);
            // the focused tab takes `tab_focus_bg` instead when one is set.
            let fg = tab_token_color(snapshot, &tab.tab_id, TAB_FG_TOKEN)
                .unwrap_or_else(|| panel_contrast_fg(palette));
            if tab.focused {
                // The focused tab takes `tab_focus_bg` and `tab_focus_fg` when set; without a
                // focus text color it keeps the bar's dark text, which reads on any light tab.
                let bg = tab_token_color(snapshot, &tab.tab_id, TAB_FOCUS_BG_TOKEN).unwrap_or(bg);
                let fg = tab_token_color(snapshot, &tab.tab_id, TAB_FOCUS_FG_TOKEN)
                    .unwrap_or_else(|| panel_contrast_fg(palette));
                Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(fg).bg(bg)
            }
        } else if tab.focused {
            let base = Style::default()
                .fg(panel_contrast_fg(palette))
                .bg(palette.accent);
            if tab.custom_label {
                base.add_modifier(Modifier::BOLD)
            } else {
                base
            }
        } else if tab.custom_label {
            Style::default().fg(palette.overlay1).bg(palette.surface0)
        } else {
            Style::default().fg(palette.overlay0).bg(palette.surface0)
        };
        let padding = width.saturating_sub(display_width(&name));
        let left = padding / 2;
        let text = format!(
            "{empty:left$}{name}{empty:right_padding$}",
            empty = "",
            left = left as usize,
            right_padding = padding.saturating_sub(left) as usize,
        );
        put_text(buffer, rect.x, rect.y, rect.width, &text, style);
        // The prefix takes its own color (`tab_prefix_fg`), on the focused tab too unless it
        // has no focus text color of its own (then the prefix matches its dark text).
        let prefix_colored =
            !tab.focused || tab_token_color(snapshot, &tab.tab_id, TAB_FOCUS_FG_TOKEN).is_some();
        if prefix_colored && tab_prefix(snapshot, &tab.tab_id).is_some() {
            if let Some(color) = tab_token_color(snapshot, &tab.tab_id, TAB_PREFIX_FG_TOKEN) {
                if let Some(cell) = buffer.cell_mut((rect.x + left, rect.y)) {
                    if left < rect.width {
                        cell.set_fg(color);
                    }
                }
            }
        }
        hits.tabs.push((rect, tab.tab_id.clone()));
        first_visible.get_or_insert(index);
        last_visible = Some(index);
        x = x.saturating_add(width + 1);
        if width < desired {
            break;
        }
    }

    if overflow && mouse_chrome {
        hits.tab_scroll_right = Rect::new(tab_right, area.y, TAB_SCROLL_BUTTON_WIDTH, 1);
        let can_scroll_right = *tab_scroll < max_scroll;
        put_text(
            buffer,
            hits.tab_scroll_right.x,
            area.y,
            hits.tab_scroll_right.width,
            " > ",
            Style::default()
                .fg(if can_scroll_right {
                    palette.overlay1
                } else {
                    palette.overlay0
                })
                .bg(palette.surface0),
        );
        hits.new_tab = Rect::new(
            hits.tab_scroll_right.right(),
            area.y,
            content
                .right()
                .saturating_sub(hits.tab_scroll_right.right())
                .min(NEW_TAB_WIDTH),
            1,
        );
    } else if mouse_chrome {
        hits.new_tab = Rect::new(
            x.min(content.right()),
            area.y,
            content.right().saturating_sub(x).min(NEW_TAB_WIDTH),
            1,
        );
    }
    if mouse_chrome {
        put_text(
            buffer,
            hits.new_tab.x,
            area.y,
            hits.new_tab.width,
            " + ",
            Style::default().fg(palette.overlay1).bg(palette.panel_bg),
        );
    }

    if first_visible.is_some_and(|index| index > 0) {
        let ellipsis_x = if hits.tab_scroll_left.width > 0 {
            hits.tab_scroll_left.right()
        } else {
            content.x
        };
        put_text(
            buffer,
            ellipsis_x,
            area.y,
            u16::from(ellipsis_x < content.right()),
            "…",
            Style::default().fg(palette.overlay0),
        );
    }
    if last_visible.is_some_and(|index| index + 1 < tabs.len()) {
        let ellipsis_x = if hits.tab_scroll_right.width > 0 {
            hits.tab_scroll_right.x.saturating_sub(1)
        } else {
            content.right().saturating_sub(1)
        };
        put_text(
            buffer,
            ellipsis_x,
            area.y,
            u16::from(ellipsis_x >= content.x && ellipsis_x < content.right()),
            "…",
            Style::default().fg(palette.overlay0),
        );
    }

    if let Some(insert_index) = tab_drag_insert_index {
        if let Some(indicator_x) = tab_drop_indicator_x(hits, &tabs, insert_index) {
            put_text(
                buffer,
                indicator_x.min(content.right().saturating_sub(1)),
                area.y,
                1,
                "│",
                Style::default().fg(palette.accent),
            );
        }
    }
    render_tab_bar_status(buffer, area, snapshot, palette);
}

pub(crate) fn tab_bar_status_width(snapshot: &ClientShellSnapshot) -> u16 {
    let content = snapshot.tab_bar_right.iter().fold(0u16, |width, segment| {
        width.saturating_add(display_width(&segment.text))
    });
    let separators = snapshot.tab_bar_right.len().saturating_sub(1);
    content.saturating_add(
        display_width(&snapshot.tab_bar_right_separator)
            .saturating_mul(separators.min(u16::MAX as usize) as u16),
    )
}

fn tab_bar_status_area(snapshot: &ClientShellSnapshot, area: Rect) -> Option<Rect> {
    let width = tab_bar_status_width(snapshot);
    if width == 0 {
        return None;
    }
    let reserved = width.saturating_add(1);
    (area.width.saturating_sub(reserved) >= MIN_TAB_STRIP_WIDTH)
        .then(|| Rect::new(area.right().saturating_sub(width), area.y, width, 1))
}

fn tab_bar_content_area(snapshot: &ClientShellSnapshot, area: Rect) -> Rect {
    let reserved = tab_bar_status_area(snapshot, area)
        .map(|status| status.width.saturating_add(1))
        .unwrap_or(0);
    Rect {
        width: area.width.saturating_sub(reserved),
        ..area
    }
}

fn render_tab_bar_status(
    buffer: &mut Buffer,
    area: Rect,
    snapshot: &ClientShellSnapshot,
    palette: &Palette,
) {
    let Some(status) = tab_bar_status_area(snapshot, area) else {
        return;
    };
    let separator_width = display_width(&snapshot.tab_bar_right_separator);
    let mut x = status.x;
    for (index, segment) in snapshot.tab_bar_right.iter().enumerate() {
        if index > 0 && separator_width > 0 {
            put_text(
                buffer,
                x,
                area.y,
                separator_width,
                &snapshot.tab_bar_right_separator,
                Style::default().fg(palette.overlay0).bg(palette.panel_bg),
            );
            x = x.saturating_add(separator_width);
        }
        let width = display_width(&segment.text);
        let style = if segment.accent {
            Style::default()
                .fg(panel_contrast_fg(palette))
                .bg(palette.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.overlay1).bg(palette.panel_bg)
        };
        put_text(buffer, x, area.y, width, &segment.text, style);
        x = x.saturating_add(width);
    }
}

fn tab_drop_indicator_x(
    hits: &ShellHitMap,
    tabs: &[&ClientShellTab],
    insert_index: usize,
) -> Option<u16> {
    let visible = hits
        .tabs
        .iter()
        .filter_map(|(rect, tab_id)| {
            tabs.iter()
                .position(|tab| tab.tab_id == *tab_id)
                .map(|index| (index, *rect))
        })
        .collect::<Vec<_>>();
    let (first_index, first_rect) = *visible.first()?;
    let (last_index, last_rect) = *visible.last()?;
    if insert_index == 0 {
        return Some(if first_index == 0 {
            first_rect.x
        } else {
            hits.tab_scroll_left.right()
        });
    }
    if let Some((_, rect)) = visible.iter().find(|(index, _)| *index == insert_index) {
        return Some(rect.x.saturating_sub(1));
    }
    if insert_index >= tabs.len() {
        return Some(if last_index + 1 >= tabs.len() {
            last_rect.right()
        } else {
            hits.tab_scroll_right.x.saturating_sub(1)
        });
    }
    None
}

fn centered_tab_scroll(focused: usize, widths: &[u16], available: u16) -> usize {
    let mut best = focused;
    let mut best_distance = u16::MAX;
    for start in 0..=focused {
        let before = widths
            .iter()
            .copied()
            .enumerate()
            .skip(start)
            .take(focused.saturating_sub(start))
            .fold(0u16, |width, (_, tab)| width.saturating_add(tab + 1));
        if before >= available {
            continue;
        }
        let focused_width = widths[focused].min(available.saturating_sub(before));
        let center = before.saturating_mul(2).saturating_add(focused_width);
        let distance = center.abs_diff(available);
        if distance <= best_distance {
            best_distance = distance;
            best = start;
        }
    }
    best
}

fn max_tab_scroll(widths: &[u16], available: u16) -> usize {
    let Some((&last, preceding)) = widths.split_last() else {
        return 0;
    };
    let mut start = preceding.len();
    let mut used = u32::from(last);
    // Keep the longest fully visible suffix, not merely a sliver of the last tab.
    // An oversized last tab must still be reachable at the start of the strip.
    for width in preceding.iter().rev() {
        let required = used + 1 + u32::from(*width);
        if required > u32::from(available) {
            break;
        }
        used = required;
        start -= 1;
    }
    start
}

/// Pane metadata tokens that color the tab holding the pane: `#rgb` or `#rrggbb`.
const TAB_BG_TOKEN: &str = "tab_bg";
const TAB_FG_TOKEN: &str = "tab_fg";
const TAB_FOCUS_BG_TOKEN: &str = "tab_focus_bg";
const TAB_FOCUS_FG_TOKEN: &str = "tab_focus_fg";
/// A pane metadata token drawn before its tab's name (a spinner frame, say), and its color.
const TAB_PREFIX_TOKEN: &str = "tab_prefix";
const TAB_PREFIX_FG_TOKEN: &str = "tab_prefix_fg";

/// The color the first agent pane in `tab_id` reports under `token`, if it is a hex color.
fn tab_token_color(
    snapshot: &ClientShellSnapshot,
    tab_id: &str,
    token: &str,
) -> Option<ratatui::style::Color> {
    snapshot
        .agents
        .iter()
        .filter(|agent| agent.tab_id == tab_id)
        .flat_map(|agent| agent.tokens.iter())
        .find(|(name, value)| name == token && value.trim_start().starts_with('#'))
        .map(|(_, value)| crate::config::parse_color(value))
}

/// The tab's name as the bar shows it: after the `tab_prefix` a pane in the tab reports, if any.
fn shown_tab_label(snapshot: &ClientShellSnapshot, tab: &ClientShellTab) -> String {
    match tab_prefix(snapshot, &tab.tab_id) {
        Some(prefix) => format!("{prefix} {}", tab_label(tab)),
        None => tab_label(tab),
    }
}

fn tab_prefix<'a>(snapshot: &'a ClientShellSnapshot, tab_id: &str) -> Option<&'a str> {
    snapshot
        .agents
        .iter()
        .filter(|agent| agent.tab_id == tab_id)
        .flat_map(|agent| agent.tokens.iter())
        .find(|(name, value)| name == TAB_PREFIX_TOKEN && !value.trim().is_empty())
        .map(|(_, value)| value.trim())
}

fn tab_label(tab: &ClientShellTab) -> String {
    if tab.zoomed {
        format!("{} Z", tab.label)
    } else {
        tab.label.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        max_tab_scroll, shown_tab_label, tab_token_color, TAB_BG_TOKEN, TAB_FG_TOKEN,
        TAB_FOCUS_BG_TOKEN,
    };
    use crate::client::shell::tests::snapshot;
    use crate::protocol::ClientShellAgent;
    use ratatui::style::Color;

    fn agent(tab_id: &str, tokens: &[(&str, &str)]) -> ClientShellAgent {
        ClientShellAgent {
            pane_id: format!("{tab_id}_pane"),
            workspace_id: "w1".into(),
            tab_id: tab_id.into(),
            name: None,
            display_agent: None,
            agent: Some("claude".into()),
            title: None,
            terminal_title: None,
            terminal_title_stripped: None,
            agent_status: crate::api::schema::AgentStatus::Idle,
            state_change_seq: 0,
            state_labels: Vec::new(),
            tokens: tokens
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            focused: false,
        }
    }

    #[test]
    fn a_pane_token_colors_its_own_tab_only() {
        let mut snap = snapshot();
        snap.agents = vec![
            agent("t1", &[("dot", "x"), ("tab_bg", "#98c379")]),
            agent("t2", &[("tab_bg", "green"), ("tab_fg", "#123")]),
        ];
        assert_eq!(
            tab_token_color(&snap, "t1", TAB_BG_TOKEN),
            Some(Color::Rgb(0x98, 0xc3, 0x79))
        );
        assert_eq!(tab_token_color(&snap, "t1", TAB_FG_TOKEN), None);
        // Only hex colors count, so a stray token value never paints a tab.
        assert_eq!(tab_token_color(&snap, "t2", TAB_BG_TOKEN), None);
        assert_eq!(
            tab_token_color(&snap, "t2", TAB_FG_TOKEN),
            Some(Color::Rgb(0x11, 0x22, 0x33))
        );
        assert_eq!(tab_token_color(&snap, "t3", TAB_BG_TOKEN), None);
        assert_eq!(tab_token_color(&snap, "t1", TAB_FOCUS_BG_TOKEN), None);
    }

    #[test]
    fn a_tab_prefix_token_goes_before_the_tab_name() {
        let mut snap = snapshot();
        let mut tab = snap.tabs[0].clone();
        tab.tab_id = "t1".into();
        tab.label = "WAVE".into();
        tab.zoomed = false;
        snap.agents = vec![agent("t1", &[("tab_prefix", "⠋")])];
        assert_eq!(shown_tab_label(&snap, &tab), "⠋ WAVE");
        snap.agents = vec![agent("t1", &[("tab_prefix", " ")])];
        assert_eq!(shown_tab_label(&snap, &tab), "WAVE");
    }

    #[test]
    fn trailing_scroll_limit_accounts_for_full_widths_and_separators() {
        for (widths, available, expected) in [
            (&[][..], 0, 0),
            (&[8, 13][..], 0, 1),
            (&[8, 13][..], 1, 1),
            (&[8, 13][..], 12, 1),
            (&[8, 13][..], 21, 1),
            (&[8, 13][..], 22, 0),
            (&[8, 13][..], 30, 0),
            (&[8, u16::MAX][..], u16::MAX, 1),
        ] {
            assert_eq!(
                max_tab_scroll(widths, available),
                expected,
                "widths={widths:?}, available={available}"
            );
        }
    }
}
