//! Fullscreen session view: 1-row header, body, 1-row footer.
//!
//! The body is the live PTY grid, drawn by `parser::draw_screen` — including
//! while connecting, so the real ssh handshake (`ssh -v`) is shown verbatim
//! with nothing fabricated. Header / footer take their styles from the
//! runtime theme's `components.header.*` and `components.session.*` roles;
//! the grid itself is the host's own output and is never recoloured.

use std::time::{Duration, Instant};

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;

use crate::app::App;
use crate::config::{KeyAction, KeybindsConfig};
use crate::session::{Session, SessionMeta, SessionPhase};
use crate::theme::catalog::{ColorRole, PaintRole, StyleRole};
use crate::theme::model::ResolvedTheme;

/// The session view's three bands: 1-row header, body, 1-row footer.
fn session_chunks(frame_area: Rect) -> std::rc::Rc<[Rect]> {
    Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(frame_area)
}

/// The rectangle the remote PTY grid occupies in a full-screen session frame.
///
/// The single source of the protected geometry: this renderer draws the
/// grid into it, and `crate::tui`'s app-background pass excludes
/// exactly it. Two independently derived rects is how a one-cell drift ships,
/// and one drifted cell means a theme colour written over the host's own
/// output — which is why it goes through the real layout instead of the
/// `y + 1 / height - 2` arithmetic it used to: the two part company on a
/// terminal too short for all three bands, and one of them is not the viewport.
///
/// It is also what the tab-switch slide moves, so the region that slide clears
/// and blits is the region the PTY renderer owns, at every terminal size.
pub(crate) fn remote_pty_rect(frame_area: Rect) -> Rect {
    session_chunks(frame_area)[1]
}

/// Whether frame cell `(column, row)` shows a cell of a `(rows, cols)` grid
/// drawn in `pane`, rather than SSHub's header, footer or a split separator.
/// The grid can be taller or wider than the pane (it is floored at 2x2, and a
/// session out of view keeps its last size), so its size alone does not say.
pub(crate) fn pane_shows_cell(
    pane: Rect,
    (column, row): (u16, u16),
    (rows, cols): (u16, u16),
) -> bool {
    let shown = Rect::new(pane.x, pane.y, pane.width.min(cols), pane.height.min(rows));
    shown.contains(ratatui::layout::Position::new(column, row))
}

/// The grid a pane of `rect` shows: its own size, floored at the vt100 2x2.
pub(crate) fn grid_of(rect: Rect) -> (u16, u16) {
    crate::session::floor_grid((rect.height, rect.width))
}

/// Whether this frame actually shows the remote grid.
///
/// The connecting spinner and the failure screen occupy the same rect but are
/// SSHub's own chrome, so a theme may paint them. Shared with the exclusion
/// pass for the same reason as [`remote_pty_rect`]: the *decision* must not be
/// duplicated either.
pub(crate) fn shows_remote_pty(session: &Session) -> bool {
    match &session.phase {
        SessionPhase::Connecting { .. } => false,
        SessionPhase::Exited { .. } => session.is_connected(),
        SessionPhase::Running { .. } => true,
    }
}

/// Every rect of this frame that shows a remote grid: one in the classic view,
/// one per pane holding a live grid in a split view. The theme passes protect
/// exactly these, from the same geometry the renderer draws with.
pub(crate) fn remote_pty_rects(app: &App, frame_area: Rect) -> Vec<Rect> {
    app.pane_views(frame_area)
        .into_iter()
        .filter(|v| {
            v.session
                .and_then(|i| app.sessions.get(i))
                .is_some_and(shows_remote_pty)
        })
        .map(|v| v.rect)
        .collect()
}

pub fn render(frame: &mut Frame, app: &App) {
    let session = app.active_session();
    // A split view can be on screen with its focused pane empty; the classic
    // view always shows a session.
    if session.is_none() && app.panes.is_none() {
        return;
    }
    let theme = app.theme();

    let chunks = session_chunks(frame.area());

    render_header(frame, chunks[0], session, app, theme);
    // The ghost is computed once per frame and shared: the footer names its
    // keys only while it is visible, and the body paints it. Computing it
    // here (rather than inside each callee) keeps the two in agreement.
    let ghost = app.ghost_match();
    let zoomed = app.panes.as_ref().is_some_and(|p| p.zoomed);
    match session {
        Some(session) => render_footer(
            frame,
            chunks[2],
            session,
            theme,
            FooterOpts {
                ghost_visible: ghost.is_some(),
                zoomed,
                share_key: app.config.keybinds.primary(KeyAction::SessionShareNet),
            },
        ),
        None => render_empty_pane_footer(frame, chunks[2], &app.config.keybinds, theme),
    }

    let views = app.pane_views(frame.area());
    render_pane_rules(frame, app, &views, theme);
    for view in views {
        let Some(pane_session) = view.session.and_then(|i| app.sessions.get(i)) else {
            render_empty_pane(frame, view.rect, &app.config.keybinds, theme, view.focused);
            continue;
        };
        // The ghost and the cursor belong to the pane that takes the keys.
        let ghost = ghost.as_ref().filter(|_| view.focused);
        render_body(
            frame,
            view.rect,
            pane_session,
            &app.config.keybinds,
            theme,
            ghost,
            view.focused,
        );
        // Transient "copied" toast in the pane's bottom-right corner.
        if let Some((msg, at)) = &pane_session.copy_notice {
            if at.elapsed() < Duration::from_millis(3500) {
                render_copy_toast(frame, view.rect, msg, theme);
            }
        }
    }
}

/// The one-cell rules between split panes, in `session.border`. The stretch of
/// rule along the focused pane takes the focus indicator role instead, so the
/// focus reads at a glance even where the panes' own output looks alike.
fn render_pane_rules(
    frame: &mut Frame,
    app: &App,
    views: &[crate::app::panes::PaneView],
    theme: &ResolvedTheme,
) {
    let rules = app.pane_rules(frame.area());
    let Some(focused) = views.iter().find(|v| v.focused).map(|v| v.rect) else {
        return;
    };
    // Every cell touching the focused pane, the corners included.
    let around = Rect::new(
        focused.x.saturating_sub(1),
        focused.y.saturating_sub(1),
        focused.width.saturating_add(2),
        focused.height.saturating_add(2),
    );
    let focus_style = theme.style(StyleRole::FocusIndicator);
    let buf = frame.buffer_mut();
    for rule in rules {
        let style = Style::default().fg(crate::tui::blit::line_color(
            theme,
            PaintRole::SessionBorder,
            rule,
        ));
        let glyph = if rule.width == 1 && rule.height > 1 {
            "\u{2502}"
        } else {
            "\u{2500}"
        };
        for y in rule.top()..rule.bottom() {
            for x in rule.left()..rule.right() {
                let at = ratatui::layout::Position::new(x, y);
                if let Some(cell) = buf.cell_mut(at) {
                    cell.set_symbol(glyph);
                    cell.set_style(if around.contains(at) {
                        focus_style
                    } else {
                        style
                    });
                }
            }
        }
    }
}

