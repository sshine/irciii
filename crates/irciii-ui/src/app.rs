//! The UI worker's update and render logic, operating on [`UiState`].

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use irciii_proto::history::{HistoryItem, HistoryKind};
use irciii_proto::ui_state::{QuitKind, UiState};
use irciii_proto::wire::{ClientCommand, ClientToDaemon, DaemonToClient, TargetKind};
use promptui_core::input::Input;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::widgets::Widget;

use promptui_core::widgets::text_field::TextFieldAction;

use crate::hooks::{self, HookCtx};
use crate::input::{InputAction, parse};
use crate::{history_view, status_bar, text_input};

/// Append a client-local line to the history.
fn emit_local(state: &mut UiState, kind: HistoryKind) {
    state.history.push(HistoryItem::now(kind));
    state.heights.push(None);
}

/// Page size for PgUp/PgDn: one viewport minus a line of overlap.
fn page(state: &UiState) -> usize {
    state.viewport_height.saturating_sub(1).max(1) as usize
}

/// The promptui [`Input`] a key stands for, with every spelling of
/// Ctrl+Backspace folded onto one. Only a terminal speaking the kitty
/// keyboard protocol reports it as `Backspace`+CONTROL, which is all promptui
/// knows; the rest send ^H (0x08), which crossterm reports as Ctrl+H, or ESC
/// DEL, which it reports as Alt+Backspace. The last is also readline's
/// backward-kill-word, so it does the same thing wherever it comes from.
fn key_input(key: &KeyEvent) -> Input {
    let ctrl_h = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('h');
    let alt_backspace = key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Backspace;
    if ctrl_h || alt_backspace {
        return Input::DeleteWordBackward;
    }
    Input::from(*key)
}

/// Handle a terminal event.
pub fn handle_event(state: &mut UiState, event: &Event) {
    let Event::Key(key) = event else { return };
    if key.kind == KeyEventKind::Release {
        return;
    }

    // An open modal captures input until Esc dismisses it.
    if state.modal.is_some() {
        if matches!(Input::from(*key), Input::Esc) {
            state.modal = None;
        }
        return;
    }

    // ^X cycles the active target; promptui's Input does not map Ctrl+X, so
    // match the raw event before converting.
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('x') {
        state.cycle_target();
        return;
    }

    // ^Y yanks back what ^U killed (promptui doesn't map Ctrl+Y either).
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('y') {
        if !state.kill_ring.is_empty() {
            let restored = format!("{}{}", state.input, state.kill_ring);
            state.input = restored;
            // with_field rebuilds from the mismatch, cursor at the end.
        }
        return;
    }

    // Editing a recalled history item must not modify the original: the
    // moment its content changes it detaches into the current draft (and a
    // copy lands on top of the stack when submitted).
    let browse_pos = state.input_history_pos;
    let before = browse_pos.is_some().then(|| state.input.clone());

    match key_input(key) {
        Input::PageUp => state.scroll_offset += page(state),
        Input::PageDown => {
            state.scroll_offset = state.scroll_offset.saturating_sub(page(state));
        }
        // Up/Down recall input history while the field is a single visual
        // line; once the content has a line break or wraps, they navigate
        // between the field's lines instead (promptui behavior).
        Input::Up if !field_is_multiline(state) => history_recall(state, Direction::Back),
        Input::Down if !field_is_multiline(state) => history_recall(state, Direction::Forward),
        Input::Tab => {
            // /command completion first; otherwise complete the last word
            // against the active channel's members.
            let completed = crate::input::complete_command(&state.input).or_else(|| {
                let members = state
                    .active_target_info()
                    .map(|t| t.members.clone())
                    .unwrap_or_default();
                crate::input::complete_nick(&state.input, &members)
            });
            if let Some(completed) = completed {
                state.input = completed;
                // with_field sees the mismatch and rebuilds, cursor at end.
            }
        }
        // ^U kills the buffer into the kill ring (restored by ^Y).
        Input::ClearAll => {
            if !state.input.is_empty() {
                state.kill_ring = state.input.clone();
            }
            text_input::with_field(state, |field| field.input(Input::ClearAll));
        }
        Input::Enter => {
            let action = text_input::with_field(state, |field| field.input(Input::Enter));
            if let TextFieldAction::Submit(content) = action {
                submit(state, content);
            }
        }
        input => {
            text_input::with_field(state, |field| field.input(input));
        }
    }

    // Content changed while browsing (and not by the recall itself, which
    // moves the position): detach from the history item into a fresh draft.
    if let (Some(pos), Some(before)) = (browse_pos, before)
        && state.input_history_pos == Some(pos)
        && state.input != before
    {
        state.input_history_pos = None;
    }
}

