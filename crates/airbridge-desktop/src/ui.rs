use airbridge_core::SAMPLE_RATE;
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
    Frame,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{
    app::{
        jitter_label, App, Direction, Editor, Field, Live, Notice, OfferDirection, Overlay, Scroll,
    },
    audio::Phase,
    APP_NAME,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Field(Field),
    Choice(usize),
    Help,
    Close,
    Save,
    Cursor(usize),
}

pub struct View {
    hits: Vec<(Rect, Hit)>,
    theme: Theme,
}

impl View {
    pub fn new() -> Self {
        Self {
            hits: Vec::new(),
            theme: Theme::new(std::env::var_os("NO_COLOR").is_none()),
        }
    }

    pub fn click(&self, x: u16, y: u16) -> Option<Hit> {
        self.hits
            .iter()
            .find(|(area, _)| x >= area.x && x < area.right() && y >= area.y && y < area.bottom())
            .map(|(area, hit)| match hit {
                Hit::Cursor(start) => {
                    Hit::Cursor(start + usize::from(x - area.x).saturating_sub(2))
                }
                other => *other,
            })
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>, app: &mut App) {
        self.hits.clear();
        let area = frame.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let theme = self.theme;
        frame.render_widget(Block::default().style(theme.base), area);
        let width = area
            .width
            .saturating_sub(if area.width >= 30 { 4 } else { 0 })
            .min(94);
        let x = area.x + (area.width - width) / 2;
        let (state, state_style) = match app.live.as_ref().map(Live::phase) {
            None => ("", theme.dim),
            Some(Phase::Waiting) => ("Connecting", theme.strong),
            Some(Phase::Opening) => ("Opening audio", theme.strong),
            Some(Phase::Running) if app.live.as_ref().is_some_and(Live::waiting_for_audio) => {
                ("Waiting for audio", theme.strong)
            }
            Some(Phase::Running) => ("Streaming", theme.accent),
        };
        let header = Rect::new(x, area.y, width, 1);
        frame.render_widget(
            Block::default().style(theme.surface),
            Rect::new(area.x, area.y, area.width, 1),
        );
        let brand = APP_NAME;
        let icon = "▧";
        let show_brand = usize::from(width) >= brand.width() + 2;
        let mut title = vec![Span::styled(icon, theme.accent)];
        if show_brand {
            title.push(Span::styled(format!(" {brand}"), theme.strong));
        }
        frame.render_widget(Paragraph::new(Line::from(title)), header);
        let title_width = if show_brand { brand.width() + 2 } else { 1 };
        if !state.is_empty() && usize::from(width) >= title_width + state.width() + 2 {
            frame.render_widget(
                Paragraph::new(Span::styled(state, state_style)).right_aligned(),
                header,
            );
        }
        if area.height < 4 {
            return;
        }
        let mut y = header.bottom() + u16::from(area.height >= 10);
        let footer_y = area.bottom() - 1;
        let mut rows = Rows::new(usize::from(width), theme);
        if let Some(overlay) = &app.overlay {
            let title = match overlay {
                Overlay::Help => "VoiceOver Wi-Fi help",
                Overlay::Picker(picker) => picker.title,
                Overlay::Edit(editor) => editor.title(),
            };
            if footer_y.saturating_sub(y) >= 3 {
                frame.render_widget(
                    Paragraph::new(Line::styled(title, theme.panel)),
                    Rect::new(x, y, width, 1),
                );
                y += 1;
            } else {
                rows.heading(title);
            }
        } else if let Some((notice, is_error)) = match &app.notice {
            Some(Notice::Info(text)) => Some((*text, false)),
            Some(Notice::Error(text)) => Some((text.as_str(), true)),
            None => app
                .discovery_error
                .as_deref()
                .or(app.scan_error.as_deref())
                .map(|text| (text, true)),
        } {
            let (notice, style) = if is_error {
                (format!("Error · {notice}"), theme.error)
            } else {
                (notice.to_owned(), theme.accent)
            };
            let lines = wrap(&notice, usize::from(width));
            let limit = usize::from(footer_y.saturating_sub(y.saturating_add(3))).min(4);
            if lines.len() <= limit {
                for line in lines {
                    frame.render_widget(
                        Paragraph::new(Line::styled(line, style)),
                        Rect::new(x, y, width, 1),
                    );
                    y += 1;
                }
            } else {
                rows.note(&notice, style);
            }
        }

        let mut cursor = None;
        match &app.overlay {
            Some(Overlay::Help) => rows.help(),
            Some(Overlay::Picker(picker)) => {
                for (index, choice) in picker.choices.iter().enumerate() {
                    let mut label = choice.label.clone();
                    if picker.original == Some(index) {
                        label.push_str("  ✓ Current");
                    }
                    rows.action(&label, Hit::Choice(index), index == picker.index, false);
                    if !choice.detail.is_empty() {
                        rows.action_detail(
                            &choice.detail,
                            Hit::Choice(index),
                            index == picker.index,
                        );
                    }
                }
            }
            Some(Overlay::Edit(editor)) => cursor = Some(rows.editor(editor)),
            None => {
                if let Some(live) = &app.live {
                    rows.live(app, live);
                } else {
                    rows.setup(app);
                }
            }
        }

        let (scroll, focused) = match &app.overlay {
            Some(Overlay::Picker(picker)) => {
                (&mut app.overlay_scroll, Some(Hit::Choice(picker.index)))
            }
            Some(_) => (&mut app.overlay_scroll, cursor),
            None => (&mut app.body_scroll, Some(Hit::Field(app.focus))),
        };
        let capacity = usize::from(footer_y.saturating_sub(y));
        fit(scroll, &rows.rows, capacity, focused);
        let row_count = rows.rows.len();
        for (idx, row) in rows
            .rows
            .into_iter()
            .skip(scroll.offset)
            .take(capacity)
            .enumerate()
        {
            let rect = Rect::new(x, y + idx as u16, width, 1);
            if row.selected {
                frame.render_widget(Block::default().style(theme.focus), rect);
            }
            frame.render_widget(Paragraph::new(row.line), rect);
            if let Some(hit) = row.hit {
                self.hits.push((rect, hit));
            }
        }
        let hidden_above = scroll.offset > 0;
        let hidden_below = scroll.offset + capacity < row_count;
        let indicator = match (hidden_above, hidden_below) {
            (true, true) => "↕",
            (true, false) => "↑",
            (false, true) => "↓",
            _ => "",
        };
        let footer = Rect::new(area.x, footer_y, area.width, 1);
        frame.render_widget(Block::default().style(theme.surface), footer);
        let footer_content = Rect::new(x, footer_y, width, 1);
        self.footer(frame, footer_content, app, indicator);
    }