/// An empty pane of a split view: what it is and how to fill it. SSHub's own
/// chrome, so the theme backs it like any other surface.
fn render_empty_pane(
    frame: &mut Frame,
    area: Rect,
    keybinds: &KeybindsConfig,
    theme: &ResolvedTheme,
    focused: bool,
) {
    let mute = theme.style(StyleRole::TextMuted);
    let title = if focused {
        theme.style(StyleRole::FocusIndicator)
    } else {
        mute
    };
    let mut lines = vec![Line::from(Span::styled("empty pane", title))];
    for (action, what) in [
        (KeyAction::SessionSwitcher, "show an open session here"),
        (KeyAction::SessionNewTab, "open a new session here"),
        (KeyAction::PaneClose, "close this pane"),
    ] {
        let key = keybinds.primary(action);
        if !key.is_empty() {
            lines.push(Line::from(Span::styled(format!("{key}  {what}"), mute)));
        }
    }
    let height = (lines.len() as u16).min(area.height);
    let top = area.y + area.height.saturating_sub(height) / 2;
    frame.render_widget(
        Paragraph::new(lines).alignment(ratatui::layout::Alignment::Center),
        Rect::new(area.x, top, area.width, height),
    );
}

/// Footer for a focused empty pane: no session, so no stats to show.
fn render_empty_pane_footer(
    frame: &mut Frame,
    area: Rect,
    keybinds: &KeybindsConfig,
    theme: &ResolvedTheme,
) {
    let mute = theme.style(StyleRole::TextMuted);
    let line = Line::from(vec![
        Span::raw(" "),
        Span::styled(
            format!(
                "empty pane \u{b7} {} pick a session \u{b7} {} next pane",
                keybinds.primary(KeyAction::SessionSwitcher),
                keybinds.primary(KeyAction::PaneFocusNext),
            ),
            mute,
        ),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

/// Small self-dismissing toast (e.g. "✓ copied N chars") in the corner of the
/// session body. The event loop keeps redrawing, so the time check hides it.
fn render_copy_toast(frame: &mut Frame, body: Rect, msg: &str, theme: &ResolvedTheme) {
    let text = format!(" \u{2713} {msg} ");
    let w = (text.chars().count() as u16 + 2).min(body.width);
    let h = 3u16.min(body.height);
    if w == 0 || h == 0 {
        return;
    }
    let x = body.x + body.width.saturating_sub(w + 1);
    let y = body.y + body.height.saturating_sub(h);
    let rect = Rect::new(x, y, w, h);
    frame.render_widget(Clear, rect);
    // The toast sits *inside* the PTY viewport, so its frame takes the solid
    // colour of `session.border` and no gradient post-pass: the ring painter
    // takes no exclusions, and a rect overlapping the viewport is exactly what
    // it must never be handed.
    let border = theme.paint_color_at(PaintRole::SessionBorder, rect, rect.x, rect.y);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            text,
            Style::default().fg(theme.color(ColorRole::StatusSuccess)),
        )))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(border)),
        ),
        rect,
    );
}

// ── Header ───────────────────────────────────────────────────

fn render_header(
    frame: &mut Frame,
    area: Rect,
    session: Option<&Session>,
    app: &App,
    theme: &ResolvedTheme,
) {
    let active = theme.style(StyleRole::HeaderSessionActive);
    let inactive = theme.style(StyleRole::HeaderSessionInactive);
    let muted = theme.style(StyleRole::TextMuted);
    let mut spans: Vec<Span<'static>> = vec![
        Span::raw(" "),
        Span::styled(" SSHub ", theme.style(StyleRole::HeaderBrand)),
        Span::raw("  "),
    ];

    // Column each tab's label starts at, filled while the strip is built, so
    // the highlight can travel between them (#35).
    let mut tab_spans: Vec<(u16, u16)> = Vec::new();
    let travel = highlight_travel(app);
    if app.sessions.len() > 1 || app.panes.is_some() {
        // Multi-tab header: compact tab strip in place of the verbose
        // connection summary. Active tab is reversed; others are mute.
        let active_idx = app.active_session;
        // In a split view a dot marks every session the layout shows. It takes
        // the label's leading space, so the strip never shifts.
        let shown: Vec<usize> = app
            .panes
            .as_ref()
            .map(|p| {
                p.tree
                    .leaves()
                    .into_iter()
                    .filter_map(|id| app.sessions.iter().position(|s| Some(s.id) == *id))
                    .collect()
            })
            .unwrap_or_default();
        // The highlight is painted afterwards, over the interpolated rect, so
        // every label goes down mute here and the moving bar decides which one
        // reads as active.
        let mut col: u16 = area.x + spans.iter().map(span_cols).sum::<u16>();
        for (i, s) in app.sessions.iter().enumerate() {
            let mark = if shown.contains(&i) { '\u{2022}' } else { ' ' };
            let label = format!("{mark}{} {} ", i + 1, s.display_name);
            let w = label.chars().count() as u16;
            tab_spans.push((col, w));
            col += w + 1;
            let style = if Some(i) == active_idx && travel.is_none() {
                active
            } else {
                inactive
            };
            spans.push(Span::styled(label, style));
            spans.push(Span::raw(" "));
        }
    } else if let Some(session) = session {
        // Single-tab header — full connection detail.
        let color = |role| Style::default().fg(theme.color(role));
        let (status_label, status_style) = match &session.phase {
            SessionPhase::Exited { .. } => ("● exited", color(ColorRole::SessionExited)),
            // Only claim "connected" once ssh has genuinely reached the remote.
            // The connect screen may be shown live before that (or revealed by
            // the timeout fail-open), in which case we're still "connecting".
            _ if session.is_connected() => ("● connected", color(ColorRole::StatusSuccess)),
            _ => ("● connecting", color(ColorRole::SessionConnecting)),
        };
        spans.push(Span::styled(status_label, status_style));
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            connection_label(&session.meta, &session.display_name),
            muted,
        ));

        if let Some((prefix, value, is_jump)) = via_label(&session.meta) {
            spans.push(Span::raw("   "));
            spans.push(Span::styled(prefix, muted));
            spans.push(Span::styled(
                value,
                if is_jump {
                    color(ColorRole::StatusWarning)
                } else {
                    muted
                },
            ));
        }
        if let Some(t) = tunnel_summary(app, &session.meta) {
            spans.push(Span::raw("   "));
            spans.push(Span::styled("tunnels: ", muted));
            // No `Style` role resolves to the highlight slot on its own, and
            // this value has always been the brightest text in the row.
            spans.push(Span::styled(
                t,
                Style::default().fg(theme.semantic().text_highlight),
            ));
        }
    }

    // Right-side hints for tab management (from user keybind config).
    let hint_text = app.config.keybinds.session_header_hints(
        app.sessions.len() > 1,
        app.panes.is_some(),
        app.panes.as_ref().is_none_or(|p| p.can_split()),
    );
    let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    let pad = (area.width as usize).saturating_sub(used + hint_text.chars().count() + 1);
    spans.push(Span::raw(" ".repeat(pad)));
    spans.push(Span::styled(hint_text, muted));

    frame.render_widget(Paragraph::new(Line::from(spans)), area);

    // Slide the active-tab highlight from the tab being left to the new one, so
    // the strip stays put and only the bar under it moves (#35).
    if let Some(p) = travel {
        let from = app
            .session_tab_switch
            .map(|sw| sw.from.min(tab_spans.len().saturating_sub(1)))
            .unwrap_or(0);
        let to = app.active_session.unwrap_or(0);
        if let (Some(&(fx, fw)), Some(&(tx, tw))) = (tab_spans.get(from), tab_spans.get(to)) {
            let e = crate::tui::tween::ease_in_out(p);
            let x = lerp_u16(fx, tx, e);
            let w = lerp_u16(fw, tw, e);
            let buf = frame.buffer_mut();
            for cx in x..x.saturating_add(w).min(area.x + area.width) {
                if let Some(cell) = buf.cell_mut((cx, area.y)) {
                    cell.set_style(active);
                }
            }
        }
    }
}