/// Whether a names list fits its inline card on the current screen; if not,
/// a requested `/names` opens a modal instead.
fn names_fit_inline(state: &UiState, names: &[String]) -> bool {
    let width = if state.heights_width == 0 {
        80
    } else {
        state.heights_width
    } as usize;
    let viewport = if state.viewport_height == 0 {
        24
    } else {
        state.viewport_height
    } as usize;
    let col_w = names
        .iter()
        .map(|n| unicode_width::UnicodeWidthStr::width(n.as_str()))
        .max()
        .unwrap_or(1)
        + 2;
    let cols = (width.saturating_sub(2) / col_w).max(1);
    let rows = names.len().div_ceil(cols);
    // +2 for the card header and footer.
    rows + 2 <= viewport
}

/// Render an open modal: a centered bordered box over the whole UI.
fn render_modal(state: &UiState, frame: &mut Frame<'_>) {
    let Some(irciii_proto::ui_state::Modal::Names { channel, names }) = &state.modal else {
        return;
    };
    let theme = promptui_core::theme::Theme::default();
    let screen = frame.area();
    let area = ratatui::layout::Rect::new(
        screen.x + screen.width / 10,
        screen.y + screen.height / 10,
        screen.width - screen.width / 5,
        screen.height - screen.height / 5,
    );
    let bg = ratatui::style::Style::default().bg(theme.element_bg);
    let buf = frame.buffer_mut();
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_char(' ');
                cell.set_style(bg);
            }
        }
    }
    let accent = crate::styles::accent().bg(theme.element_bg);
    let title = format!("┌ names {channel} ({}) — Esc to close ", names.len());
    ratatui::text::Line::from(ratatui::text::Span::styled(title, accent)).render(
        ratatui::layout::Rect::new(area.x, area.y, area.width, 1),
        buf,
    );

    let mut sorted: Vec<&String> = names.iter().collect();
    sorted.sort_by_key(|n| {
        let rank = match n.chars().next() {
            Some('~') => 0,
            Some('&') => 1,
            Some('@') => 2,
            Some('%') => 3,
            Some('+') => 4,
            _ => 5,
        };
        (rank, n.to_lowercase())
    });
    let body_rows = area.height.saturating_sub(2) as usize;
    let col_w = sorted
        .iter()
        .map(|n| unicode_width::UnicodeWidthStr::width(n.as_str()))
        .max()
        .unwrap_or(1)
        + 2;
    let cols = ((area.width.saturating_sub(4) as usize) / col_w).max(1);
    let capacity = body_rows * cols;
    for row in 0..body_rows {
        let mut cells = String::new();
        for col in 0..cols {
            if let Some(name) = sorted.get(col * body_rows + row) {
                cells.push_str(&format!("{name:<col_w$}"));
            }
        }
        let text = if row + 1 == body_rows && sorted.len() > capacity {
            format!(
                "+ {} more",
                sorted.len() - capacity + cols.min(sorted.len())
            )
        } else {
            cells.trim_end().to_string()
        };
        ratatui::text::Line::from(vec![
            ratatui::text::Span::styled("│ ".to_string(), accent),
            ratatui::text::Span::styled(
                text,
                ratatui::style::Style::default().bg(theme.element_bg),
            ),
        ])
        .render(
            ratatui::layout::Rect::new(area.x, area.y + 1 + row as u16, area.width, 1),
            buf,
        );
    }
    ratatui::text::Line::from(ratatui::text::Span::styled("└".to_string(), accent)).render(
        ratatui::layout::Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1),
        buf,
    );
}

/// Whether the field content occupies more than one visual line: it contains
/// a line break, or it is long enough to wrap at the current width.
fn field_is_multiline(state: &UiState) -> bool {
    if state.input.contains('\n') {
        return true;
    }
    // Approximate the field's wrap width: viewport width minus border,
    // padding, scrollbar, and cursor reserve.
    let width = if state.heights_width == 0 {
        80
    } else {
        state.heights_width
    };
    let wrap = width.saturating_sub(8).max(8) as usize;
    unicode_width::UnicodeWidthStr::width(state.input.as_str()) > wrap
}

enum Direction {
    Back,
    Forward,
}