    fn footer(&mut self, frame: &mut Frame<'_>, area: Rect, app: &App, indicator: &str) {
        let segments: &[(&str, Option<Hit>)] = match &app.overlay {
            Some(Overlay::Edit(_)) => &[
                ("Esc Cancel", Some(Hit::Close)),
                ("Enter Save", Some(Hit::Save)),
                ("←/→ Cursor", None),
            ],
            Some(Overlay::Picker(_)) => &[
                ("Esc Back", Some(Hit::Close)),
                ("↑/↓ Move", None),
                ("Enter Select", None),
            ],
            Some(Overlay::Help) => &[("Esc Back", Some(Hit::Close)), ("PgUp/PgDn Scroll", None)],
            None if app.live.is_some() => &[
                ("F1 Help", Some(Hit::Help)),
                ("D Disconnect", Some(Hit::Field(Field::Disconnect))),
                ("Q Quit", None),
                ("Tab Move", None),
            ],
            None => &[
                ("F1 Help", Some(Hit::Help)),
                ("Tab Move", None),
                ("Enter Select", None),
                ("Q Quit", None),
            ],
        };
        let mut line = Line::default();
        let show_indicator = !indicator.is_empty() && area.width >= 12;
        let available = area.width - if show_indicator { 2 } else { 0 };
        let separator = "  ·  ";
        let mut used = 0;
        for (label, hit) in segments {
            let gap = if used == 0 {
                0
            } else {
                separator.width() as u16
            };
            let width = label.width() as u16;
            if used + gap + width > available {
                if used == 0 {
                    line.spans.push(Span::styled(*label, self.theme.accent));
                    if let Some(hit) = hit {
                        self.hits.push((area, *hit));
                    }
                }
                break;
            }
            if gap > 0 {
                line.spans.push(Span::styled(separator, self.theme.dim));
            }
            used += gap;
            if let Some(hit) = hit {
                self.hits
                    .push((Rect::new(area.x + used, area.y, width, 1), *hit));
            }
            let style = if hit.is_some() {
                self.theme.accent
            } else {
                self.theme.dim
            };
            line.spans.push(Span::styled(*label, style));
            used += width;
        }
        frame.render_widget(Paragraph::new(line), area);
        if show_indicator {
            frame.render_widget(
                Paragraph::new(Span::styled(indicator, self.theme.accent)).right_aligned(),
                area,
            );
        }
    }
}