/// Progress of the tab-highlight travel, or `None` when it is at rest (which
/// is also when the active label paints itself highlighted).
///
/// Shared with the dashboard session strip, which mirrors the same travel, so
/// both surfaces agree on when the highlight is moving.
pub(crate) fn highlight_travel(app: &App) -> Option<f32> {
    if !app.motion_enabled() {
        return None;
    }
    let sw = app.session_tab_switch?;
    let p = crate::tui::tween::progress(sw.at, crate::tui::TAB_ANIM, std::time::Instant::now());
    (p < 1.0).then_some(p)
}

/// Display columns a span occupies.
fn span_cols(span: &Span<'static>) -> u16 {
    span.content.chars().count() as u16
}

pub(crate) fn lerp_u16(a: u16, b: u16, t: f32) -> u16 {
    (a as f32 + (b as f32 - a as f32) * t).round().max(0.0) as u16
}

fn connection_label(meta: &SessionMeta, display_name: &str) -> String {
    let user = meta.user.clone().unwrap_or_default();
    let host = meta
        .address
        .clone()
        .unwrap_or_else(|| display_name.to_string());
    let port = meta.port.unwrap_or(22);
    if user.is_empty() {
        format!("{host}:{port}")
    } else {
        format!("{user}@{host}:{port}")
    }
}

/// Returns (prefix, value, is_jump) for the "via X" header segment.
fn via_label(meta: &SessionMeta) -> Option<(&'static str, String, bool)> {
    match &meta.proxy_jump {
        Some(jump) if !jump.is_empty() => Some(("via ", jump.clone(), true)),
        _ => Some(("via ", "direct".to_string(), false)),
    }
}