/// Readline-style input history: Up walks back through submitted lines
/// (stashing the in-progress draft), Down walks forward and finally restores
/// the draft.
fn history_recall(state: &mut UiState, dir: Direction) {
    let next = match (dir, state.input_history_pos) {
        (Direction::Back, None) if !state.input_history.is_empty() => {
            state.input_draft = std::mem::take(&mut state.input);
            Some(state.input_history.len() - 1)
        }
        (Direction::Back, Some(pos)) => Some(pos.saturating_sub(1)),
        (Direction::Forward, Some(pos)) if pos + 1 < state.input_history.len() => Some(pos + 1),
        (Direction::Forward, Some(_)) => None,
        _ => return, // Up with empty history, or Down while not browsing
    };
    state.input_history_pos = next;
    state.input = match next {
        Some(pos) => state.input_history[pos].clone(),
        None => std::mem::take(&mut state.input_draft),
    };
    state.cursor = state.input.len();
}

/// Submit field content: it becomes one history entry, and every non-empty
/// line becomes its own message/command (multi-line input expands into
/// multiple messages; the daemon further splits over-long lines to the
/// server's maximum message length).
fn submit(state: &mut UiState, content: String) {
    state.input.clear();
    state.input_history_pos = None;
    state.input_draft.clear();
    if state.input_history.last() != Some(&content) {
        state.input_history.push(content.clone());
    }
    for line in content.lines() {
        if !line.trim().is_empty() {
            submit_line(state, line);
        }
    }
}

/// Dispatch one submitted line.
fn submit_line(state: &mut UiState, line: &str) {
    match parse(line) {
        InputAction::Say(text) => {
            if state.active_target == 0 {
                emit_local(
                    state,
                    HistoryKind::Error {
                        text: "no active channel or query (^X to cycle, /join to join)".into(),
                    },
                );
            } else {
                let target = state.active_target_name().to_string();
                state
                    .pending
                    .push(ClientToDaemon::Command(ClientCommand::Msg { target, text }));
            }
        }
        // Bare /who implies the active channel; on (status) or a query it
        // stays bare (the server decides what a plain WHO means).
        InputAction::Command(ClientCommand::Who { mask: None }) => {
            let mask = state
                .active_target_info()
                .filter(|t| t.kind == TargetKind::Channel)
                .map(|t| t.name.clone());
            state
                .pending
                .push(ClientToDaemon::Command(ClientCommand::Who { mask }));
        }
        InputAction::PartActive { reason } => match state.active_target_info() {
            Some(t) if t.kind == TargetKind::Channel => {
                let channel = t.name.clone();
                state
                    .pending
                    .push(ClientToDaemon::Command(ClientCommand::Part {
                        channel,
                        reason,
                    }));
            }
            Some(_) => emit_local(
                state,
                HistoryKind::Error {
                    text: "cannot part a query buffer (bare /query closes it)".into(),
                },
            ),
            None => emit_local(
                state,
                HistoryKind::Error {
                    text: "no active channel to part (/part <channel> [reason])".into(),
                },
            ),
        },
        InputAction::Command(cmd) => {
            // Opening a target focuses it, once the daemon reports it exists.
            match &cmd {
                ClientCommand::Join { channel, .. } => {
                    state.pending_focus = Some(channel.clone());
                }
                ClientCommand::Query { target } => state.pending_focus = Some(target.clone()),
                _ => {}
            }
            state.pending.push(ClientToDaemon::Command(cmd));
        }
        InputAction::Detach => {
            state.pending.push(ClientToDaemon::Detach);
            state.should_quit = QuitKind::Detach;
        }
        InputAction::Exit(_reason) => {
            state.pending.push(ClientToDaemon::Exit);
            state.should_quit = QuitKind::Exit;
        }
        // Bare /query closes the query you are in; anywhere else there is no
        // query to close, so it shows what it wants instead.
        InputAction::CloseQuery => match state.active_target_info() {
            Some(t) if t.kind == TargetKind::Query => {
                let target = t.name.clone();
                state
                    .pending
                    .push(ClientToDaemon::Command(ClientCommand::Unquery { target }));
            }
            _ => emit_local(
                state,
                HistoryKind::CommandHelp {
                    command: "query".into(),
                },
            ),
        },
        InputAction::Help => emit_local(state, HistoryKind::Help),
        InputAction::IgnoreList => emit_local(state, HistoryKind::IgnoreList),
        InputAction::Clear => {
            // Remove clearable blocks (whois, help, connect numerics) entirely.
            state.history.retain(|item| !item.kind.is_clearable());
            state.heights.clear();
            state.heights.resize(state.history.len(), None);
            state.anchored_len = state.history.len();
            state.scroll_offset = 0;
        }
        InputAction::Error(text) => emit_local(state, HistoryKind::Error { text }),
    }
}