fn fit(scroll: &mut Scroll, rows: &[Row], capacity: usize, focus: Option<Hit>) {
    if scroll.follow && capacity > 0 {
        if let Some(first) = rows
            .iter()
            .position(|row| row.hit.is_some() && row.hit == focus)
        {
            let last = rows
                .iter()
                .rposition(|row| row.hit == focus)
                .unwrap_or(first);
            if first < scroll.offset || last - first >= capacity {
                scroll.offset = first;
            } else if last >= scroll.offset + capacity {
                scroll.offset = last + 1 - capacity;
            }
        }
    }
    scroll.offset = scroll.offset.min(rows.len().saturating_sub(capacity));
}

#[derive(Clone, Copy)]
struct Theme {
    base: Style,
    dim: Style,
    strong: Style,
    accent: Style,
    error: Style,
    focus: Style,
    surface: Style,
    panel: Style,
    primary: Style,
    cursor: Style,
}

impl Theme {
    fn new(color: bool) -> Self {
        let plain = Style::default();
        let bold = plain.add_modifier(Modifier::BOLD);
        if !color {
            return Self {
                base: plain,
                dim: plain,
                strong: bold,
                accent: bold,
                error: bold,
                focus: plain.add_modifier(Modifier::REVERSED),
                surface: plain,
                panel: bold.add_modifier(Modifier::UNDERLINED),
                primary: bold.add_modifier(Modifier::UNDERLINED),
                cursor: plain
                    .remove_modifier(Modifier::REVERSED)
                    .add_modifier(Modifier::UNDERLINED),
            };
        }
        Self {
            base: plain
                .bg(Color::Rgb(15, 23, 30))
                .fg(Color::Rgb(232, 241, 243)),
            dim: plain.fg(Color::Rgb(166, 189, 201)),
            strong: bold.fg(Color::Rgb(239, 246, 247)),
            accent: bold.fg(Color::Rgb(134, 232, 204)),
            error: bold.fg(Color::Rgb(255, 177, 137)),
            focus: plain.bg(Color::Rgb(43, 66, 75)),
            surface: plain.bg(Color::Rgb(23, 35, 43)),
            panel: bold
                .fg(Color::Rgb(239, 246, 247))
                .add_modifier(Modifier::UNDERLINED),
            primary: bold
                .bg(Color::Rgb(134, 232, 204))
                .fg(Color::Rgb(15, 23, 30)),
            cursor: plain
                .bg(Color::Rgb(232, 241, 243))
                .fg(Color::Rgb(15, 23, 30)),
        }
    }
}

struct Row {
    line: Line<'static>,
    hit: Option<Hit>,
    selected: bool,
}

struct Rows {
    width: usize,
    theme: Theme,
    rows: Vec<Row>,
}

impl Rows {
    fn new(width: usize, theme: Theme) -> Self {
        Self {
            width: width.max(1),
            theme,
            rows: Vec::new(),
        }
    }

    fn line(&mut self, line: Line<'static>, hit: Option<Hit>, selected: bool) {
        self.rows.push(Row {
            line,
            hit,
            selected,
        });
    }

    fn note(&mut self, text: &str, style: Style) {
        for text in wrap(text, self.width) {
            self.line(Line::styled(text, style), None, false);
        }
    }

    fn blank(&mut self) {
        self.line(Line::default(), None, false);
    }

    fn heading(&mut self, title: &str) {
        self.note(title, self.theme.accent);
    }