/// Summarise tunnels active for this host, e.g. `L 5432`. Returns None when
/// there are none.
fn tunnel_summary(app: &App, meta: &SessionMeta) -> Option<String> {
    let host_id = meta.host_id?.row_id();
    let parts: Vec<String> = app
        .tunnels
        .iter()
        .filter(|t| t.host_id == Some(host_id))
        .map(|t| {
            let dir = match t.tunnel_type {
                crate::store::TunnelType::Local => "L",
                crate::store::TunnelType::Remote => "R",
                crate::store::TunnelType::Dynamic => "D",
            };
            format!("{dir} {}", t.local_port)
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

fn render_body(
    frame: &mut Frame,
    area: Rect,
    session: &Session,
    keybinds: &KeybindsConfig,
    theme: &ResolvedTheme,
    ghost: Option<&crate::app::ghost::GhostMatch>,
    cursor: bool,
) {
    // While connecting, ssh's verbose `-v` handshake is siphoned off the PTY
    // (via a side FIFO) into `debug_log`, so the grid stays clean. Show a
    // spinner + a dim tail of that log instead of the raw firehose; the user
    // can expand the full log on demand. Once the shell reveals we switch to
    // the live PTY grid, which now carries only the post-auth banner + prompt.
    if !shows_remote_pty(session) {
        if let SessionPhase::Connecting { started_at } = &session.phase {
            render_connecting(frame, area, session, keybinds, started_at.elapsed(), theme);
        } else {
            // Exited before ever reaching a shell (e.g. unreachable host, auth
            // refused): the PTY grid is blank, so show a failure marker + a
            // plain-language reason with the debug tail underneath.
            render_failure(frame, area, session, theme);
        }
        return;
    }
    // Mid-frame under synchronized output (DEC 2026): show the last complete
    // frame instead. Only the pane is held; chrome around it draws as usual.
    // Selection and ghost text paint over the live grid, so they force live.
    let live_only = session.selection.is_some() || ghost.is_some();
    if let Some(held) = session.parser.held_frame(Instant::now(), live_only) {
        frame.render_widget(Clear, area);
        let buf = frame.buffer_mut();
        for y in 0..held.area.height.min(area.height) {
            for x in 0..held.area.width.min(area.width) {
                buf[(area.x + x, area.y + y)] = held[(x, y)].clone();
            }
        }
        return;
    }
    // Only the pane that takes the keys shows a cursor: in a split view the
    // others would otherwise each draw one, and the eye cannot tell which.
    super::parser::draw_screen(session.parser.screen(), area, frame.buffer_mut(), cursor);

    // Overlay the in-app text selection by reversing the selected cells. Done
    // as a post-pass over the buffer so it survives every repaint (unlike the
    // outer terminal's native selection, which a redraw wipes).
    if let Some(sel) = session.selection {
        let (rows, cols) = session.parser.size();
        let buf = frame.buffer_mut();
        for r in 0..rows.min(area.height) {
            for c in 0..cols.min(area.width) {
                if sel.contains(r, c) {
                    let x = area.x + c;
                    let y = area.y + r;
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        cell.modifier.toggle(Modifier::REVERSED);
                    }
                }
            }
        }
    }
    // Ghost completion: kitty-style inline suffix after the grid cursor.
    // Same post-pass shape as the selection above (buffer cells only), so it
    // survives repaints without ever touching the parser, the PTY, or the
    // remote. `ghost_match` already gated on live session, primary screen,
    // no scrollback and no selection; painting additionally needs the grid.
    if let Some(ghost) = ghost {
        paint_ghost(frame.buffer_mut(), area, session, &ghost.shown, theme);
    }
}

/// Paint `suffix` into buffer cells starting at the grid cursor, wrapping
/// within `area` and clipping at its edge.
///
/// Buffer cells only: the parser, the PTY and the remote are never touched
/// here (pinned by test: a full render performs zero PTY writes). Only the
/// symbol and the foreground are written — every background is left alone,
/// so the theme ground and reverse-video cells survive underneath.
pub(crate) fn paint_ghost(
    buf: &mut ratatui::buffer::Buffer,
    area: Rect,
    session: &Session,
    suffix: &str,
    theme: &ResolvedTheme,
) {
    // The first line only, and never a newline into the grid: `shown` already
    // carries this contract, but paint is the last line of defence.
    let first = suffix.split(['\n', '\r']).next().unwrap_or("");
    if first.is_empty() {
        return;
    }
    let (rows, cols) = session.parser.size();
    let width = cols.min(area.width);
    let height = rows.min(area.height);
    if width == 0 || height == 0 {
        return;
    }
    let (cur_row, cur_col) = session.parser.screen().cursor_position();
    // vt100 parks the cursor one column past the right margin once a char
    // lands in the last cell (pending wrap, resolved by the next char): the
    // ghost starts at the head of the next row, like the shell's own echo.
    // The same arm covers a grid cursor past a narrower viewport.
    let (mut r, mut c) = if cur_col >= width {
        (cur_row.saturating_add(1), 0)
    } else {
        (cur_row, cur_col)
    };
    if r >= height {
        return;
    }
    let fg = theme.style(StyleRole::TextDim).fg;
    for ch in first.chars() {
        if c >= width {
            c = 0;
            r = r.saturating_add(1);
            if r >= height {
                return;
            }
        }
        if let Some(cell) = buf.cell_mut((area.x + c, area.y + r)) {
            cell.set_symbol(&ch.to_string());
            if let Some(fg) = fg {
                cell.set_fg(fg);
            }
        }
        c = c.saturating_add(1);
    }
}

/// Shared connect-screen layout: `center` lines centered in the upper band,
/// the dim `-v` debug tail filling a bottom band. Used by both the connecting
/// spinner and the failure screen so they line up visually.
fn render_centered_and_tail(
    frame: &mut Frame,
    area: Rect,
    session: &Session,
    center: Vec<Line<'static>>,
    theme: &ResolvedTheme,
) {
    let dim = theme.style(StyleRole::SessionDebugTail);

    fill_session_background(frame, area, theme);

    let tail_h = area.height.saturating_sub(1).min(DEBUG_TAIL_MAX);
    let top_h = area.height - tail_h;
    let top_area = Rect::new(area.x, area.y, area.width, top_h);
    let tail_area = Rect::new(area.x, area.y + top_h, area.width, tail_h);

    // The rule between the centred block and the debug tail is the only chrome
    // these two screens own, and it is what `session.border` styles. Drawn on
    // the tail's top row so the layout above it is untouched.
    if tail_h >= 1 {
        render_session_rule(frame, Rect::new(area.x, tail_area.y, area.width, 1), theme);
    }

    if top_h >= 1 {
        let pad_top = top_h.saturating_sub(center.len() as u16) / 2;
        let centered = Rect::new(
            top_area.x,
            top_area.y + pad_top,
            top_area.width,
            top_h - pad_top,
        );
        frame.render_widget(
            Paragraph::new(center).alignment(ratatui::layout::Alignment::Center),
            centered,
        );
    }

    if tail_h >= 2 {
        let log_area = Rect::new(tail_area.x, tail_area.y + 1, tail_area.width, tail_h - 1);
        let rows = log_area.height as usize;
        let all: Vec<&str> = session.debug_log().lines().collect();
        let start = all.len().saturating_sub(rows);
        let lines: Vec<Line> = all[start..]
            .iter()
            .map(|l| Line::from(Span::styled(truncate(l, area.width as usize), dim)))
            .collect();
        frame.render_widget(Paragraph::new(lines), log_area);
    }
}

/// The height the `-v` debug tail claims at the bottom of a connect screen,
/// including its `session.border` rule.
const DEBUG_TAIL_MAX: u16 = 8;

/// Lay `session.background` down under a screen SSHub draws entirely itself.
///
/// Both connect screens write text only, so without this fill their body would
/// inherit whatever `app.background` painted and `session.background` would
/// never reach a cell. Neither screen hosts a PTY grid (`shows_remote_pty` is
/// false in both `Connecting` and `Exited`), so filling the whole body cannot
/// recolour remote output. Goes through `fill_paint`, so a gradient background
/// is sampled per cell instead of flattened.
fn fill_session_background(frame: &mut Frame, area: Rect, theme: &ResolvedTheme) {
    crate::tui::blit::fill_paint(
        frame.buffer_mut(),
        area,
        theme,
        PaintRole::SessionBackground,
    );
}

/// A one-row horizontal rule in `session.border`.
///
/// Solid roles are written straight into the cells; a gradient role is drawn
/// solid first and then recoloured by `paint_gradient_line`, which is the same
/// solid-then-gradient order the panel frames use. The rule never overlaps the
/// remote PTY viewport: it exists only on the connecting and failure screens,
/// neither of which shows one.
fn render_session_rule(frame: &mut Frame, area: Rect, theme: &ResolvedTheme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let buf = frame.buffer_mut();
    let color = crate::tui::blit::line_color(theme, PaintRole::SessionBorder, area);
    buf.set_string(
        area.x,
        area.y,
        "\u{2500}".repeat(area.width as usize),
        Style::default().fg(color),
    );
    if let Some(gradient) = theme.paint_gradient(PaintRole::SessionBorder) {
        crate::theme::gradient::paint_gradient_line(
            buf,
            area,
            gradient,
            crate::theme::gradient::PaintChannel::Foreground,
            crate::theme::gradient::CellSelection::All,
        );
    }
}

/// Failure screen: a red ✗, the plain-language reason, and a dismiss hint.
fn render_failure(frame: &mut Frame, area: Rect, session: &Session, theme: &ResolvedTheme) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let red = Style::default().fg(theme.color(ColorRole::SessionExited));
    let mute = theme.style(StyleRole::TextMuted);
    let dim = theme.style(StyleRole::SessionDebugTail);
    let text = theme.style(StyleRole::TextPrimary);
    let host = session
        .meta
        .address
        .clone()
        .unwrap_or_else(|| session.display_name.clone());

    let mut center = vec![
        Line::from(Span::styled(
            "\u{2717}",
            red.add_modifier(ratatui::style::Modifier::BOLD),
        )),
        Line::raw(""),
        Line::from(vec![
            Span::styled("couldn't connect to ", mute),
            Span::styled(host, theme.style(StyleRole::SessionTitle)),
        ]),
        Line::raw(""),
        Line::from(Span::styled(session.failure_reason(), text)),
        Line::raw(""),
    ];

    center.push(Line::from(Span::styled("press any key to close", dim)));
    render_centered_and_tail(frame, area, session, center, theme);
}

/// Render the whole captured `-v` debug log, bottom-anchored and dimmed.
fn render_full_debug_log(frame: &mut Frame, area: Rect, session: &Session, theme: &ResolvedTheme) {
    let dim = theme.style(StyleRole::SessionDebugTail);
    let lines: Vec<Line> = session
        .debug_log()
        .lines()
        .map(|l| Line::from(Span::styled(l.to_string(), dim)))
        .collect();
    let total = lines.len() as u16;
    let scroll = total.saturating_sub(area.height);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), area);
}