/// Apply a message from the daemon, dispatching events through the hooks.
pub fn apply_msg(state: &mut UiState, msg: &DaemonToClient) {
    match msg {
        DaemonToClient::Hello { .. } => {}
        DaemonToClient::Snapshot(snapshot) | DaemonToClient::State(snapshot) => {
            // Only the ignore list changes what is visible. Comparing whole
            // snapshots would throw away the height cache on every join in a
            // names burst, since the daemon pushes state for each one.
            if state.snapshot.ignores != snapshot.ignores {
                state.opts_gen += 1;
                // Hidden items no longer occupy the lines the offset counted.
                state.scroll_offset = 0;
            }
            state.snapshot = snapshot.clone();
            // Keep the active target index in range if targets disappeared;
            // the index then names whichever target took the slot.
            if state.active_target > state.snapshot.targets.len() {
                state.set_active_target(0);
            }
            // (status) is not part of the cycle while targets exist: follow
            // the first target whenever we're sitting on (status).
            if state.active_target == 0 && !state.snapshot.targets.is_empty() {
                state.set_active_target(1);
            }
            state.take_pending_focus();
        }
        DaemonToClient::History { items } => {
            for (seq, item) in items {
                state.history.push(item.clone());
                state.heights.push(None);
                state.last_seq = *seq;
            }
        }
        DaemonToClient::Event { seq, item } => {
            state.history.push(item.clone());
            state.heights.push(None);
            state.last_seq = *seq;
            // A user-requested NAMES list too large for an inline card opens
            // a modal with the full list instead.
            if let HistoryKind::NamesReply {
                channel,
                names,
                requested: true,
            } = &item.kind
                && !names_fit_inline(state, names)
            {
                state.modal = Some(irciii_proto::ui_state::Modal::Names {
                    channel: channel.clone(),
                    names: names.clone(),
                });
            }
            run_hooks(state, &item.clone());
        }
        DaemonToClient::Bye { exiting } => {
            state.should_quit = if *exiting {
                QuitKind::Exit
            } else {
                QuitKind::Detach
            };
        }
    }
}

/// Dispatch one event through the hook registry.
///
/// The registry is rebuilt per event: hooks are stateless by contract (they
/// cannot outlive a dylib reload), and this keeps trait objects out of
/// [`UiState`].
fn run_hooks(state: &mut UiState, event: &HistoryItem) {
    // An ignored event must not reach the hooks either, or a hook would echo
    // back the content the rule was meant to hide.
    if crate::ignore::is_ignored(
        &state.snapshot.ignores,
        event,
        &state.snapshot.nick,
        chrono::Utc::now().timestamp_millis(),
    ) {
        return;
    }
    let mut ctx = HookCtx::new(&state.snapshot.nick);
    for hook in &mut hooks::registry() {
        hook.on_event(event, &mut ctx);
    }
    let HookCtx { emitted, sent, .. } = ctx;
    for kind in emitted {
        emit_local(state, kind);
    }
    state.pending.extend(sent);
}

/// Render the full client: history, status bar, and the promptui text field
/// (which grows with its content, up to its max height).
pub fn render(state: &mut UiState, frame: &mut Frame<'_>) {
    let width = frame.area().width;
    let input_height = text_input::with_field(state, |field| field.required_height(width));
    let chunks = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(input_height),
    ])
    .split(frame.area());

    // The logo banner is rendered to fill the viewport, so its height depends
    // on the viewport height; a height change must re-measure the cache.
    if state.viewport_height != chunks[0].height {
        state.viewport_height = chunks[0].height;
        state.opts_gen += 1;
    }
    history_view::clamp_scroll(state, chunks[0].width, chunks[0].height);
    history_view::render(state, chunks[0], frame.buffer_mut());
    status_bar::render(state, chunks[1], frame.buffer_mut());

    text_input::with_field(state, |field| {
        (&*field).render(chunks[2], frame.buffer_mut());
        if let Some(pos) = field.cursor_position(chunks[2]) {
            frame.set_cursor_position(pos);
        }
    });

    render_command_overlay(state, frame, chunks[0]);
    render_modal(state, frame);
}