    fn action(&mut self, title: &str, hit: Hit, selected: bool, primary: bool) {
        let prefix = match (self.width, selected) {
            (1 | 2, _) => "",
            (_, true) => "› ",
            (_, false) => "  ",
        };
        let inset = prefix.width();
        let style = if selected {
            self.theme.accent
        } else {
            self.theme.strong
        };
        if primary && title.width() + 4 <= self.width {
            self.line(
                Line::from(vec![
                    Span::styled(prefix, style),
                    Span::styled(format!(" {title} "), self.theme.primary),
                ]),
                Some(hit),
                selected,
            );
            return;
        }
        for (index, part) in wrap(title, self.width - inset).into_iter().enumerate() {
            let prefix = if index == 0 || inset == 0 {
                prefix
            } else {
                "  "
            };
            self.line(
                Line::styled(format!("{prefix}{}", part.trim_start()), style),
                Some(hit),
                selected,
            );
        }
    }

    fn action_detail(&mut self, detail: &str, hit: Hit, selected: bool) {
        let indent = if self.width > 4 { "    " } else { "" };
        for line in wrap(detail, self.width - indent.width()) {
            self.line(
                Line::styled(format!("{indent}{line}"), self.theme.dim),
                Some(hit),
                selected,
            );
        }
    }

    fn setting(&mut self, label: &str, value: &str, field: Field, focus: Field) {
        let selected = field == focus;
        let hit = Some(Hit::Field(field));
        let mark = if selected { "› " } else { "  " };
        let label_style = if selected {
            self.theme.accent
        } else {
            self.theme.strong
        };
        if self.width >= 48 {
            let value_column = 26;
            let lines = wrap(value, self.width - value_column);
            for (index, line) in lines.into_iter().enumerate() {
                let column = if index == 0 {
                    format!("{mark}{label:<23} ")
                } else {
                    " ".repeat(value_column)
                };
                self.line(
                    Line::from(vec![Span::styled(column, label_style), Span::raw(line)]),
                    hit,
                    selected,
                );
            }
        } else {
            for (index, line) in wrap(label, self.width.saturating_sub(2).max(1))
                .into_iter()
                .enumerate()
            {
                let prefix = if index == 0 { mark } else { "  " };
                self.line(
                    Line::styled(format!("{prefix}{line}"), label_style),
                    hit,
                    selected,
                );
            }
            self.action_detail(value, Hit::Field(field), selected);
        }
    }