fn render_connecting(
    frame: &mut Frame,
    area: Rect,
    session: &Session,
    keybinds: &KeybindsConfig,
    elapsed: std::time::Duration,
    theme: &ResolvedTheme,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let dim = theme.style(StyleRole::SessionDebugTail);
    let mute = theme.style(StyleRole::TextMuted);

    // Expanded: hand the whole body to the raw debug log, bottom-anchored.
    // It returns before `render_centered_and_tail`, so it needs the session
    // background laid down here — it is just as much SSHub-owned chrome.
    if session.debug_expanded() {
        fill_session_background(frame, area, theme);
        render_full_debug_log(frame, area, session, theme);
        return;
    }

    let host = session
        .meta
        .address
        .clone()
        .unwrap_or_else(|| session.display_name.clone());
    let secs = elapsed.as_secs();
    let toggle = keybinds.primary(KeyAction::SessionToggleLog);
    let cancel = keybinds.primary(KeyAction::SessionCancel);
    let mut hint = format!("elapsed {secs}s");
    if !toggle.is_empty() {
        hint.push_str(&format!("  ·  {toggle} expand log"));
    }
    if !cancel.is_empty() {
        hint.push_str(&format!("  ·  {cancel} cancel"));
    }
    let mut center = vec![
        Line::from(vec![
            Span::styled(
                crate::tui::tween::spinner_frame(elapsed),
                Style::default().fg(theme.color(ColorRole::SessionConnecting)),
            ),
            Span::raw("  "),
            Span::styled("connecting to ", mute),
            Span::styled(host, theme.style(StyleRole::SessionTitle)),
        ]),
        Line::raw(""),
        Line::from(Span::styled(hint, dim)),
    ];
    if let Some(fp) = session.host_key_fingerprint().map(str::to_string) {
        center.insert(
            1,
            Line::from(vec![
                Span::styled("host key  ", mute),
                Span::styled(
                    fp,
                    Style::default().fg(theme.color(ColorRole::StatusSuccess)),
                ),
            ]),
        );
    }
    render_centered_and_tail(frame, area, session, center, theme);
}

/// Clip a line to `max` display columns (byte-safe for ASCII debug output).
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
    }
}

// ── Footer ───────────────────────────────────────────────────

/// What the footer needs besides the session.
struct FooterOpts<'a> {
    ghost_visible: bool,
    zoomed: bool,
    /// The configured key that toggles sharing the network; empty when unbound.
    share_key: &'a str,
}

/// The sharing segment of the footer: what it says and the style it takes.
/// `None` when there is nothing to say (a tab that cannot share, or no key).
fn net_share_segment(
    session: &Session,
    share_key: &str,
    theme: &ResolvedTheme,
) -> Option<(String, Style)> {
    use crate::session::NetShare;
    let mute = theme.style(StyleRole::TextMuted);
    let role = |r| Style::default().fg(theme.color(r));
    let key = |verb: &str| {
        if share_key.is_empty() {
            String::new()
        } else {
            format!(" \u{b7} {share_key} {verb}")
        }
    };
    match session.net_share() {
        _ if !session.can_share_net() => None,
        NetShare::Off if share_key.is_empty() => None,
        NetShare::Off => Some((format!("{share_key} share net"), mute)),
        NetShare::Starting => Some(("\u{21c4} net ...".into(), mute)),
        NetShare::Port(p) => Some((
            format!("\u{21c4} net :{p}{}", key("stop")),
            role(ColorRole::StatusSuccess),
        )),
        NetShare::Failed => Some((
            format!("\u{21c4} net failed{}", key("retry")),
            role(ColorRole::StatusWarning),
        )),
    }
}