/// While typing a `/command`, overlay the matching commands (with their
/// one-line summaries) just above the input area; the list narrows as more
/// characters are typed.
fn render_command_overlay(
    state: &UiState,
    frame: &mut Frame<'_>,
    history_area: ratatui::layout::Rect,
) {
    let Some(matches) = crate::input::command_matches(&state.input) else {
        return;
    };
    if matches.is_empty() {
        return;
    }
    let theme = promptui_core::theme::Theme::default();
    let rows = (matches.len() as u16).min(history_area.height);
    let area = ratatui::layout::Rect::new(
        history_area.x,
        history_area.bottom().saturating_sub(rows),
        history_area.width,
        rows,
    );
    let bg = ratatui::style::Style::default().bg(theme.element_bg);
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
                cell.set_char(' ');
                cell.set_style(bg);
            }
        }
    }
    for (row, (name, summary)) in matches.iter().take(rows as usize).enumerate() {
        let line = ratatui::text::Line::from(vec![
            ratatui::text::Span::styled(
                format!(" /{name:<12}"),
                // Commands render in the shared accent cyan everywhere.
                ratatui::style::Style::default()
                    .fg(crate::styles::ACCENT)
                    .bg(theme.element_bg)
                    .add_modifier(ratatui::style::Modifier::BOLD),
            ),
            ratatui::text::Span::styled(
                (*summary).to_string(),
                ratatui::style::Style::default()
                    .fg(theme.text_muted)
                    .bg(theme.element_bg),
            ),
        ]);
        line.render(
            ratatui::layout::Rect::new(area.x, area.y + row as u16, area.width, 1),
            frame.buffer_mut(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyEventState};
    use irciii_proto::wire::{SessionSnapshot, TargetInfo, TargetKind};

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    fn state_with_channel() -> UiState {
        let mut state = UiState::new();
        // Start from an empty log so these tests count only what they emit,
        // not the logo banner that `new()` seeds at the top of the history.
        state.history.clear();
        state.heights.clear();
        state.snapshot = SessionSnapshot {
            connected_to: Some("irc.libera.chat".into()),
            nick: "sshine".into(),
            user_modes: "+Ziw".into(),
            targets: vec![TargetInfo {
                name: "#diku".into(),
                kind: TargetKind::Channel,
                modes: "+n".into(),
                topic: None,
                members: Vec::new(),
            }],
            ignores: Vec::new(),
        };
        state.active_target = 1;
        state
    }

    #[test]
    fn typing_and_submit_says_in_active_target() {
        let mut state = state_with_channel();
        for c in "hello".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        handle_event(&mut state, &key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            state.pending,
            vec![ClientToDaemon::Command(ClientCommand::Msg {
                target: "#diku".into(),
                text: "hello".into(),
            })]
        );
        assert!(state.input.is_empty());
    }

    #[test]
    fn ctrl_x_cycles_target() {
        let mut state = state_with_channel();
        assert_eq!(state.active_target_name(), "#diku");
        // (status) is skipped while at least one target exists.
        handle_event(&mut state, &key(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(state.active_target_name(), "#diku");

        state.snapshot.targets.push(TargetInfo {
            name: "n_ko".into(),
            kind: TargetKind::Query,
            modes: String::new(),
            topic: None,
            members: Vec::new(),
        });
        handle_event(&mut state, &key(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(state.active_target_name(), "n_ko");
        handle_event(&mut state, &key(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(state.active_target_name(), "#diku");
    }

    #[test]
    fn tab_completes_nick_in_channel() {
        let mut state = state_with_channel();
        state.snapshot.targets[0].members = vec![
            "sshine".into(),
            "zfnmxt".into(),
            "n_ko".into(),
            "concieggs".into(),
        ];
        // At line start: unique match gets ", ".
        for c in "zfn".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        handle_event(&mut state, &key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(state.input, "zfnmxt, ");
        // Mid-line: unique match gets a space.
        for c in "hi n_".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        handle_event(&mut state, &key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(state.input, "zfnmxt, hi n_ko ");
    }

    #[test]
    fn bare_who_implies_active_channel_but_not_query() {
        // Active channel: /who fills in the channel name.
        let mut state = state_with_channel();
        for c in "/who".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        handle_event(&mut state, &key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            state.pending,
            vec![ClientToDaemon::Command(ClientCommand::Who {
                mask: Some("#diku".into()),
            })]
        );

        // Active query: /who stays bare.
        let mut state = state_with_channel();
        state.snapshot.targets.push(TargetInfo {
            name: "n_ko".into(),
            kind: TargetKind::Query,
            modes: String::new(),
            topic: None,
            members: Vec::new(),
        });
        state.active_target = 2;
        for c in "/who".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        handle_event(&mut state, &key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            state.pending,
            vec![ClientToDaemon::Command(ClientCommand::Who { mask: None })]
        );
    }

    #[test]
    fn oversized_requested_names_open_a_modal_dismissed_by_esc() {
        let mut state = state_with_channel();
        state.heights_width = 40;
        state.viewport_height = 10;
        let names: Vec<String> = (0..200).map(|i| format!("nick{i:03}")).collect();
        apply_msg(
            &mut state,
            &DaemonToClient::Event {
                seq: 1,
                item: HistoryItem::now(HistoryKind::NamesReply {
                    channel: "#big".into(),
                    names: names.clone(),
                    requested: true,
                }),
            },
        );
        assert!(state.modal.is_some(), "200 names on a 10-row screen: modal");

        // Keys other than Esc are captured; Esc closes.
        handle_event(&mut state, &key(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(state.modal.is_some());
        assert!(state.input.is_empty(), "typing is captured by the modal");
        handle_event(&mut state, &key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(state.modal.is_none());

        // A join-burst (unrequested) list of the same size stays inline.
        apply_msg(
            &mut state,
            &DaemonToClient::Event {
                seq: 2,
                item: HistoryItem::now(HistoryKind::NamesReply {
                    channel: "#big".into(),
                    names,
                    requested: false,
                }),
            },
        );
        assert!(state.modal.is_none());
    }

    #[test]
    fn ctrl_backspace_deletes_a_word_in_every_spelling() {
        let spellings = [
            (KeyCode::Char('h'), KeyModifiers::CONTROL),
            (KeyCode::Backspace, KeyModifiers::CONTROL),
            (KeyCode::Backspace, KeyModifiers::ALT),
        ];
        for (code, modifiers) in spellings {
            let mut state = state_with_channel();
            for c in "hello world".chars() {
                handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
            }
            handle_event(&mut state, &key(code, modifiers));
            assert_eq!(state.input, "hello ");
        }
    }

    #[test]
    fn ctrl_arrow_moves_by_word() {
        let mut state = state_with_channel();
        for c in "alpha beta".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        handle_event(&mut state, &key(KeyCode::Left, KeyModifiers::CONTROL));
        handle_event(&mut state, &key(KeyCode::Char('X'), KeyModifiers::NONE));
        assert_eq!(state.input, "alpha Xbeta");

        handle_event(&mut state, &key(KeyCode::Right, KeyModifiers::CONTROL));
        handle_event(&mut state, &key(KeyCode::Char('!'), KeyModifiers::NONE));
        assert_eq!(state.input, "alpha Xbeta!");
    }

    #[test]
    fn a_bare_h_is_still_typed() {
        let mut state = state_with_channel();
        for c in "oh".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert_eq!(state.input, "oh");
    }

    #[test]
    fn clear_removes_clearable_blocks() {
        let mut state = state_with_channel();
        emit_local(&mut state, HistoryKind::Help);
        emit_local(
            &mut state,
            HistoryKind::ServerInfo {
                text: "Welcome to Libera.Chat".into(),
            },
        );
        emit_local(
            &mut state,
            HistoryKind::ClientStatus {
                text: "keep".into(),
            },
        );
        assert_eq!(state.history.len(), 3);
        for c in "/clear".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        handle_event(&mut state, &key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            state.history.len(),
            1,
            "help block and welcome line removed, status kept"
        );
        assert!(matches!(
            state.history[0].kind,
            HistoryKind::ClientStatus { .. }
        ));
        assert_eq!(state.heights.len(), 1);
    }

    #[test]
    fn quit_command_queues_exit() {
        let mut state = state_with_channel();
        for c in "/quit".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        handle_event(&mut state, &key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(state.pending, vec![ClientToDaemon::Exit]);
        assert_eq!(state.should_quit, QuitKind::Exit);
    }

    #[test]
    fn event_appends_history_and_runs_hooks() {
        let mut state = state_with_channel();
        let item = HistoryItem::now(HistoryKind::Privmsg {
            nick: "n_ko".into(),
            userhost: None,
            target: "#diku".into(),
            text: "look at https://example.org".into(),
        });
        apply_msg(
            &mut state,
            &DaemonToClient::Event {
                seq: 7,
                item: item.clone(),
            },
        );
        assert_eq!(state.last_seq, 7);
        // The event itself plus the url-logger hook's status line.
        assert_eq!(state.history.len(), 2);
        assert_eq!(state.heights.len(), 2);
    }

    #[test]
    fn an_ignored_event_reaches_history_but_not_the_hooks() {
        let mut state = state_with_channel();
        state.snapshot.ignores = vec![irciii_proto::ignore::IgnoreRule {
            id: 1,
            spec: irciii_proto::ignore::IgnoreSpec {
                mask: Some("n_ko".into()),
                ..Default::default()
            },
        }];
        apply_msg(
            &mut state,
            &DaemonToClient::Event {
                seq: 7,
                item: HistoryItem::now(HistoryKind::Privmsg {
                    nick: "n_ko".into(),
                    userhost: None,
                    target: "#diku".into(),
                    text: "look at https://example.org".into(),
                }),
            },
        );
        // Kept in the log so /unignore can bring it back, but the url logger
        // must not have echoed the link it was told to hide.
        assert_eq!(state.history.len(), 1);
    }

    #[test]
    fn only_an_ignore_change_invalidates_the_height_cache() {
        let mut state = state_with_channel();
        let mut snapshot = state.snapshot.clone();
        let before = state.opts_gen;

        // An ordinary state push (a join, say) must not clear the cache.
        snapshot.targets[0].members.push("n_ko".into());
        apply_msg(&mut state, &DaemonToClient::State(snapshot.clone()));
        assert_eq!(state.opts_gen, before, "membership is not a render change");

        state.scroll_offset = 12;
        snapshot.ignores.push(irciii_proto::ignore::IgnoreRule {
            id: 1,
            spec: irciii_proto::ignore::IgnoreSpec::default(),
        });
        apply_msg(&mut state, &DaemonToClient::State(snapshot));
        assert_eq!(state.opts_gen, before + 1, "heights must be re-measured");
        assert_eq!(state.scroll_offset, 0, "hidden lines invalidate the offset");
    }

    #[test]
    fn multiline_input_expands_into_multiple_messages() {
        let mut state = state_with_channel();
        for c in "one".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        // Alt+Enter inserts a newline (promptui Input::Newline).
        handle_event(&mut state, &key(KeyCode::Enter, KeyModifiers::ALT));
        for c in "two".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        handle_event(&mut state, &key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            state.pending,
            vec![
                ClientToDaemon::Command(ClientCommand::Msg {
                    target: "#diku".into(),
                    text: "one".into(),
                }),
                ClientToDaemon::Command(ClientCommand::Msg {
                    target: "#diku".into(),
                    text: "two".into(),
                }),
            ]
        );
        assert!(state.input.is_empty());
        // The whole multi-line entry is one history item.
        assert_eq!(state.input_history, vec!["one\ntwo"]);
    }

    #[test]
    fn up_down_navigate_wrapped_or_multiline_content() {
        let mut state = state_with_channel();
        state.heights_width = 40;
        // A line longer than the wrap width: Up must NOT recall history.
        state.input_history.push("older entry".into());
        state.input = "a".repeat(60);
        handle_event(&mut state, &key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(
            state.input,
            "a".repeat(60),
            "wrapped line: Up navigates, not recalls"
        );
        assert_eq!(state.input_history_pos, None);

        // A short line: Up recalls.
        state.input = "hi".into();
        handle_event(&mut state, &key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(state.input, "older entry");
        assert_eq!(state.input_history_pos, Some(0));
    }

    #[test]
    fn editing_recalled_item_detaches_into_draft() {
        let mut state = state_with_channel();
        for c in "original".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        handle_event(&mut state, &key(KeyCode::Enter, KeyModifiers::NONE));
        handle_event(&mut state, &key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(state.input, "original");
        assert_eq!(state.input_history_pos, Some(0));

        // Editing detaches: the position resets, the original stays intact.
        handle_event(&mut state, &key(KeyCode::Char('!'), KeyModifiers::NONE));
        assert_eq!(state.input, "original!");
        assert_eq!(state.input_history_pos, None);
        assert_eq!(state.input_history, vec!["original"]);

        // Submitting the edit puts the copy on top of the stack.
        handle_event(&mut state, &key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(state.input_history, vec!["original", "original!"]);
    }

    #[test]
    fn input_history_up_down_with_draft() {
        let mut state = state_with_channel();
        for line in ["first", "second"] {
            for c in line.chars() {
                handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
            }
            handle_event(&mut state, &key(KeyCode::Enter, KeyModifiers::NONE));
        }
        // Start a draft, then browse back.
        for c in "dra".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        handle_event(&mut state, &key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(state.input, "second");
        handle_event(&mut state, &key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(state.input, "first");
        handle_event(&mut state, &key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(state.input, "first", "stops at the oldest entry");
        handle_event(&mut state, &key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(state.input, "second");
        handle_event(&mut state, &key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(state.input, "dra", "draft restored past the newest entry");
        assert_eq!(state.input_history_pos, None);
    }

    #[test]
    fn tab_completes_commands() {
        let mut state = state_with_channel();
        for c in "/con".chars() {
            handle_event(&mut state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        handle_event(&mut state, &key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(state.input, "/connect ", "unique match gets a space");

        state.input = "/n".into();
        state.cursor = state.input.len();
        handle_event(&mut state, &key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(
            state.input, "/n",
            "ambiguous nick/notice/names: no progress"
        );

        state.input = "/no".into();
        state.cursor = state.input.len();
        handle_event(&mut state, &key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(state.input, "/notice ");

        state.input = "/msg someone hi".into();
        state.cursor = state.input.len();
        handle_event(&mut state, &key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(
            state.input, "/msg someone hi",
            "no completion past the command"
        );
    }

    /// Type `line` and submit it.
    fn submit_line_of(state: &mut UiState, line: &str) {
        for c in line.chars() {
            handle_event(state, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        handle_event(state, &key(KeyCode::Enter, KeyModifiers::NONE));
    }

    /// A target as the daemon reports it.
    fn target(name: &str, kind: TargetKind) -> TargetInfo {
        TargetInfo {
            name: name.into(),
            kind,
            modes: String::new(),
            topic: None,
            members: Vec::new(),
        }
    }

    #[test]
    fn joining_and_querying_focus_what_they_opened() {
        let mut state = state_with_channel();
        submit_line_of(&mut state, "/join #rust");
        // Nothing to focus until the daemon confirms the join.
        assert_eq!(state.active_target_name(), "#diku");

        let mut snapshot = state.snapshot.clone();
        snapshot.targets.push(target("n_ko", TargetKind::Query));
        snapshot.targets.push(target("#rust", TargetKind::Channel));
        apply_msg(&mut state, &DaemonToClient::State(snapshot.clone()));
        assert_eq!(state.active_target_name(), "#rust");

        submit_line_of(&mut state, "/query n_ko");
        apply_msg(&mut state, &DaemonToClient::State(snapshot));
        assert_eq!(state.active_target_name(), "n_ko");
    }

    #[test]
    fn bare_part_leaves_the_active_channel_but_not_a_query() {
        let mut state = state_with_channel();
        submit_line_of(&mut state, "/part bye");
        assert_eq!(
            state.pending,
            vec![ClientToDaemon::Command(ClientCommand::Part {
                channel: "#diku".into(),
                reason: Some("bye".into()),
            })]
        );

        // A query has nothing to part: say so rather than send anything.
        state.pending.clear();
        state
            .snapshot
            .targets
            .push(target("n_ko", TargetKind::Query));
        state.set_active_target(2);
        submit_line_of(&mut state, "/part");
        assert!(state.pending.is_empty());
        assert!(matches!(
            state.history.last().map(|item| &item.kind),
            Some(HistoryKind::Error { .. })
        ));
    }

    #[test]
    fn bare_query_closes_the_active_query_and_otherwise_shows_its_usage() {
        let mut state = state_with_channel();
        submit_line_of(&mut state, "/query");
        assert!(state.pending.is_empty(), "no query to close in a channel");
        assert!(matches!(
            state.history.last().map(|item| &item.kind),
            Some(HistoryKind::CommandHelp { command }) if command == "query"
        ));

        state
            .snapshot
            .targets
            .push(target("n_ko", TargetKind::Query));
        state.set_active_target(2);
        submit_line_of(&mut state, "/query");
        assert_eq!(
            state.pending,
            vec![ClientToDaemon::Command(ClientCommand::Unquery {
                target: "n_ko".into(),
            })]
        );

        // Once the daemon drops it, the focus falls back to what is left.
        let mut snapshot = state.snapshot.clone();
        snapshot.targets.pop();
        apply_msg(&mut state, &DaemonToClient::State(snapshot));
        assert_eq!(state.active_target_name(), "#diku");
    }

    #[test]
    fn leaving_the_active_target_falls_back_to_another() {
        let mut state = state_with_channel();
        let mut snapshot = state.snapshot.clone();
        snapshot.targets.push(target("#rust", TargetKind::Channel));
        apply_msg(&mut state, &DaemonToClient::State(snapshot.clone()));
        state.set_active_target(2);
        assert_eq!(state.active_target_name(), "#rust");

        // The index outlives the target it named: it lands on whichever one
        // took the slot, or on the last remaining target.
        snapshot.targets.pop();
        apply_msg(&mut state, &DaemonToClient::State(snapshot.clone()));
        assert_eq!(state.active_target_name(), "#diku");

        snapshot.targets.clear();
        apply_msg(&mut state, &DaemonToClient::State(snapshot));
        assert_eq!(state.active_target_name(), "(status)");
    }

    #[test]
    fn snapshot_follows_first_target() {
        let mut state = UiState::new();
        assert_eq!(state.active_target, 0);
        let snapshot = state_with_channel().snapshot;
        apply_msg(&mut state, &DaemonToClient::Snapshot(snapshot));
        assert_eq!(state.active_target_name(), "#diku");
    }
}