    fn setup(&mut self, app: &App) {
        self.heading("Connect");
        let fields = app.fields();
        let action = |rows: &mut Self, label: &str, field, primary| {
            if fields.contains(&field) {
                rows.action(label, Hit::Field(field), app.focus == field, primary);
            }
        };
        if let Some(pending) = &app.pending {
            match pending.direction {
                OfferDirection::Incoming if fields.contains(&Field::Cancel) => {
                    self.note(
                        &format!("Connecting to {}…", pending.device.name),
                        self.theme.strong,
                    );
                }
                OfferDirection::Incoming => {
                    self.note(
                        &format!("{} wants to connect", pending.device.name),
                        self.theme.strong,
                    );
                    action(self, "Decline", Field::Decline, false);
                    action(self, "Accept", Field::Accept, true);
                }
                OfferDirection::Outgoing => {
                    self.note(
                        &format!("Waiting for {} to accept", pending.device.name),
                        self.theme.strong,
                    );
                    action(self, "Cancel request", Field::Cancel, false);
                }
            }
        } else {
            if app.peers.is_empty() && !app.retry {
                self.note(
                    "Looking for nearby devices on this network…",
                    self.theme.dim,
                );
            } else if !app.peers.is_empty() {
                self.note(
                    "Select a nearby device to send a connection request.",
                    self.theme.dim,
                );
            }
            let mut counts = std::collections::HashMap::new();
            for peer in &app.peers {
                *counts.entry(peer.name.as_str()).or_insert(0) += 1;
            }
            let mut ordinals = std::collections::HashMap::new();
            for (index, peer) in app.peers.iter().enumerate() {
                let mut label = peer.name.clone();
                if counts[peer.name.as_str()] > 1 {
                    let ordinal = ordinals.entry(peer.name.as_str()).or_insert(0);
                    *ordinal += 1;
                    label = format!("{ordinal}. {label}");
                }
                action(self, &label, Field::Peer(index), false);
            }
            action(self, app.retry_label(), Field::Retry, true);
        }
        self.blank();

        let setting = |rows: &mut Self, label: &str, value: &str, field| {
            if fields.contains(&field) {
                rows.setting(label, value, field, app.focus);
            } else {
                rows.note(&format!("{label}   {value}"), rows.theme.dim);
            }
        };
        let device_placeholder = if app.scanning() {
            "Scanning…"
        } else if app.scan_error.is_some() {
            "Unavailable"
        } else {
            "Select a device"
        };
        setting(
            self,
            "Audio direction",
            app.direction.title(),
            Field::Direction,
        );
        if app.direction.capture() {
            setting(
                self,
                "Capture source",
                &app.capture()
                    .map(|device| device.title())
                    .unwrap_or_else(|| device_placeholder.into()),
                Field::Capture,
            );
        }
        if app.direction.playback() {
            setting(
                self,
                "Playback output",
                &app.output()
                    .map(|device| device.title())
                    .unwrap_or_else(|| device_placeholder.into()),
                Field::Output,
            );
            setting(
                self,
                "Receive buffer target",
                &jitter_label(app.jitter),
                Field::Jitter,
            );
        }
        if app.direction == Direction::Duplex {
            setting(
                self,
                "Headphones",
                if app.headphones {
                    "[x] I am using headphones"
                } else {
                    "[ ] I am using headphones"
                },
                Field::Headphones,
            );
        }
        setting(
            self,
            "Local audio listen port",
            &app.audio_port.to_string(),
            Field::Port,
        );
        action(
            self,
            if app.scanning() {
                "Scanning sound devices…"
            } else {
                "Rescan sound devices"
            },
            Field::Refresh,
            false,
        );
    }

    fn live(&mut self, app: &App, live: &Live) {
        self.heading("Connect");
        self.note(
            &format!("{}  ·  {}", live.peer_name, app.direction.title()),
            self.theme.strong,
        );
        let phase = match live.phase() {
            Phase::Waiting => "Connecting to the selected device…",
            Phase::Opening => "Opening the selected audio route…",
            Phase::Running if live.waiting_for_audio() => {
                "Waiting for the connected device to send audio."
            }
            Phase::Running => "48 kHz · 16-bit stereo PCM",
        };
        self.note(phase, self.theme.dim);
        self.blank();
        self.action(
            "Disconnect  [D]",
            Hit::Field(Field::Disconnect),
            app.focus == Field::Disconnect,
            false,
        );
        self.blank();
        if let Some(capture) = &live.capture {
            self.note(&format!("Capture        {capture}"), self.theme.base);
        }
        if let Some(output) = &live.output {
            self.note(&format!("Playback       {output}"), self.theme.base);
            self.note(
                &format!("Receive buffer target  {}", jitter_label(app.jitter)),
                self.theme.base,
            );
        }
        self.blank();
        let stats = &live.stats;
        self.metrics(
            format!("Sent packets            {}", stats.sent_packets),
            format!("Received packets   {}", stats.received_packets),
        );
        self.metrics(
            format!("Lost packets            {}", stats.lost_packets),
            format!("Late packets       {}", stats.late_packets),
        );
        if live.output.is_some() {
            let queue_ms = stats.queued_frames as f32 * 1000.0 / SAMPLE_RATE as f32;
            self.metrics(
                format!("Playback underruns      {}", stats.playback_underruns),
                format!("Playback queue     {queue_ms:.1} ms"),
            );
        }
        let rtt = stats
            .rtt_ms
            .map(|ms| format!("{ms:.1} ms"))
            .unwrap_or_else(|| "—".into());
        if app.direction.capture() {
            self.metrics(
                format!("Local capture drops     {} frames", live.dropped_frames()),
                format!("Network round trip  {rtt}"),
            );
        } else {
            self.note(&format!("Network round trip      {rtt}"), self.theme.base);
        }
    }