fn render_footer(
    frame: &mut Frame,
    area: Rect,
    session: &Session,
    theme: &ResolvedTheme,
    opts: FooterOpts<'_>,
) {
    let FooterOpts {
        ghost_visible,
        zoomed,
        share_key,
    } = opts;
    // When the child has exited the footer becomes a red banner with a
    // dismiss hint. Otherwise it shows the usual session stats line.
    if let SessionPhase::Exited { status, .. } = &session.phase {
        let red = Style::default().fg(theme.color(ColorRole::SessionExited));
        let mute = theme.style(StyleRole::TextMuted);
        let line = Line::from(vec![
            Span::raw(" "),
            Span::styled(format!("● session ended — {status}"), red),
            Span::raw("    "),
            Span::styled("press any key to close", mute),
        ]);
        frame.render_widget(Paragraph::new(line), area);
        return;
    }

    let elapsed_str = match &session.phase {
        SessionPhase::Connecting { started_at } => {
            let secs = started_at.elapsed().as_secs();
            format!("session 0:{:02}", secs.min(59))
        }
        SessionPhase::Running { started_at } => {
            format_session_timer(started_at.elapsed().as_secs())
        }
        SessionPhase::Exited { .. } => unreachable!("handled above"),
    };

    let mute = theme.style(StyleRole::TextMuted);
    let bullet = Span::styled(" · ", mute);

    // Real host:port from the session meta — no fabricated cipher/keepalive.
    let target = {
        let host = session
            .meta
            .address
            .clone()
            .unwrap_or_else(|| session.display_name.clone());
        match session.meta.port {
            Some(p) => format!("{host}:{p}"),
            None => host,
        }
    };
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(elapsed_str, mute),
        bullet.clone(),
        Span::styled(target, mute),
    ];
    if zoomed {
        spans.push(bullet.clone());
        spans.push(Span::styled(
            "zoomed pane",
            theme.style(StyleRole::FocusIndicator),
        ));
    }

    // When scrolled back, hint at how to return to live output. Otherwise
    // surface the selection hint: plain drag selects (and copies) in a shell;
    // inside a mouse app (vim/tmux) hold Shift.
    let scrollback = session.parser.scrollback();
    if scrollback > 0 {
        spans.push(Span::raw("   "));
        spans.push(Span::styled(
            format!("↑ scrolled {scrollback} (PgDn live)"),
            theme.style(StyleRole::SessionScrollback),
        ));
        // An active share stays in view while scrolled back.
        if let Some((mut text, style)) = net_share_segment(session, share_key, theme) {
            let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
            // Too long for the row: drop the key, keep the state.
            if used + 3 + text.chars().count() > area.width as usize {
                if let Some((state, _)) = text.split_once(" \u{b7} ") {
                    text = state.to_string();
                }
            }
            spans.push(Span::raw("   "));
            spans.push(Span::styled(text, style));
        }
    } else {
        // Pad to the right edge with the hint. The ghost keys are named only
        // while a ghost is actually visible — otherwise Tab belongs to the
        // shell and advertising it would be a lie.
        let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        let drag_hints: &[&str] = if ghost_visible {
            &[
                "drag: select+copy \u{b7} Shift+drag in mouse apps \u{b7} Tab accept \u{b7} Esc dismiss",
                "drag: select+copy \u{b7} Shift+drag in mouse apps",
                "drag: select+copy",
            ]
        } else {
            &[
                "drag: select+copy \u{b7} Shift+drag in mouse apps",
                "drag: select+copy",
            ]
        };
        // The sharing state outranks the selection hint: it is shown whole, and
        // the hint gives way to a shorter form, then to nothing, as the row
        // narrows.
        let net = net_share_segment(session, share_key, theme);
        let net_w = net.as_ref().map_or(0, |(t, _)| t.chars().count());
        let room = (area.width as usize).saturating_sub(used + 1);
        // Two columns always separate it from the target on its left.
        const LEAD: usize = 2;
        let hint = drag_hints
            .iter()
            .copied()
            .find(|h| h.chars().count() + 3 + net_w + LEAD <= room);
        match (net, hint) {
            (Some((text, style)), hint) => {
                let tail = hint.map_or(0, |h| h.chars().count() + 3);
                let pad = room.saturating_sub(net_w + tail).max(LEAD);
                spans.push(Span::raw(" ".repeat(pad)));
                spans.push(Span::styled(text, style));
                if let Some(h) = hint {
                    spans.push(Span::raw("   "));
                    spans.push(Span::styled(h, mute));
                }
            }
            // Nothing to share: the hint as it always was, clipped by the row.
            (None, _) => {
                let h = drag_hints[0];
                let pad = room.saturating_sub(h.chars().count());
                spans.push(Span::raw(" ".repeat(pad)));
                spans.push(Span::styled(h, mute));
            }
        }
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn format_session_timer(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("session {h}:{m:02}:{s:02}")
    } else {
        format!("session {m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionConfig;

    #[test]
    fn the_protected_rect_is_the_rect_the_pty_widget_gets() {
        // `render` hands `session_chunks(..)[1]` to `draw_screen`, so
        // the exclusion is the viewport by construction. What this pins is that
        // it stays that way — and that the `y + 1 / height - 2` arithmetic this
        // used to use is not quietly swapped back in.
        for (w, h) in [(80, 24), (132, 38), (40, 3), (20, 10), (1, 1), (10, 2)] {
            let area = Rect::new(0, 0, w, h);
            assert_eq!(
                remote_pty_rect(area),
                session_chunks(area)[1],
                "the exclusion drifted from the viewport at {w}x{h}"
            );
        }
        // The short-terminal case the arithmetic got wrong, spelled out: the
        // whole frame is the viewport, where `y + 1 / height - 2` was empty.
        let tiny = Rect::new(0, 0, 10, 1);
        assert_eq!(remote_pty_rect(tiny), Rect::new(0, 0, 10, 1));
    }

    #[test]
    fn clicks_reach_only_grid_rows_the_pane_shows() {
        // At an outer height of 3 the pane is 1 row but the grid has 2 (the
        // 2x2 floor): a click on the footer must not become grid row 1.
        let area = Rect::new(0, 0, 10, 3);
        let pane = remote_pty_rect(area);
        let grid = grid_of(pane);
        assert_eq!(grid, (2, 10));
        assert!(pane_shows_cell(pane, (0, 1), grid));
        assert!(!pane_shows_cell(pane, (0, 0), grid), "header");
        assert!(!pane_shows_cell(pane, (0, 2), grid), "footer");
        let pane = remote_pty_rect(Rect::new(0, 0, 80, 26));
        assert!(pane_shows_cell(pane, (79, 24), (24, 80)));
        assert!(
            !pane_shows_cell(pane, (80, 5), (24, 80)),
            "past the last column"
        );
        assert!(!pane_shows_cell(pane, (5, 25), (24, 80)), "footer");
        // A right-hand split pane: its origin is not (0, 1).
        let right = Rect::new(41, 1, 39, 24);
        assert!(!pane_shows_cell(right, (40, 5), (24, 39)), "separator");
        assert!(pane_shows_cell(right, (41, 5), (24, 39)));
    }

    fn spawned_session() -> Session {
        let cfg = SessionConfig {
            hops: Vec::new(),
            argv: vec!["true".into()],
            display_name: "web-prod".into(),
            meta: SessionMeta::default(),
            pending_secret: None,
            key_push_identity: None,
            host_name: "web-prod".into(),
        };
        Session::spawn(cfg, (24, 80), None).unwrap()
    }

    #[test]
    fn only_a_revealed_shell_counts_as_remote_output() {
        let mut session = spawned_session();

        // Connecting: SSHub's own spinner screen occupies the body.
        session.phase = SessionPhase::Connecting {
            started_at: std::time::Instant::now(),
        };
        assert!(!shows_remote_pty(&session));

        // Exited without ever connecting: SSHub's failure screen.
        session.phase = SessionPhase::Exited {
            status: "exit 255".into(),
            at: std::time::Instant::now(),
        };
        assert!(!shows_remote_pty(&session));

        // Running: the live grid, which no theme may recolour.
        session.phase = SessionPhase::Running {
            started_at: std::time::Instant::now(),
        };
        assert!(shows_remote_pty(&session));
    }

    /// A marker theme whose four session roles are all distinct from each other
    /// *and* from the roles they used to be confused with.
    fn session_marker_theme() -> ResolvedTheme {
        crate::test_support::resolved_source(
            "markers",
            "schema_version = 1\nname = \"Markers\"\nextends = \"default\"\n\n\
             [components.app]\nbackground = \"#010203\"\n\n\
             [components.session]\n\
             background = \"#123456\"\n\
             border = \"#00ff00\"\n\
             title = { foreground = \"#ff00ff\" }\n\
             connecting = \"#ffaa00\"\n\n\
             [components.status]\nsuccess = \"#00ff88\"\n\n\
             [components.text]\nprimary = { foreground = \"#0000ff\" }\n",
        )
    }

    fn draw(area: Rect, f: impl FnOnce(&mut Frame)) -> ratatui::buffer::Buffer {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        terminal.draw(f).unwrap();
        terminal.backend().buffer().clone()
    }

    /// The first cell of `needle`, searched row by row.
    fn find(buf: &ratatui::buffer::Buffer, needle: &str) -> (u16, u16) {
        let area = buf.area;
        (area.top()..area.bottom())
            .find_map(|y| {
                let line: String = (area.left()..area.right())
                    .map(|x| buf.cell((x, y)).unwrap().symbol())
                    .collect();
                line.find(needle)
                    .map(|b| (area.left() + line[..b].chars().count() as u16, y))
            })
            .unwrap_or_else(|| panic!("`{needle}` is not on the screen"))
    }

    /// The row the `session.border` rule lands on, derived the same way the
    /// renderer derives it rather than restated as a literal.
    fn rule_row(area: Rect) -> u16 {
        let tail_h = area.height.saturating_sub(1).min(DEBUG_TAIL_MAX);
        area.y + area.height - tail_h
    }

    fn connecting_session() -> Session {
        let mut session = spawned_session();
        session.meta.address = Some("10.0.0.1".into());
        session.phase = SessionPhase::Connecting {
            started_at: std::time::Instant::now(),
        };
        session
    }

    fn footer_row(session: &Session, width: u16, share_key: &str) -> String {
        let app = crate::app::tests::test_app(vec![]);
        let theme = app.theme();
        let area = Rect::new(0, 0, width, 1);
        let buf = draw(area, |frame| {
            render_footer(
                frame,
                area,
                session,
                theme,
                FooterOpts {
                    ghost_visible: false,
                    zoomed: false,
                    share_key,
                },
            );
        });
        (0..width)
            .map(|x| buf.cell((x, 0)).unwrap().symbol())
            .collect()
    }

    /// The bottom bar names the sharing key, the state and the port, and gives
    /// way to the selection hint (never the other way round) as it narrows (#174).
    #[test]
    fn the_footer_shows_the_shared_network_state_at_80_and_120_columns() {
        use crate::session::NetShare;
        let mut session = connecting_session();
        session.config.argv = vec!["ssh".into(), "host".into()];
        session.meta.port = Some(22);
        session.phase = SessionPhase::Running {
            started_at: std::time::Instant::now(),
        };
        let key = "Alt+Shift+N";
        for width in [80u16, 120] {
            for (state, needle) in [
                (NetShare::Off, "Alt+Shift+N share net"),
                (NetShare::Starting, "\u{21c4} net ..."),
                (
                    NetShare::Port(37993),
                    "\u{21c4} net :37993 \u{b7} Alt+Shift+N stop",
                ),
                (
                    NetShare::Failed,
                    "\u{21c4} net failed \u{b7} Alt+Shift+N retry",
                ),
            ] {
                session.net_share = state;
                let row = footer_row(&session, width, key);
                println!("{width:>3} {state:?}: |{row}|");
                assert_eq!(row.chars().count(), width as usize);
                assert!(row.contains(needle), "{width}: {row}");
                assert!(row.contains(&format!("  {needle}")), "no gap: {row}");
                if width == 120 {
                    assert!(row.contains("drag: select+copy"), "{row}");
                    assert!(row.contains("Shift+drag in mouse apps"), "{row}");
                }
            }
        }
        // Not shareable, or no key bound: the footer is what it always was.
        session.net_share = NetShare::Off;
        assert!(!footer_row(&session, 80, "").contains("share net"));
        session.config.argv = vec!["bash".into()];
        assert!(!footer_row(&session, 80, key).contains("share net"));
        // Scrolled back: the share stays in view next to the way back to live.
        session.config.argv = vec!["ssh".into(), "host".into()];
        session.net_share = NetShare::Port(37993);
        session.parser.process("line\r\n".repeat(100).as_bytes());
        session.parser.scroll_up(3);
        assert!(session.parser.scrollback() > 0);
        for width in [80u16, 120] {
            let row = footer_row(&session, width, key);
            println!("{width:>3} scrolled: |{row}|");
            assert!(row.contains("(PgDn live)"), "{row}");
            assert!(row.contains("\u{21c4} net :37993"), "{row}");
        }
        session.parser.snap_to_bottom();
        // Too narrow for everything: the state stays, the hint goes.
        session.config.argv = vec!["ssh".into(), "host".into()];
        session.net_share = NetShare::Port(37993);
        let row = footer_row(&session, 62, key);
        assert!(row.contains("\u{21c4} net :37993"), "{row}");
    }

    /// Connecting: background, title, the separator rule from `session.border`,
    /// and the spinner on `session.connecting` rather than `status.success`.
    #[test]
    fn the_connecting_screen_binds_background_title_border_and_connecting() {
        use ratatui::style::Color;

        let theme = session_marker_theme();
        let session = connecting_session();
        let area = Rect::new(0, 0, 60, 12);
        let buf = draw(area, |frame| {
            render_connecting(
                frame,
                area,
                &session,
                &KeybindsConfig::default(),
                Duration::from_secs(1),
                &theme,
            );
        });

        assert_eq!(
            buf.cell((0, area.height - 1)).unwrap().bg,
            Color::Rgb(0x12, 0x34, 0x56),
            "the body sits on `session.background`, not `app.background`"
        );

        let (hx, hy) = find(&buf, "10.0.0.1");
        assert_eq!(
            buf.cell((hx, hy)).unwrap().fg,
            Color::Rgb(0xff, 0x00, 0xff),
            "the host name takes `session.title`"
        );

        // The spinner sits at the start of the same line as "connecting to".
        let (cx, cy) = find(&buf, "connecting to");
        // The line is `<spinner>  connecting to <host>`: one glyph plus two
        // spaces sit in front of the label.
        let spinner = buf.cell((cx - 3, cy)).unwrap();
        assert_eq!(
            spinner.fg,
            Color::Rgb(0xff, 0xaa, 0x00),
            "the spinner takes `session.connecting`, not `status.success`"
        );

        // The rule separating the centred block from the debug tail.
        let rule_y = rule_row(area);
        assert_eq!(buf.cell((0, rule_y)).unwrap().symbol(), "\u{2500}");
        assert_eq!(
            buf.cell((0, rule_y)).unwrap().fg,
            Color::Rgb(0x00, 0xff, 0x00),
            "the rule takes `session.border`"
        );
    }

    /// The expanded debug log is a fully SSHub-owned screen and returns before
    /// `render_centered_and_tail`, so it needs its own `session.background`.
    #[test]
    fn the_expanded_debug_screen_still_binds_the_session_background() {
        use ratatui::style::Color;

        let theme = session_marker_theme();
        let mut session = connecting_session();
        session.toggle_debug_expanded();
        assert!(session.debug_expanded(), "the branch under test is active");

        let area = Rect::new(0, 0, 60, 12);
        let buf = draw(area, |frame| {
            render_connecting(
                frame,
                area,
                &session,
                &KeybindsConfig::default(),
                Duration::from_secs(1),
                &theme,
            );
        });

        assert_eq!(
            buf.cell((0, 0)).unwrap().bg,
            Color::Rgb(0x12, 0x34, 0x56),
            "the expanded debug body sits on `session.background`"
        );
    }

    /// The failure screen shares the same chrome and must bind the same roles.
    #[test]
    fn the_failure_screen_binds_background_title_and_border() {
        use ratatui::style::Color;

        let theme = session_marker_theme();
        let mut session = spawned_session();
        session.meta.address = Some("10.0.0.1".into());
        session.phase = SessionPhase::Exited {
            status: "exit 255".into(),
            at: std::time::Instant::now(),
        };

        let area = Rect::new(0, 0, 60, 14);
        let buf = draw(area, |frame| {
            render_failure(frame, area, &session, &theme);
        });

        assert_eq!(
            buf.cell((0, area.height - 1)).unwrap().bg,
            Color::Rgb(0x12, 0x34, 0x56),
            "the failure body sits on `session.background`"
        );

        let (hx, hy) = find(&buf, "10.0.0.1");
        assert_eq!(
            buf.cell((hx, hy)).unwrap().fg,
            Color::Rgb(0xff, 0x00, 0xff),
            "the host name takes `session.title`"
        );

        let rule_y = rule_row(area);
        assert_eq!(buf.cell((0, rule_y)).unwrap().symbol(), "\u{2500}");
        assert_eq!(
            buf.cell((0, rule_y)).unwrap().fg,
            Color::Rgb(0x00, 0xff, 0x00),
            "the rule takes `session.border`"
        );
    }

    /// Ghost paint: dim suffix at the grid cursor, backgrounds untouched,
    /// wrap + clip inside the viewport, newline stops the paint.
    #[test]
    fn ghost_paints_dim_suffix_and_leaves_backgrounds_alone() {
        // Oracle: none exists per docs/oracle-tests.md (session/tui); the
        // TestBackend buffer snapshot is the oracle.
        use ratatui::style::Color;

        let theme = session_marker_theme();
        let session = spawned_session();
        let area = Rect::new(0, 0, 80, 24);
        let grid_before = session.parser.screen().contents();
        let buf = draw(area, |frame| {
            paint_ghost(frame.buffer_mut(), area, &session, "cker ps", &theme);
        });
        // Fresh grid: cursor at (0,0), so the ghost lands at the origin.
        let line: String = (0..7).map(|x| buf.cell((x, 0)).unwrap().symbol()).collect();
        assert_eq!(line, "cker ps", "ghost paints right after the cursor");
        let dim_fg = theme
            .style(StyleRole::TextDim)
            .fg
            .expect("text.dim carries a foreground");
        for x in 0..7 {
            let cell = buf.cell((x, 0)).unwrap();
            assert_eq!(cell.fg, dim_fg, "ghost cell {x} takes the dim foreground");
            assert_eq!(
                cell.bg,
                Color::Reset,
                "ghost cell {x} leaves the background alone"
            );
        }
        assert_eq!(
            session.parser.screen().contents(),
            grid_before,
            "paint never touches the parser grid"
        );
    }

    #[test]
    fn ghost_wraps_at_pending_wrap_clips_at_edge_and_stops_at_newline() {
        // Oracle: the vt100 crate for cursor placement (pending wrap parks
        // one past the margin — asserted independently in parser tests);
        // the buffer snapshot for the rest.
        let theme = session_marker_theme();
        let narrow_cfg = SessionConfig {
            hops: Vec::new(),
            argv: vec!["true".into()],
            display_name: "narrow".into(),
            meta: SessionMeta::default(),
            pending_secret: None,
            key_push_identity: None,
            host_name: "narrow".into(),
        };
        // Pending wrap: filling all 10 columns parks the cursor at column
        // 10, so the ghost must start at row 1, col 0. (A 3-row grid.)
        let mut session = Session::spawn(narrow_cfg, (3, 10), None).unwrap();
        session.parser.process(b"0123456789");
        assert_eq!(
            session.parser.screen().cursor_position(),
            (0, 10),
            "oracle: vt100 pending-wrap parks past the margin"
        );
        let area = Rect::new(0, 0, 80, 24);
        let buf = draw(area, |frame| {
            paint_ghost(frame.buffer_mut(), area, &session, "ab", &theme);
        });
        let row1: String = (0..2).map(|x| buf.cell((x, 1)).unwrap().symbol()).collect();
        assert_eq!(row1, "ab", "ghost starts at the head of the next row");
        // Newline: the paint stops instead of dropping to the next row.
        let buf = draw(area, |frame| {
            paint_ghost(frame.buffer_mut(), area, &session, "ab\ncd", &theme);
        });
        let row1: String = (0..4).map(|x| buf.cell((x, 1)).unwrap().symbol()).collect();
        assert!(row1.starts_with("ab"), "prefix paints, got {row1:?}");
        assert!(
            !row1.contains('c'),
            "paint stops at the newline, got {row1:?}"
        );
        // Clipping: a suffix longer than the viewport paints what fits and
        // stops — never panics, never writes outside.
        let origin = spawned_session();
        let tiny = Rect::new(0, 0, 3, 1);
        let buf = draw(tiny, |frame| {
            paint_ghost(frame.buffer_mut(), tiny, &origin, "abcdef", &theme);
        });
        let line: String = (0..3).map(|x| buf.cell((x, 0)).unwrap().symbol()).collect();
        assert_eq!(line, "abc", "paint clips to the viewport");
    }

    /// Synchronized output holds the pane only: SSHub's own chrome keeps
    /// redrawing while the app is mid-frame.
    #[test]
    fn sync_hold_freezes_only_the_pane() {
        let text = |buf: &ratatui::buffer::Buffer| -> String {
            buf.content().iter().map(|c| c.symbol()).collect()
        };
        let mut app = crate::test_support::themed_app(session_marker_theme());
        let mut session = spawned_session();
        session.phase = SessionPhase::Running {
            started_at: std::time::Instant::now(),
        };
        session.meta.address = Some("10.0.0.1".into());
        session.parser.process(b"BEFORE\x1b[?2026hPARTIAL");
        app.sessions.push(session);
        app.active_session = Some(0);
        let area = Rect::new(0, 0, 80, 26);

        let buf = draw(area, |frame| render(frame, &app));
        assert!(text(&buf).contains("10.0.0.1") && text(&buf).contains("BEFORE"));
        assert!(
            !text(&buf).contains("PARTIAL"),
            "pane shows the last complete frame"
        );

        app.sessions[0].meta.address = Some("10.9.9.9".into());
        app.sessions[0].parser.process(b" MORE");
        let buf = draw(area, |frame| render(frame, &app));
        assert!(
            text(&buf).contains("10.9.9.9"),
            "chrome redraws during the hold"
        );
        assert!(!text(&buf).contains("PARTIAL"), "pane still held");
    }
}