    fn metrics(&mut self, left: String, right: String) {
        let column = if self.width >= 70 { self.width / 2 } else { 0 };
        if left.width() < column && right.width() <= self.width - column {
            self.note(&format!("{left:column$}{right}"), self.theme.base);
        } else {
            self.note(&left, self.theme.base);
            self.note(&right, self.theme.base);
        }
    }

    fn editor(&mut self, editor: &Editor) -> Hit {
        if editor.error.is_none() {
            self.note(
                "Enter the UDP port this device listens on for audio.",
                self.theme.dim,
            );
            self.blank();
        }
        let text: Vec<char> = editor.text.chars().collect();
        let limit = self.width.saturating_sub(4).max(1);
        let start = editor.cursor.saturating_add(1).saturating_sub(limit);
        let before: String = text[start..editor.cursor].iter().collect();
        let at_cursor = text.get(editor.cursor).copied().unwrap_or(' ').to_string();
        let after: String = text
            .iter()
            .skip(editor.cursor + 1)
            .take(limit.saturating_sub(before.width() + 1))
            .collect();
        let normal = if editor.replace {
            self.theme.accent.add_modifier(Modifier::UNDERLINED)
        } else {
            self.theme.accent
        };
        let hit = Hit::Cursor(start);
        self.line(
            Line::from(vec![
                Span::styled("› ", self.theme.accent),
                Span::styled(before, normal),
                Span::styled(at_cursor, self.theme.cursor),
                Span::styled(after, normal),
            ]),
            Some(hit),
            true,
        );
        if let Some(error) = editor.error {
            self.note(&format!("Error · {error}"), self.theme.error);
        }
        self.blank();
        self.action("Save", Hit::Save, false, true);
        self.note(
            "Click or use ← / → to place the cursor. Ctrl+A selects all.",
            self.theme.dim,
        );
        hit
    }

    fn help(&mut self) {
        self.heading("Controls");
        self.note("Tab / Shift+Tab or ↑ / ↓ move focus. Use Enter, Space, or click to activate a control. Scroll with the mouse wheel or PgUp / PgDn.", self.theme.base);
        self.note("F1 or ? opens help. Esc closes a panel or cancels an outgoing request. D disconnects an active session. Q or Ctrl+C quits.", self.theme.base);
        self.blank();
        self.heading("Connect");
        self.note("Connect both devices to the same local network. Select a nearby device to send a request. The recipient can accept or decline, and the sender can cancel while waiting.", self.theme.base);
        self.blank();
        self.heading("Audio directions");
        self.note("Send opens capture only. Choose Desktop to send the output mix from that device, or Input to send a microphone or line input. Receive opens playback only.", self.theme.base);
        self.note("Pair Send ↔ Receive or Duplex ↔ Duplex. Duplex requires an input such as a microphone and headphones on both ends. Desktop monitors are unavailable in duplex.", self.theme.base);
        self.blank();
        self.heading("Audio and network limits");
        self.note("A desktop monitor captures the whole selected output mix. Android follows its app playback-capture policy. Network round trip and the receive buffer target are separate from end-to-end audio delay.", self.theme.base);
    }
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    if text.width() <= width {
        return vec![text.to_owned()];
    }
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for word in text.split_whitespace() {
        if used > 0 && used + 1 + word.width() > width {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        if used > 0 {
            line.push(' ');
            used += 1;
        }
        for ch in word.chars() {
            let cols = ch.width().unwrap_or(0);
            if used > 0 && used + cols > width {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push(ch);
            used += cols;
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_port_editor_keeps_validation_with_the_input() {
        let editor = Editor {
            field: Field::Port,
            text: "70000".to_owned(),
            cursor: 5,
            replace: false,
            error: Some("Enter a port from 1 to 65535."),
        };
        // A 38×8 terminal leaves 34 columns and five rows below the panel heading.
        let mut rows = Rows::new(34, Theme::new(false));
        let cursor = rows.editor(&editor);
        let mut scroll = Scroll {
            offset: 0,
            follow: true,
        };
        fit(&mut scroll, &rows.rows, 5, Some(cursor));
        let visible = rows.rows[scroll.offset..]
            .iter()
            .take(5)
            .map(|row| row.line.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(visible.contains("› 70000"));
        assert!(visible.contains("Error · Enter a port from 1 to 65535."));
    }
}
