use std::{sync::Arc, time::{Duration, Instant}};

use airbridge_core::{
    discovery::{Device as Peer, DeviceKind},
    MediaAction, MediaPlayer,
};
use crossterm::style::Colored;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Paragraph},
    Frame,
};
use unicode_width::UnicodeWidthStr;

use crate::{
    app::{
        media_actions, media_time, seek_window, App, Direction, DisplayedMetrics, Field, Live,
        MediaAdvance, MediaControlLayout, MediaTimelineShape, Notice, OfferDirection, Overlay,
        Page, Picker, RecoveryMediaRow, Scroll, UNKNOWN_MEDIA_TIME,
    },
    service::{ServiceState, ServiceStatus},
    APP_NAME,
};

const AUDIO_CONTROLS_GLYPH: &str = "≡";
const CONNECT_GLYPH: &str = "⛓";
const DISCONNECT_GLYPH: &str = "⊂⋰⊃";
const SEEK_REMAINDER: &str = "▒";
const SEEK_BLOCKS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
const PROGRESS_FRAME_MIN: Duration = Duration::from_millis(50);
const NANOS_PER_MILLISECOND: u64 = 1_000_000;
const TRANSITION_DURATION: Duration = Duration::from_millis(160);
const TRANSITION_FRAME: Duration = Duration::from_millis(32);
const TRANSITION_DARKENING: u16 = 84;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Field(Field),
    Choice(usize),
    Help,
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Page(Page),
    Help(Page),
    Picker(Page, &'static str),
}

impl Screen {
    fn current(app: &App) -> Self {
        match &app.overlay {
            Some(Overlay::Help) => Self::Help(app.page),
            Some(Overlay::Picker(picker)) => Self::Picker(app.page, picker.title),
            None => Self::Page(app.page),
        }
    }
}

#[derive(Default)]
struct Transition {
    colorless: bool,
    screen: Option<Screen>,
    ends: Option<Instant>,
    next_frame: Option<Instant>,
}

impl Transition {
    fn shade(&mut self, screen: Screen, now: Instant) -> Option<u16> {
        if self.screen.replace(screen).is_some_and(|old| old != screen) {
            self.ends = Some(now + TRANSITION_DURATION);
        }
        let ends = self.ends.filter(|&ends| now < ends);
        self.next_frame = ends.map(|ends| (now + TRANSITION_FRAME).min(ends));
        self.ends = ends;
        ends.map(|ends| {
            let remaining = ends.duration_since(now).as_millis();
            let duration = TRANSITION_DURATION.as_millis();
            256 - (u128::from(TRANSITION_DARKENING) * remaining.pow(2) / duration.pow(2)) as u16
        })
    }
}

fn shaded(color: Color, shade: u16) -> Color {
    match color {
        Color::Rgb(red, green, blue) => {
            let channel = |value| (u16::from(value) * shade / 256) as u8;
            Color::Rgb(channel(red), channel(green), channel(blue))
        }
        other => other,
    }
}

fn dim_unrevealed_rows(buffer: &mut Buffer, body: Rect, shade: u16) {
    let Some(last) = (body.y..body.bottom())
        .rfind(|&y| (body.x..body.right()).any(|x| buffer[(x, y)].symbol() != " "))
    else {
        return;
    };
    let height = u32::from(last - body.y + 1);
    let dimmed = (height * u32::from(256 - shade)).div_ceil(u32::from(TRANSITION_DARKENING));
    let first_dimmed = last + 1 - dimmed as u16;
    for y in first_dimmed..=last {
        for x in body.x..body.right() {
            let modifiers = &mut buffer[(x, y)].modifier;
            // SGR 22 resets both intensities. Keeping them mutually exclusive
            // lets the terminal restore bold as each row reaches full intensity.
            modifiers.remove(Modifier::BOLD);
            modifiers.insert(Modifier::DIM);
        }
    }
}

pub struct View {
    hits: Vec<(Rect, Hit)>,
    pointer: Option<(u16, u16)>,
    pointer_hit: Option<Hit>,
    pointer_scene: Option<(Screen, Option<String>)>,
    refresh_started: Option<Instant>,
    transition: Option<Transition>,
    next_media_frame: Option<Instant>,
    media_control_owner: Arc<()>,
    theme: Theme,
}

impl View {
    pub fn new() -> Self {
        Self::with_motion(
            !std::env::var("VOW_REDUCED_MOTION").is_ok_and(|value| value == "1"),
            Colored::ansi_color_disabled(),
        )
    }

    fn with_motion(enabled: bool, colorless: bool) -> Self {
        let theme = Theme::new();
        Self {
            hits: Vec::new(),
            pointer: None,
            pointer_hit: None,
            pointer_scene: None,
            refresh_started: None,
            transition: enabled.then_some(Transition {
                colorless,
                ..Transition::default()
            }),
            next_media_frame: None,
            media_control_owner: Arc::new(()),
            theme: if colorless {
                theme.without_colors()
            } else {
                theme
            },
        }
    }

    pub fn next_animation_frame(&self) -> Option<Instant> {
        self.transition
            .as_ref()
            .and_then(|transition| transition.next_frame)
            .into_iter()
            .chain(self.next_media_frame)
            .min()
    }

    pub fn hit_at(&self, x: u16, y: u16) -> Option<Hit> {
        self.hits
            .iter()
            .find(|(area, _)| x >= area.x && x < area.right() && y >= area.y && y < area.bottom())
            .map(|(_, hit)| *hit)
    }

    pub fn set_pointer(&mut self, pointer: Option<(u16, u16)>) -> bool {
        let changed = self.pointer != pointer;
        self.pointer = pointer;
        self.pointer_hit = pointer.and_then(|(x, y)| self.hit_at(x, y));
        changed
    }

    pub fn hovered_hit(&self) -> Option<Hit> {
        self.pointer
            .and_then(|(x, y)| self.hit_at(x, y))
            .filter(|hit| Some(*hit) == self.pointer_hit)
    }

    pub fn seek_offset(&self, player_id: u32, column: u16) -> Option<(u16, u16)> {
        self.track_offset(Field::Seek(player_id), column)
    }

    pub fn preference_offset(&self, column: u16) -> Option<(u16, u16)> {
        self.track_offset(Field::PlaybackPriority, column)
    }

    fn track_offset(&self, field: Field, column: u16) -> Option<(u16, u16)> {
        self.hits.iter().find_map(|(area, hit)| {
            (*hit == Hit::Field(field) && area.width > 1).then(|| {
                let extent = area.width - 1;
                (column.saturating_sub(area.x).min(extent), extent)
            })
        })
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>, app: &mut App, service: &ServiceStatus) {
        self.draw_at(frame, app, service, Instant::now());
    }

    fn draw_at(
        &mut self,
        frame: &mut Frame<'_>,
        app: &mut App,
        service: &ServiceStatus,
        now: Instant,
    ) {
        app.sync_service_controls(service);
        app.bind_media_control_view(&self.media_control_owner);
        let scene = (
            Screen::current(app),
            app.peer_audio_device().map(|peer| peer.id.clone()),
        );
        if self.pointer_scene.as_ref() != Some(&scene) {
            self.set_pointer(None);
        }
        self.pointer_scene = Some(scene);
        self.hits.clear();
        self.next_media_frame = None;
        let area = frame.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        frame.render_widget(Block::default().style(self.theme.base), area);
        let refresh_icon = self.refresh_icon(app.nearby_refreshing());
        let body = self.layout(frame, app, service, refresh_icon, now);
        if self.pointer.is_some() && self.hovered_hit().is_none() {
            self.set_pointer(None);
        }
        let hovered = self.hovered_hit();
        let focused = match &app.overlay {
            Some(Overlay::Picker(picker)) => Some(Hit::Choice(picker.index)),
            Some(Overlay::Help) => None,
            None => Some(Hit::Field(app.focus)),
        };
        let selecting_time = app.editing_control();
        if let Some(selected) = if selecting_time {
            focused
        } else {
            hovered.or(focused)
        } {
            for (rect, _) in self.hits.iter().filter(|(_, hit)| *hit == selected) {
                if matches!(
                    selected,
                    Hit::Field(Field::Seek(_) | Field::PlaybackPriority)
                ) {
                    self.highlight_seek_track(frame.buffer_mut(), *rect);
                } else {
                    frame
                        .buffer_mut()
                        .set_style(*rect, self.theme.selected_action);
                }
            }
        }
        // Style the painted body so transitions never displace hit targets or focus.
        let Some(transition) = self.transition.as_mut() else {
            return;
        };
        let Some(shade) = transition.shade(Screen::current(app), now) else {
            return;
        };
        let buffer = frame.buffer_mut();
        if transition.colorless {
            dim_unrevealed_rows(buffer, body, shade);
        } else {
            for y in body.y..body.bottom() {
                for x in body.x..body.right() {
                    let cell = &mut buffer[(x, y)];
                    cell.fg = shaded(cell.fg, shade);
                    cell.bg = shaded(cell.bg, shade);
                }
            }
        }
    }

    fn highlight_seek_track(&self, buffer: &mut Buffer, area: Rect) {
        if let (Some(active), Some(remaining)) = (self.theme.selected_action.bg, self.theme.dim.fg)
        {
            // Keep the fractional block's left edge filled when the track is selected.
            for x in area.x..area.right() {
                let cell = &mut buffer[(x, area.y)];
                cell.fg = if cell.symbol() == SEEK_REMAINDER {
                    remaining
                } else {
                    active
                };
            }
        } else {
            buffer.set_style(area, Style::default().add_modifier(Modifier::REVERSED));
        }
    }

    fn refresh_icon(&mut self, refreshing: bool) -> &'static str {
        if !refreshing {
            self.refresh_started = None;
            return "↻";
        }
        if self.transition.is_none() {
            return "…";
        }
        const FRAMES: [&str; 8] = ["↑", "↗", "→", "↘", "↓", "↙", "←", "↖"];
        let start = self.refresh_started.get_or_insert_with(Instant::now);
        let frame = start.elapsed().as_millis() / 120;
        FRAMES[(frame % FRAMES.len() as u128) as usize]
    }

    fn layout(
        &mut self,
        frame: &mut Frame<'_>,
        app: &mut App,
        service: &ServiceStatus,
        refresh_icon: &str,
        now: Instant,
    ) -> Rect {
        let area = frame.area();
        let theme = self.theme;
        let width = area
            .width
            .saturating_sub(if area.width >= 32 { 4 } else { 0 })
            .min(80);
        let x = area.x + (area.width - width) / 2;
        let header_height = self.header(frame, area, x, width, app);
        if area.height < 4 {
            return Rect::default();
        }
        let footer_y = area.bottom() - 1;
        let mut y = area.y + header_height + u16::from(area.height >= 13);
        if app.status_is_stale()
            && matches!(app.overlay, Some(Overlay::Picker(_)))
            && y < footer_y
        {
            // Keep stale status visible even when the retained picker scrolls.
            frame.render_widget(
                Paragraph::new(Line::styled(
                    clip("Last known status", usize::from(width)),
                    theme.strong,
                )),
                Rect::new(x, y, width, 1),
            );
            y += 1;
        }
        let body = Rect::new(x, y, width, footer_y.saturating_sub(y));
        let sheet = match (&app.overlay, app.page) {
            (Some(Overlay::Picker(picker)), _) => Some((picker.title, 72)),
            (None, Page::PeerAudio) => Some(("Audio controls", 58)),
            (None, Page::Settings) => Some(("Settings", 66)),
            (None, Page::About) => Some(("About", 46)),
            _ => None,
        };
        if let Some((title, max_width)) = sheet {
            let indicator = self.sheet(frame, body, app, service, title, max_width);
            self.footer_bar(frame, area, x, width, app, indicator);
            return body;
        }
        let mut rows = Rows::new(usize::from(width), theme);
        if matches!(app.overlay, Some(Overlay::Help)) {
            if footer_y.saturating_sub(y) >= 3 {
                frame.render_widget(
                    Paragraph::new(Line::styled("Help", theme.strong)),
                    Rect::new(x, y, width, 1),
                );
                y += 1;
            } else {
                rows.heading("Help");
            }
        } else if let Some((notice, style)) = notice(app, theme) {
            let lines = wrap(&notice, usize::from(width));
            let limit = usize::from(footer_y.saturating_sub(y.saturating_add(3))).min(2);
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
        rows.compact = footer_y.saturating_sub(y) < 5;

        match &app.overlay {
            Some(Overlay::Help) => {
                rows.note(
                    "Tab / ↑ / ↓ move · Enter / Space select · Esc closes",
                    theme.base,
                );
                rows.note("← / → move between header buttons", theme.base);
                rows.note(
                    "In Settings, ← / → also moves through controls and output choices",
                    theme.base,
                );
                rows.note("↻ Refresh nearby devices", theme.base);
                rows.note("≡ Audio controls · ⛓ Connect · ⊂⋰⊃ Disconnect", theme.base);
                rows.note("Move pointer to select · Click to activate", theme.base);
                rows.note("Wheel or PgUp / PgDn scroll", theme.base);
                rows.note("A About · D disconnects · Q or Ctrl+C quits", theme.base);
                rows.note(
                    "On a seek slider, Enter edits and ← / → adjusts the time",
                    theme.base,
                );
                rows.blank();
                rows.note("Route desktop apps to VOW for two-way audio. Microphone needs headphones while receiving.", theme.base);
            }
            Some(Overlay::Picker(_)) => unreachable!("pickers are rendered as sheets"),
            None => match app.page {
                Page::Home => rows.home(app, refresh_icon, now),
                Page::Connections => rows.connections(app),
                Page::PeerAudio | Page::About | Page::Settings => {
                    unreachable!("sheets are rendered above")
                }
            },
        }

        let (scroll, focused) = match &app.overlay {
            Some(Overlay::Help) => (&mut app.overlay_scroll, None),
            _ => (&mut app.body_scroll, Some(Hit::Field(app.focus))),
        };
        let bounds = Rect::new(x, y, width, footer_y.saturating_sub(y));
        let indicator = self.draw_rows(frame, bounds, rows.rows, scroll, focused);
        self.footer_bar(frame, area, x, width, app, indicator);
        body
    }

    fn sheet(
        &mut self,
        frame: &mut Frame<'_>,
        bounds: Rect,
        app: &mut App,
        service: &ServiceStatus,
        title: &str,
        max_width: u16,
    ) -> &'static str {
        if bounds.height == 0 {
            return "";
        }
        let theme = self.theme;
        let width = bounds.width.min(max_width);
        let x = bounds.x + (bounds.width - width) / 2;
        let padding = match width {
            0..=3 => 0,
            4..=23 => 1,
            _ => 2,
        };
        let bordered = bounds.height >= 4 && width >= 9;
        let border_rows = u16::from(bordered);
        let text_width = width - padding * 2;
        let mut rows = Rows::new(usize::from(text_width), theme);
        if !bordered {
            rows.heading(title);
        }
        let (scroll, focused) = if let Some(Overlay::Picker(picker)) = &app.overlay {
            rows.picker(picker);
            (&mut app.overlay_scroll, Hit::Choice(picker.index))
        } else {
            if let Some((notice, style)) = notice(app, theme) {
                rows.note(&notice, style);
            }
            match app.page {
                Page::PeerAudio => rows.peer_audio(app),
                Page::Settings => {
                    rows.daemon(service);
                    rows.audio(app);
                }
                Page::About => rows.about(app),
                _ => unreachable!("only Settings and About are sheets"),
            }
            (&mut app.body_scroll, Hit::Field(app.focus))
        };
        let height =
            (rows.rows.len() + usize::from(border_rows) * 2).min(usize::from(bounds.height)) as u16;
        let surface = Rect::new(x, bounds.y, width, height);
        let block = if bordered {
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(theme.border)
                .title(Line::styled(format!(" {title} "), theme.strong))
        } else {
            Block::default()
        };
        frame.render_widget(block, surface);
        let contents = Rect::new(
            x + padding,
            bounds.y + border_rows,
            text_width,
            height - border_rows * 2,
        );
        self.draw_rows(frame, contents, rows.rows, scroll, Some(focused))
    }

    fn draw_rows(
        &mut self,
        frame: &mut Frame<'_>,
        bounds: Rect,
        rows: Vec<Row>,
        scroll: &mut Scroll,
        focused: Option<Hit>,
    ) -> &'static str {
        let capacity = usize::from(bounds.height);
        fit(scroll, &rows, capacity, focused);
        let row_count = rows.len();
        for (idx, row) in rows
            .into_iter()
            .skip(scroll.offset)
            .take(capacity)
            .enumerate()
        {
            let rect = Rect::new(bounds.x, bounds.y + idx as u16, bounds.width, 1);
            frame.render_widget(Paragraph::new(row.line), rect);
            self.next_media_frame = self
                .next_media_frame
                .into_iter()
                .chain(row.next_update)
                .min();
            for target in row.targets {
                let hit_area = Rect::new(rect.x + target.start, rect.y, target.width, 1);
                self.hits.push((hit_area, target.hit));
            }
        }
        let hidden_above = scroll.offset > 0;
        let hidden_below = scroll.offset + capacity < row_count;
        match (hidden_above, hidden_below) {
            (true, true) => "↕",
            (true, false) => "↑",
            (false, true) => "↓",
            _ => "",
        }
    }

    fn footer_bar(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        x: u16,
        width: u16,
        app: &App,
        indicator: &str,
    ) {
        let footer_y = area.bottom() - 1;
        let footer_content = Rect::new(x, footer_y, width, 1);
        self.footer(frame, footer_content, app, indicator);
    }

    fn header(&mut self, frame: &mut Frame<'_>, area: Rect, x: u16, width: u16, app: &App) -> u16 {
        let show_nav = app.overlay.is_none() && width >= 5 && (width >= 34 || area.height >= 2);
        let height = if show_nav && width < 34 && area.height >= 2 {
            2
        } else {
            1
        };
        if !show_nav || height == 2 || width >= 34 {
            let clickable =
                app.overlay.is_none() && matches!(app.page, Page::Home | Page::Connections);
            let logo_width = width.min((APP_NAME.width() + 4) as u16);
            let logo = Rect::new(x + (width - logo_width) / 2, area.y, logo_width, 1);
            frame.render_widget(
                Paragraph::new(clip(APP_NAME, usize::from(logo_width)))
                    .style(self.theme.strong)
                    .centered(),
                logo,
            );
            if clickable {
                self.hits.push((logo, Hit::Field(Field::About)));
            }
        }
        if show_nav {
            let y = area.y + height - 1;
            let compact = width < 17;
            let settings = if compact { "⚙" } else { "Settings" };
            let back = if compact { "‹" } else { "‹ Back" };
            let padding = if width >= 8 { 2 } else { 0 };
            let (label, field) = match app.page {
                Page::Home => (settings, Field::Settings),
                Page::Connections => (if compact { back } else { "‹ Home" }, Field::Home),
                Page::PeerAudio | Page::Settings | Page::About => (back, Field::Home),
            };
            let size = label.width() as u16 + padding;
            self.button(
                frame,
                Rect::new(x, y, size, 1),
                label,
                Some(Hit::Field(field)),
            );
            let right = match app.page {
                Page::Home => Some((
                    if width >= 28 {
                        "Connections"
                    } else if compact {
                        CONNECT_GLYPH
                    } else {
                        "Links"
                    },
                    Field::Connections,
                )),
                Page::Connections => Some((settings, Field::Settings)),
                _ => None,
            };
            if let Some((right_label, right_field)) = right {
                let right_size = right_label.width() as u16 + padding;
                if width >= size + right_size {
                    self.button(
                        frame,
                        Rect::new(x + width - right_size, y, right_size, 1),
                        right_label,
                        Some(Hit::Field(right_field)),
                    );
                }
            }
        }
        height
    }

    fn button(&mut self, frame: &mut Frame<'_>, rect: Rect, label: &str, hit: Option<Hit>) {
        let style = if hit.is_some() {
            self.theme.button
        } else {
            self.theme.dim
        };
        frame.render_widget(
            Paragraph::new(clip(label, usize::from(rect.width)))
                .style(style)
                .centered(),
            rect,
        );
        if let Some(hit) = hit {
            self.hits.push((rect, hit));
        }
    }

    fn footer(&mut self, frame: &mut Frame<'_>, area: Rect, app: &App, indicator: &str) {
        let seeking = app.keyboard_seeking();
        let row_action = match app.focus {
            Field::PeerAudio | Field::SavedPeerAudio(_) => Some("Enter Audio controls"),
            Field::Peer(_) => Some("Enter Connect"),
            Field::Disconnect => Some("Enter Disconnect"),
            _ => None,
        };
        let action_segments = [
            (row_action.unwrap_or_default(), None),
            ("Tab Move", None),
            ("F1 Help", Some(Hit::Help)),
        ];
        let media_feedback = (app.page == Page::Home)
            .then(|| app.media_pending_feedback())
            .flatten();
        let media_segments = [
            (media_feedback.unwrap_or_default(), None),
            ("Tab Move", None),
            ("F1 Help", Some(Hit::Help)),
        ];
        let show_indicator = !indicator.is_empty() && area.width >= 12;
        let available = area.width - if show_indicator { 2 } else { 0 };
        let separator = "  ·  ";
        let picker_back = ("Esc Back", Some(Hit::Close));
        let picker_apply = ("Enter Apply", None);
        let picker_move = if app.page == Page::Settings {
            "←/→/↑/↓ Move"
        } else {
            "↑/↓ Move"
        };
        let full_picker = [picker_back, (picker_move, None), picker_apply];
        let compact_picker = [picker_apply, picker_back];
        let segments: &[(&str, Option<Hit>)] = match &app.overlay {
            Some(Overlay::Help) => &[("Esc Back", Some(Hit::Close))],
            Some(Overlay::Picker(_)) => {
                let full_width = full_picker.iter().map(|(label, _)| label.width()).sum::<usize>()
                    + 2 * separator.width();
                if full_width <= usize::from(available) {
                    &full_picker
                } else {
                    &compact_picker
                }
            }
            None if app.focus == Field::PlaybackPriority => &[
                ("←/→ Adjust", None),
                ("PgUp/PgDn ±10", None),
                ("Esc Close", Some(Hit::Field(Field::Home))),
            ],
            None if app.page == Page::Settings => &[
                ("Esc Close", Some(Hit::Field(Field::Home))),
                ("←/→ Move", None),
                ("Tab Move", None),
                ("F1 Help", Some(Hit::Help)),
            ],
            None if app.page == Page::PeerAudio
                && matches!(
                    app.focus,
                    Field::PeerPlaybackGain
                        | Field::PeerSendCodec
                        | Field::PeerSendBitrate
                        | Field::PeerSendChannels
                        | Field::PeerOpusSignal
                ) =>
            {
                &[
                    ("Enter Change", None),
                    ("Esc Close", Some(Hit::Field(Field::Home))),
                    ("Tab Move", None),
                ]
            }
            None if matches!(app.page, Page::PeerAudio | Page::About) => &[
                ("Esc Close", Some(Hit::Field(Field::Home))),
                ("F1 Help", Some(Hit::Help)),
                ("Tab Move", None),
            ],
            None if seeking => &[
                ("Enter Seek", None),
                ("←/→ Adjust", None),
                ("Esc Cancel", None),
            ],
            None if row_action.is_some() => &action_segments,
            None if media_feedback.is_some() => &media_segments,
            None => &[
                ("F1 Help", Some(Hit::Help)),
                ("Tab Move", None),
                ("Q Quit", None),
            ],
        };
        let mut line = Line::default();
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
                    line.spans.push(Span::styled(*label, self.theme.link));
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
                self.theme.link
            } else {
                self.theme.dim
            };
            line.spans.push(Span::styled(*label, style));
            used += width;
        }
        frame.render_widget(Paragraph::new(line), area);
        if show_indicator {
            frame.render_widget(
                Paragraph::new(Span::styled(indicator, self.theme.strong)).right_aligned(),
                area,
            );
        }
    }
}

fn notice(app: &App, theme: Theme) -> Option<(String, Style)> {
    match app.visible_notice() {
        Some(Notice::Info(text)) => Some(((*text).to_owned(), theme.strong)),
        Some(Notice::Error(text)) => Some((format!("Error · {text}"), theme.strong)),
        None => match app.page {
            Page::Home => app
                .discovery_error
                .as_ref()
                .map(|_| "Could not find nearby devices. Try Refresh."),
            Page::Settings => app
                .scan_error
                .as_ref()
                .map(|_| "Sound device scan failed. Rescan sound devices."),
            Page::Connections | Page::PeerAudio | Page::About => None,
        }
        .map(|text| (format!("Error · {text}"), theme.strong)),
    }
}

fn fit(scroll: &mut Scroll, rows: &[Row], capacity: usize, focus: Option<Hit>) {
    if scroll.follow && capacity > 0 {
        let has_target = |row: &Row| row.targets.iter().any(|target| Some(target.hit) == focus);
        let matches_focus =
            |row: &Row| has_target(row) || (focus.is_some() && row.focus_group == focus);
        if let Some(first) = rows.iter().position(matches_focus) {
            let last = rows.iter().rposition(matches_focus).unwrap_or(first);
            if last - first >= capacity {
                // A very short viewport must still show the adjustable bar; keep
                // as much of its noninteractive label above it as fits.
                let action = rows.iter().position(has_target).unwrap_or(last);
                scroll.offset = action.saturating_sub(capacity - 1).max(first);
            } else if first < scroll.offset {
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
    link: Style,
    button: Style,
    primary: Style,
    connected_action: Style,
    selected_action: Style,
    border: Style,
}

impl Theme {
    fn new() -> Self {
        let plain = Style::default().fg(Color::Rgb(222, 222, 222));
        let bold = plain.add_modifier(Modifier::BOLD);
        let button = Style::default()
            .fg(Color::Rgb(235, 235, 235))
            .bg(Color::Rgb(61, 61, 61));
        Self {
            base: plain.bg(Color::Rgb(0, 0, 0)),
            dim: Style::default().fg(Color::Rgb(166, 166, 166)),
            strong: bold.fg(Color::Rgb(241, 241, 241)),
            link: Style::default()
                .fg(Color::Rgb(203, 203, 203))
                .add_modifier(Modifier::UNDERLINED),
            button,
            primary: button.add_modifier(Modifier::BOLD),
            connected_action: button.bg(Color::Rgb(87, 87, 87)),
            selected_action: Style::default()
                .fg(Color::Rgb(24, 24, 24))
                .bg(Color::Rgb(255, 255, 255))
                .add_modifier(Modifier::BOLD)
                .remove_modifier(Modifier::DIM | Modifier::REVERSED),
            border: Style::default().fg(Color::Rgb(120, 120, 120)),
        }
    }

    fn without_colors(mut self) -> Self {
        // Under NO_COLOR, Crossterm can turn a color change into an empty SGR
        // reset. Omit colors at the source to preserve intensity attributes.
        for style in [
            &mut self.base,
            &mut self.dim,
            &mut self.strong,
            &mut self.link,
            &mut self.button,
            &mut self.primary,
            &mut self.connected_action,
            &mut self.selected_action,
            &mut self.border,
        ] {
            style.fg = None;
            style.bg = None;
        }
        self.selected_action = self.selected_action.add_modifier(Modifier::REVERSED);
        self
    }
}

struct Row {
    line: Line<'static>,
    targets: Vec<RowTarget>,
    next_update: Option<Instant>,
    focus_group: Option<Hit>,
}

impl Row {
    fn device_action(&mut self, label: String, style: Style, field: Option<Field>) {
        if let Some(field) = field {
            self.targets.push(RowTarget {
                hit: Hit::Field(field),
                start: self.line.width() as u16,
                width: label.width() as u16,
            });
        }
        self.line.spans.push(Span::styled(label, style));
    }
}

struct RowTarget {
    hit: Hit,
    start: u16,
    width: u16,
}

#[derive(Clone, Copy)]
enum DeviceActions {
    Link {
        field: Option<Field>,
        audio: Option<Field>,
        connected: bool,
    },
    Forget(Field),
}

struct Rows {
    width: usize,
    theme: Theme,
    rows: Vec<Row>,
    compact: bool,
}

impl Rows {
    fn new(width: usize, theme: Theme) -> Self {
        Self {
            width: width.max(1),
            theme,
            rows: Vec::new(),
            compact: false,
        }
    }

    fn line(&mut self, line: Line<'static>, hit: Option<Hit>) {
        self.updating_line(line, hit, None);
    }

    fn updating_line(
        &mut self,
        line: Line<'static>,
        hit: Option<Hit>,
        next_update: Option<Instant>,
    ) {
        self.rows.push(Row {
            line,
            targets: hit
                .map(|hit| RowTarget {
                    hit,
                    start: 0,
                    width: self.width as u16,
                })
                .into_iter()
                .collect(),
            next_update,
            focus_group: None,
        });
    }

    fn note(&mut self, text: &str, style: Style) {
        self.updating_note(text, style, None);
    }

    fn updating_note(&mut self, text: &str, style: Style, next_update: Option<Instant>) {
        for text in wrap(text, self.width) {
            self.updating_line(Line::styled(text, style), None, next_update);
        }
    }

    fn blank(&mut self) {
        self.line(Line::default(), None);
    }

    fn heading(&mut self, title: &str) {
        self.note(title, self.theme.strong);
    }

    fn action(&mut self, title: &str, hit: Hit, selected: bool, primary: bool) {
        let prefix = match (self.width, selected) {
            (1 | 2, _) => "",
            (_, true) => "› ",
            (_, false) => "  ",
        };
        let inset = prefix.width();
        let style = if selected {
            self.theme.primary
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
            );
        }
    }

    fn action_detail(&mut self, detail: &str, hit: Hit) {
        let indent = if self.width > 4 { "    " } else { "" };
        for line in wrap(detail, self.width - indent.width()) {
            self.line(
                Line::styled(format!("{indent}{line}"), self.theme.dim),
                Some(hit),
            );
        }
    }

    fn picker(&mut self, picker: &Picker) {
        for (index, choice) in picker.choices.iter().enumerate() {
            let hit = Hit::Choice(index);
            let label = if picker.original == Some(index) {
                format!("{}  ✓ Current", choice.label)
            } else {
                choice.label.clone()
            };
            self.action(&label, hit, index == picker.index, false);
            if !choice.detail.is_empty() {
                self.action_detail(&choice.detail, hit);
                if index + 1 < picker.choices.len() {
                    self.blank();
                }
            }
        }
    }

    fn setting(&mut self, label: &str, value: &str, field: Field, focus: Field) {
        let selected = field == focus;
        let hit = Some(Hit::Field(field));
        let mark = match (self.width, selected) {
            (1 | 2, _) => "",
            (_, true) => "› ",
            (_, false) => "  ",
        };
        let label_style = if selected {
            self.theme.primary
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
                );
            }
        } else {
            for (index, line) in wrap(label, self.width - mark.width())
                .into_iter()
                .enumerate()
            {
                let prefix = if index == 0 || mark.is_empty() {
                    mark
                } else {
                    "  "
                };
                self.line(Line::styled(format!("{prefix}{line}"), label_style), hit);
            }
            self.action_detail(value, Hit::Field(field));
        }
    }

    fn request(&mut self, app: &App) {
        if app.recovering().is_some() {
            return;
        }
        if let Some(pending) = &app.pending {
            let fields = app.fields();
            match pending.direction {
                OfferDirection::Incoming if fields.contains(&Field::Cancel) => {
                    self.note(
                        &format!("Connecting to {}…", pending.device.name),
                        self.theme.strong,
                    );
                    self.action(
                        "Cancel request",
                        Hit::Field(Field::Cancel),
                        app.focus == Field::Cancel,
                        false,
                    );
                }
                OfferDirection::Incoming if fields.contains(&Field::Accept) => {
                    self.note(
                        &format!("{} wants to connect", pending.device.name),
                        self.theme.strong,
                    );
                    self.action(
                        "Decline",
                        Hit::Field(Field::Decline),
                        app.focus == Field::Decline,
                        false,
                    );
                    self.action(
                        "Accept",
                        Hit::Field(Field::Accept),
                        app.focus == Field::Accept,
                        true,
                    );
                }
                OfferDirection::Outgoing
                    if app.selected_device().is_none() && fields.contains(&Field::Cancel) =>
                {
                    self.note(
                        &format!("Request sent to {}", pending.device.name),
                        self.theme.strong,
                    );
                    self.action(
                        "Cancel request",
                        Hit::Field(Field::Cancel),
                        app.focus == Field::Cancel,
                        false,
                    );
                }
                _ => return,
            }
            self.blank();
        }
    }

    fn home(&mut self, app: &App, refresh_icon: &str, now: Instant) {
        self.request(app);
        for notice in app.peer_notices().filter(|notice| {
            !app.peer_nearby(&notice.peer.id)
                && selected_peer(app).is_none_or(|peer| peer.id != notice.peer.id)
        }) {
            let (message, style) = self.peer_notice_style(&notice.message);
            self.note(&format!("{} · {message}", notice.peer.name), style);
        }
        if let Some(peer) = selected_peer(app).filter(|peer| !app.peer_nearby(&peer.id)) {
            self.detached_device(app, peer, now);
        }
        self.nearby(app, refresh_icon, now);
    }

    fn nearby(&mut self, app: &App, refresh_icon: &str, now: Instant) {
        self.nearby_heading(app.peers.len(), refresh_icon);
        if app.peers.is_empty() {
            return;
        }
        self.panel_rule('╭', '╮');
        let mut counts = std::collections::HashMap::new();
        for peer in &app.peers {
            *counts.entry(peer.name.as_str()).or_insert(0) += 1;
        }
        let mut ordinals = std::collections::HashMap::new();
        let selected = selected_peer(app);
        let fields = app.fields();
        for (index, peer) in app.peers.iter().enumerate() {
            if index > 0 {
                self.panel_rule('├', '┤');
            }
            let name = if counts[peer.name.as_str()] > 1 {
                let ordinal = ordinals.entry(peer.name.as_str()).or_insert(0);
                *ordinal += 1;
                format!("{} ({ordinal})", peer.name)
            } else {
                peer.name.clone()
            };
            let active = selected.is_some_and(|selected| selected.id == peer.id);
            let connect = Field::Peer(index);
            let field = if active {
                Some(Field::Disconnect)
            } else {
                fields.contains(&connect).then_some(connect)
            };
            let status = if active { selected_status(app) } else { None };
            let saved_audio = Field::SavedPeerAudio(index);
            let audio = if active {
                Some(Field::PeerAudio)
            } else {
                fields.contains(&saved_audio).then_some(saved_audio)
            };
            self.device_row(
                &name,
                peer.kind,
                status,
                DeviceActions::Link {
                    field,
                    audio,
                    connected: active && status.is_none(),
                },
            );
            self.device_notice(app, &peer.id);
            if active {
                self.expanded_device(app, now);
            }
        }
        self.panel_rule('╰', '╯');
    }

    fn peer_notice_style<'a>(&self, notice: &'a Notice) -> (&'a str, Style) {
        match notice {
            Notice::Error(text) => (text, self.theme.strong),
            Notice::Info(text) => (text, self.theme.dim),
        }
    }

    fn device_notice(&mut self, app: &App, peer_id: &str) {
        let Some(notice) = app.peer_notices().find(|notice| notice.peer.id == peer_id) else {
            return;
        };
        let (message, style) = self.peer_notice_style(&notice.message);
        let mut details = Rows::new(self.width - self.panel_inset() * 2, self.theme);
        details.note(message, style);
        for row in details.rows {
            self.panel_row(row);
        }
    }

    fn nearby_heading(&mut self, count: usize, refresh_icon: &str) {
        let noun = if count == 1 { "device" } else { "devices" };
        let title = format!("{count} nearby {noun}");
        let label = if self.width < 3 {
            refresh_icon.to_owned()
        } else {
            format!(" {refresh_icon} ")
        };
        let width = label.width().min(self.width);
        let start = self.width - width;
        let mut spans = if title.width() + 2 <= start {
            let gap = start - title.width();
            vec![
                Span::styled(title, self.theme.strong),
                Span::raw(" ".repeat(gap)),
            ]
        } else {
            self.heading(&title);
            vec![Span::raw(" ".repeat(start))]
        };
        spans.push(Span::styled(clip(&label, width), self.theme.button));
        self.rows.push(Row {
            line: Line::from(spans),
            targets: vec![RowTarget {
                hit: Hit::Field(Field::Refresh),
                start: start as u16,
                width: width as u16,
            }],
            next_update: None,
            focus_group: None,
        });
    }

    fn device_row(
        &mut self,
        name: &str,
        kind: DeviceKind,
        status: Option<&str>,
        actions: DeviceActions,
    ) {
        let (icon, kind_name) = device_label(kind);
        let label = match status {
            Some(status) => format!("{kind_name} · {status}"),
            None => kind_name.to_owned(),
        };
        let inner = self.width - self.panel_inset() * 2;
        let (mut action, frame) = self.device_actions(actions, inner);
        let action_width = action.line.width();
        let actions_on_new_line = action_width + 4 > inner;
        let name_area = if actions_on_new_line {
            inner
        } else {
            inner - action_width - 1
        };
        let show_detail = name_area >= label.width() + 19;
        let icon_width = if name_area >= 4 { 2 } else { 0 };
        let detail_width = if show_detail { label.width() + 2 } else { 0 };
        let name = clip(name, name_area.saturating_sub(icon_width + detail_width));
        let mut spans = Vec::new();
        if icon_width > 0 {
            spans.push(Span::styled(format!("{icon} "), self.theme.base));
        }
        let name_width = name.width();
        spans.push(Span::styled(name, self.theme.strong));
        if show_detail {
            spans.push(Span::styled(format!("  {label}"), self.theme.dim));
        }
        let start = inner - action_width;
        for target in &mut action.targets {
            target.start += start as u16;
        }
        if let Some((left, right)) = frame {
            self.device_action_rule(start, left, right, ['╭', '┬', '╮']);
        }
        if actions_on_new_line {
            self.panel_row(Row {
                line: Line::from(spans),
                targets: Vec::new(),
                next_update: None,
                focus_group: None,
            });
            action.line.spans.insert(0, Span::raw(" ".repeat(start)));
            self.panel_row(action);
        } else {
            let gap = start - name_width - icon_width - detail_width;
            spans.push(Span::raw(" ".repeat(gap)));
            spans.extend(action.line.spans);
            self.panel_row(Row {
                line: Line::from(spans),
                targets: action.targets,
                next_update: None,
                focus_group: None,
            });
        }
        if let Some((left, right)) = frame {
            self.device_action_rule(start, left, right, ['╰', '┴', '╯']);
        }
        if !show_detail && (status.is_some() || (inner >= 17 && !self.compact)) {
            let detail = if inner >= label.width() + 2 {
                format!("  {label}")
            } else {
                clip(status.unwrap_or(&label), inner)
            };
            self.panel_row(Row {
                line: Line::styled(detail, self.theme.dim),
                targets: Vec::new(),
                next_update: None,
                focus_group: None,
            });
        }
    }

    fn device_actions(
        &self,
        actions: DeviceActions,
        width: usize,
    ) -> (Row, Option<(usize, usize)>) {
        let mut row = Row {
            line: Line::default(),
            targets: Vec::new(),
            next_update: None,
            focus_group: None,
        };
        let (field, audio, connected) = match actions {
            DeviceActions::Link {
                field,
                audio,
                connected,
            } => (field, audio, connected),
            DeviceActions::Forget(field) => {
                let label = if width >= 14 { " Forget " } else { "Forget" };
                row.device_action(clip(label, width), self.theme.button, Some(field));
                return (row, None);
            }
        };

        let disconnect = field == Some(Field::Disconnect);
        let icon = if disconnect {
            DISCONNECT_GLYPH
        } else {
            CONNECT_GLYPH
        };
        let action_style = |enabled: bool| {
            if enabled {
                self.theme.strong
            } else {
                self.theme.dim
            }
        };
        let link_style = if connected {
            self.theme.connected_action
        } else {
            action_style(field.is_some())
        };
        if width < 7 {
            if audio.is_some() && width > 1 {
                row.device_action(AUDIO_CONTROLS_GLYPH.to_owned(), self.theme.strong, audio);
            }
            let remaining = width - row.line.width();
            let compact_icon = if disconnect && remaining < icon.width() {
                "⋰"
            } else {
                icon
            };
            row.device_action(clip(compact_icon, remaining), link_style, field);
            return (row, None);
        }

        let (left, right) = match width {
            28.. => (3, 5),
            13..=27 => (3, 3),
            _ => (1, 3),
        };
        let pad = |icon: &str, cells: usize| {
            let space = cells.saturating_sub(icon.width());
            format!(
                "{}{icon}{}",
                " ".repeat(space / 2),
                " ".repeat(space - space / 2)
            )
        };
        let border = || Span::styled("│", self.theme.border);
        row.line.spans.push(border());
        row.device_action(
            pad(AUDIO_CONTROLS_GLYPH, left),
            action_style(audio.is_some()),
            audio,
        );
        row.line.spans.push(border());
        row.device_action(pad(icon, right), link_style, field);
        row.line.spans.push(border());
        let frame = (width >= 28 && !self.compact).then_some((left, right));
        (row, frame)
    }

    fn device_action_rule(
        &mut self,
        start: usize,
        left: usize,
        right: usize,
        [a, b, c]: [char; 3],
    ) {
        self.panel_row(Row {
            line: Line::from(vec![
                Span::raw(" ".repeat(start)),
                Span::styled(
                    format!("{a}{}{b}{}{c}", "─".repeat(left), "─".repeat(right)),
                    self.theme.border,
                ),
            ]),
            targets: Vec::new(),
            next_update: None,
            focus_group: None,
        });
    }

    fn panel_inset(&self) -> usize {
        if self.width >= 12 && !self.compact {
            2
        } else {
            0
        }
    }

    fn panel_rule(&mut self, left: char, right: char) {
        if self.panel_inset() == 0 {
            return;
        }
        let edge = format!("{left}{}{right}", "─".repeat(self.width - 2));
        self.line(Line::styled(edge, self.theme.border), None);
    }

    fn panel_row(&mut self, mut row: Row) {
        let inset = self.panel_inset();
        if inset > 0 {
            let used = row.line.width();
            row.line
                .spans
                .insert(0, Span::styled("│ ", self.theme.border));
            row.line.spans.push(Span::raw(
                " ".repeat(self.width.saturating_sub(used + inset * 2)),
            ));
            row.line.spans.push(Span::styled(" │", self.theme.border));
            for target in &mut row.targets {
                target.start += inset as u16;
            }
        }
        self.rows.push(row);
    }

    fn connections(&mut self, app: &App) {
        self.heading("Connections");
        if app.known_peers.is_empty() {
            self.note("No saved devices", self.theme.dim);
            return;
        }
        self.panel_rule('╭', '╮');
        for (index, peer) in app.known_peers.iter().enumerate() {
            if index > 0 {
                self.panel_rule('├', '┤');
            }
            self.device_row(
                &peer.name,
                peer.kind,
                None,
                DeviceActions::Forget(Field::Forget(index)),
            );
        }
        self.panel_rule('╰', '╯');
    }

    fn peer_audio(&mut self, app: &App) {
        if let Some(peer) = app.peer_audio_device() {
            self.heading(&peer.name);
        }
        let direction = app.peer_audio_toggle_direction();
        let state = |enabled| if enabled { "On" } else { "Off" };
        self.setting(
            "Send local audio",
            state(direction.capture()),
            Field::PeerSend,
            app.focus,
        );
        if app.peer_audio_source_visible() {
            self.setting(
                "Source",
                &app.peer_audio_capture_label(),
                Field::Capture,
                app.focus,
            );
        }
        if direction.capture() && app.peer_send_codec_labels().is_none() {
            self.note("Outgoing audio settings unavailable", self.theme.dim);
        }
        if let Some((codec, bitrate, channels)) = app.peer_send_codec_labels() {
            self.setting("Outgoing codec", codec, Field::PeerSendCodec, app.focus);
            if let Some(status) = app.peer_send_codec_status() {
                self.note(&status, self.theme.dim);
            }
            self.setting(
                "Outgoing quality",
                &bitrate,
                Field::PeerSendBitrate,
                app.focus,
            );
            self.setting(
                "Outgoing channels",
                channels,
                Field::PeerSendChannels,
                app.focus,
            );
            if let Some(signal) = app.peer_opus_signal_label() {
                self.setting("Opus signal", signal, Field::PeerOpusSignal, app.focus);
            }
        }
        self.setting(
            "Play peer audio",
            state(direction.playback()),
            Field::PeerReceive,
            app.focus,
        );
        if app.peer_incoming_codec_unset() {
            if app.peer_incoming_codec_editable() {
                self.setting("Incoming codec", "Peer default", Field::PeerReceiveCodec, app.focus);
            } else {
                self.note("Incoming codec: Peer default", self.theme.dim);
            }
            if let Some(note) = app.peer_receive_codec_note() {
                self.note(note, self.theme.dim);
            }
        } else if direction.playback() && app.peer_codec_labels(true).is_none() {
            self.note("Incoming audio settings unavailable", self.theme.dim);
        }
        if let Some((codec, bitrate, channels)) = app.peer_codec_labels(true) {
            if app.peer_incoming_codec_editable() {
                self.setting("Incoming codec", codec, Field::PeerReceiveCodec, app.focus);
                self.setting(
                    "Incoming quality",
                    &bitrate,
                    Field::PeerReceiveBitrate,
                    app.focus,
                );
                self.setting(
                    "Incoming channels",
                    channels,
                    Field::PeerReceiveChannels,
                    app.focus,
                );
                if let Some(signal) = app.peer_codec_signal_label(true) {
                    self.setting(
                        "Incoming Opus signal",
                        signal,
                        Field::PeerReceiveOpusSignal,
                        app.focus,
                    );
                }
            } else {
                self.note(&format!("Incoming codec: {codec}"), self.theme.dim);
                self.note(&format!("Incoming quality: {bitrate}"), self.theme.dim);
                self.note(&format!("Incoming channels: {channels}"), self.theme.dim);
                if let Some(signal) = app.peer_codec_signal_label(true) {
                    self.note(&format!("Incoming Opus signal: {signal}"), self.theme.dim);
                }
            }
            if let Some(note) = app.peer_receive_codec_note() {
                self.note(note, self.theme.dim);
            }
        }
        if let Some(status) = app.peer_receive_codec_status() {
            self.note(&status, self.theme.dim);
        }
        if let Some(gain) = app.peer_playback_gain_percent() {
            const LABEL: &str = "Playback boost";
            let field = Field::PeerPlaybackGain;
            let value = format!("{gain}%");
            if self.width >= 48 {
                self.setting(LABEL, &value, field, app.focus);
            } else {
                let label = if self.width >= 3 + LABEL.width() + value.width() {
                    LABEL
                } else {
                    "Boost"
                };
                self.action(
                    &format!("{label} {value}"),
                    Hit::Field(field),
                    app.focus == field,
                    false,
                );
            }
        }
        if let Some(value) = app.peer_playback_priority() {
            self.playback_priority_slider(value, app.focus);
        }
        if app.peer_audio_preferences_pending() {
            self.note("Saving…", self.theme.dim);
        }
        if app.peer_audio_preferences_unavailable() {
            self.note("Audio preferences unavailable.", self.theme.dim);
        }
        if app.peer_audio_preferences_failed() {
            self.action(
                "Retry saving preferences",
                Hit::Field(Field::RetryAudioPreferences),
                app.focus == Field::RetryAudioPreferences,
                false,
            );
        }
        if app.peer_audio_headphones() {
            let value = if app.headphones {
                "Confirmed"
            } else {
                "Confirm headphones"
            };
            self.setting("Headphones", value, Field::Headphones, app.focus);
        }
        if let Some(warning) = app.selected_audio_warning() {
            self.note(warning, self.theme.strong);
        }
        self.audio_capture_request(app);
    }

    fn playback_priority_slider(&mut self, value: u8, focus: Field) {
        let field = Field::PlaybackPriority;
        self.blank();
        let first = self.rows.len();
        let style = if field == focus {
            self.theme.primary
        } else {
            self.theme.strong
        };
        self.note(&format!("Playback priority  {value}/100"), style);
        let width = self.width;
        if width == 0 {
            return;
        }
        let fill = (width * usize::from(value.min(100)) / 100)
            .max(usize::from(value > 0))
            .min(width);
        self.line(
            Line::from(vec![
                Span::styled("█".repeat(fill), self.theme.strong),
                Span::styled(SEEK_REMAINDER.repeat(width - fill), self.theme.border),
            ]),
            (width > 1).then_some(Hit::Field(field)),
        );
        if width > 1 {
            let (low, high) = [
                ("Lower latency", "Fewer dropouts"),
                ("Latency", "Dropouts"),
                ("Lag", "Gaps"),
            ]
            .into_iter()
            .find(|(low, high)| low.width() + high.width() < width)
            .unwrap_or(("‹", "›"));
            self.line(
                Line::styled(
                    format!(
                        "{low}{}{high}",
                        " ".repeat(width - low.width() - high.width())
                    ),
                    self.theme.dim,
                ),
                None,
            );
        }
        for row in &mut self.rows[first..] {
            row.focus_group = Some(Hit::Field(field));
        }
    }

    fn audio_capture_request(&mut self, app: &App) {
        if app.capture_request.is_none() {
            return;
        }
        self.note("Peer requests your local audio", self.theme.strong);
        let allow = if app.direction.playback() && app.duplex_uses_microphone() {
            "Allow with headphones"
        } else {
            "Allow"
        };
        self.inline_controls(
            "",
            &[
                ("Decline", Field::DeclineCapture),
                (allow, Field::AgreeCapture),
            ],
        );
    }

    fn expanded_device(&mut self, app: &App, now: Instant) {
        let width = self.width - self.panel_inset() * 2;
        let mut details = Rows::new(width, self.theme);
        details.compact = self.compact;
        if let Some(warning) = app.selected_audio_warning() {
            details.note(warning, self.theme.strong);
        }
        if let Some(live) = app.active_live() {
            details.audio_capture_request(app);
            if let Some(notice) = live.route_notice.as_ref() {
                details.note(notice, self.theme.dim);
            }
            details.link_metrics(
                app.direction,
                live,
                app.displayed_metrics,
                now,
                airbridge_core::monotonic_ns(),
            );
            if let Some(rows) = app.recovery_media_rows() {
                details.recovery_media_rows(rows);
            } else if live.media.supported {
                for (index, player) in live.media.players.iter().enumerate() {
                    if index > 0 {
                        details.line(Line::styled("─".repeat(width), self.theme.border), None);
                    } else if !details.compact {
                        details.blank();
                    }
                    if let Some(layout) = app.unavailable_media_layout(player) {
                        details.unavailable_media_player(player, layout);
                    } else {
                        let (position, advancing) = app.media_position_at(player, now);
                        details.media_player(player, position, advancing);
                    }
                }
            }
            if let Some(error) = live.media_error() {
                details.note(error, self.theme.dim);
            }
        } else if let Some(rows) = app.recovery_media_rows() {
            details.recovery_media_rows(rows);
        }
        for row in details.rows {
            self.panel_row(row);
        }
    }

    fn detached_device(&mut self, app: &App, peer: &Peer, now: Instant) {
        self.panel_rule('╭', '╮');
        let status = selected_status(app);
        self.device_row(
            &peer.name,
            peer.kind,
            status,
            DeviceActions::Link {
                field: Some(Field::Disconnect),
                audio: Some(Field::PeerAudio),
                connected: status.is_none(),
            },
        );
        self.device_notice(app, &peer.id);
        self.expanded_device(app, now);
        self.panel_rule('╰', '╯');
        self.blank();
    }

    fn link_metrics(
        &mut self,
        direction: Direction,
        live: &Live,
        history: DisplayedMetrics,
        now: Instant,
        now_ns: u64,
    ) {
        let mut readings = Vec::with_capacity(3);
        let mut next_update = None;
        for (enabled, label, last_label, last) in [
            (
                direction.playback(),
                "Latency",
                "Last measured latency",
                history.receive,
            ),
            (
                direction.capture(),
                "Send latency",
                "Last measured send latency",
                history.send,
            ),
        ] {
            if !enabled {
                continue;
            }
            let (label, reading, expiry) = if let Some(fresh) = last
                .filter(|sample| sample.in_snapshot)
                .map(|sample| sample.observation.reading)
                .filter(|reading| now_ns < reading.expires_at_ns)
            {
                (
                    label,
                    fresh,
                    now + Duration::from_nanos(fresh.expires_at_ns - now_ns),
                )
            } else if let Some(previous) = last.filter(|previous| now < previous.until) {
                (last_label, previous.observation.reading, previous.until)
            } else {
                readings.push((format!("{label} —"), None));
                continue;
            };
            next_update = Some(next_update.map_or(expiry, |next: Instant| next.min(expiry)));
            let lower = reading.bounds.lower_ns / NANOS_PER_MILLISECOND;
            let upper = reading.bounds.upper_ns.div_ceil(NANOS_PER_MILLISECOND);
            let value = if lower == upper {
                format!("{lower} ms")
            } else {
                format!("{lower}–{upper} ms")
            };
            let historical = (label != last_label).then(|| format!("{last_label} {value}"));
            readings.push((format!("{label} {value}"), historical));
        }
        if readings.is_empty() {
            readings.push(("Latency —".into(), None));
        }
        if let Some((rate, until)) = live
            .stats
            .audio_error_permille
            .zip(history.error_until)
            .filter(|&(rate, until)| rate <= 1_000 && now < until)
        {
            next_update = Some(next_update.map_or(until, |next: Instant| next.min(until)));
            readings.push((
                format!("Error {:.1}%", f32::from(rate) / 10.0),
                Some("Error unavailable".into()),
            ));
        } else {
            readings.push(("Error unavailable".into(), None));
        }
        // A measurement becoming historical must not move the controls below it.
        let row_width = readings
            .iter()
            .map(|(text, historical)| historical.as_ref().unwrap_or(text).width())
            .sum::<usize>()
            + 3 * (readings.len() - 1);
        if row_width <= self.width {
            let combined = readings
                .into_iter()
                .map(|(text, _)| text)
                .collect::<Vec<_>>()
                .join("   ");
            self.updating_note(&combined, self.theme.base, next_update);
        } else {
            for (text, historical) in readings {
                let start = self.rows.len();
                self.updating_note(&text, self.theme.base, next_update);
                if let Some(longer) = historical {
                    let line_count = wrap(&longer, self.width).len();
                    for _ in (self.rows.len() - start)..line_count {
                        self.blank();
                    }
                }
            }
        }
    }

    fn media_player(
        &mut self,
        player: &MediaPlayer,
        position: Option<u64>,
        advancing: Option<MediaAdvance>,
    ) {
        self.media_header(&player.name, player.title.as_deref().unwrap_or_default());
        match (
            position,
            player.duration_ms.filter(|&duration| duration > 0),
        ) {
            (_, Some(duration)) => self.media_progress(
                seek_window(player).is_some().then_some(player.id),
                position,
                duration,
                advancing,
            ),
            (Some(position), None) => self.updating_note(
                &media_elapsed_label(&media_time(position)),
                self.theme.dim,
                next_elapsed_update(advancing, position, u64::MAX),
            ),
            (None, None) => (),
        }
        self.media_controls(player);
    }

    fn unavailable_media_player(&mut self, player: &MediaPlayer, layout: &MediaControlLayout) {
        self.media_header(&player.name, player.title.as_deref().unwrap_or_default());
        let start = self.rows.len();
        match (layout.position_ms, layout.duration_ms, layout.trackless_timeline) {
            (_, _, Some(shape)) => self.blank_media_timeline(shape),
            (_, Some(duration), None) => self.media_progress(
                layout.seekable.then_some(player.id), layout.position_ms, duration, None,
            ),
            (Some(position), None, None) => {
                self.note(&media_elapsed_label(&media_time(position)), self.theme.dim);
            }
            (None, None, None) => (),
        }
        self.media_control_actions(player.id, layout.actions.iter().copied());
        // Preserve the exact existing control geometry, but publish no actionable
        // hitboxes or animation deadlines. Use the theme's existing disabled treatment.
        for row in &mut self.rows[start..] {
            row.targets.clear();
            row.focus_group = None;
            row.next_update = None;
            for span in &mut row.line.spans {
                span.style = span.style.patch(self.theme.dim)
                    .remove_modifier(Modifier::BOLD).add_modifier(Modifier::DIM);
            }
        }
    }

    fn recovery_media_rows(&mut self, rows: &[RecoveryMediaRow]) {
        for (index, row) in rows.iter().enumerate() {
            if index > 0 {
                self.line(Line::styled("─".repeat(self.width), self.theme.border), None);
            } else if !self.compact {
                self.blank();
            }
            self.recovery_media_player(row);
        }
    }

    fn recovery_media_player(&mut self, row: &RecoveryMediaRow) {
        self.media_header(&row.name, &row.title);
        let start = self.rows.len();
        match (row.position_ms, row.duration_ms) {
            (_, Some(duration)) => self.media_progress_shape(
                row.seek_shape, None, row.position_ms, duration, None,
            ),
            (Some(position), None) => self.note(&format!("Elapsed {}", media_time(position)), self.theme.dim),
            _ => (),
        }
        self.media_control_groups(row.controls.each_ref().map(|group| {
            group.iter().map(|&label| (label, None)).collect()
        }));
        for line in &mut self.rows[start..] {
            for span in &mut line.line.spans {
                span.style = span.style.patch(self.theme.dim)
                    .remove_modifier(Modifier::BOLD).add_modifier(Modifier::DIM);
            }
        }
    }

    fn media_header(&mut self, name: &str, title: &str) {
        if title.is_empty() || self.width < 16 {
            self.note(name, self.theme.strong);
            if !title.is_empty() {
                self.note(title, self.theme.dim);
            }
            return;
        }
        let name_min = name.width().min((self.width - 2) / 2);
        let title = clip(title, self.width - name_min - 2);
        let name = clip(name, self.width - title.width() - 2);
        let gap = self.width - name.width() - title.width();
        self.line(
            Line::from(vec![
                Span::styled(name, self.theme.strong),
                Span::raw(" ".repeat(gap)),
                Span::styled(title, self.theme.dim),
            ]),
            None,
        );
    }

    fn media_progress(
        &mut self,
        seek_player: Option<u32>,
        position: Option<u64>,
        duration: u64,
        advancing: Option<MediaAdvance>,
    ) {
        self.media_progress_shape(seek_player.is_some(), seek_player, position, duration, advancing);
    }

    fn media_progress_shape(
        &mut self,
        seek_shape: bool,
        seek_player: Option<u32>,
        position: Option<u64>,
        duration: u64,
        advancing: Option<MediaAdvance>,
    ) {
        let width = self.width;
        let elapsed_ms = position.unwrap_or(0).min(duration);
        if width >= 2 {
            let per_cell = if seek_shape {
                SEEK_BLOCKS.len()
            } else {
                2
            };
            let divisions = (width * per_cell) as u128;
            // Use the smallest fraction to distinguish started media from position zero.
            let proportional = (u128::from(elapsed_ms) * divisions / u128::from(duration)) as usize;
            let filled = proportional.max(usize::from(elapsed_ms > 0));
            let fill = filled / per_cell;
            let next_update = advancing
                .filter(|_| elapsed_ms < duration)
                .map(|animation| {
                    let next = if elapsed_ms == 0 {
                        1
                    } else {
                        (u128::from(duration) * (filled + 1) as u128).div_ceil(divisions) as u64
                    };
                    animation.next_frame(next - elapsed_ms, PROGRESS_FRAME_MIN)
                });
            if seek_shape {
                let partial = SEEK_BLOCKS[filled % per_cell];
                let remaining = width - fill - usize::from(!partial.is_empty());
                let inactive = self.theme.button.patch(self.theme.border);
                let track = Line::from(vec![
                    Span::styled("█".repeat(fill), self.theme.button),
                    Span::styled(partial, self.theme.button),
                    Span::styled(SEEK_REMAINDER.repeat(remaining), inactive),
                ]);
                self.updating_line(track, seek_player.map(|id| Hit::Field(Field::Seek(id))), next_update);
            } else {
                let half = filled % per_cell == 1;
                self.updating_line(
                    Line::from(vec![
                        Span::styled("─".repeat(fill), self.theme.dim),
                        Span::styled(if half { "╴" } else { "" }, self.theme.dim),
                        Span::styled(
                            "┈".repeat(width - fill - usize::from(half)),
                            self.theme.border,
                        ),
                    ]),
                    None,
                    next_update,
                );
            }
        }
        let elapsed = position.map_or_else(|| UNKNOWN_MEDIA_TIME.to_owned(), |_| media_time(elapsed_ms));
        let total = media_time(duration);
        self.updating_note(
            &media_time_label(&elapsed, &total, width),
            self.theme.dim,
            next_elapsed_update(advancing, elapsed_ms, duration),
        );
    }

    fn blank_media_timeline(&mut self, shape: MediaTimelineShape) {
        // Measure with neutral text at the current width and paint only blank rows.
        let (bar_rows, label) = match shape {
            MediaTimelineShape::Progress { elapsed_columns, total_columns } => (
                usize::from(self.width >= 2),
                media_time_label(&"0".repeat(elapsed_columns), &"0".repeat(total_columns), self.width),
            ),
            MediaTimelineShape::Elapsed { time_columns } => (
                0,
                media_elapsed_label(&"0".repeat(time_columns)),
            ),
        };
        for _ in 0..bar_rows + wrap(&label, self.width).len() {
            self.blank();
        }
    }

    fn media_controls(&mut self, player: &MediaPlayer) {
        self.media_control_actions(player.id, media_actions(player));
    }

    fn media_control_actions(
        &mut self,
        player_id: u32,
        actions: impl Iterator<Item = (&'static str, MediaAction)>,
    ) {
        let [mut left, mut primary, mut right] = [Vec::new(), Vec::new(), Vec::new()];
        for (label, action) in actions {
            let group = match action {
                MediaAction::Previous | MediaAction::Rewind | MediaAction::SeekBackward => {
                    &mut left
                }
                MediaAction::Play | MediaAction::Pause => &mut primary,
                _ => &mut right,
            };
            group.push((label, Some(Field::Media(player_id, action))));
        }
        self.media_control_groups([left, primary, right]);
    }

    fn media_control_groups(&mut self, [left, primary, right]: [Vec<(&'static str, Option<Field>)>; 3]) {
        if left.is_empty() && primary.is_empty() && right.is_empty() {
            return;
        }

        // Equal room on both sides keeps Play/Pause centered even when a player
        // offers different numbers of backward and forward actions.
        let side_count = left.len().max(right.len());
        let Some((side_width, center_width)) = [(7, 11), (5, 7), (3, 3)]
            .into_iter()
            .map(|(side, center)| (side, if primary.is_empty() { 0 } else { center }))
            .find(|(side, center)| center + 2 * (side + 1) * side_count <= self.width)
        else {
            let actions: Vec<_> = left.into_iter().chain(primary).chain(right).collect();
            self.compact_media_controls(&actions);
            return;
        };
        let center = self.width.saturating_sub(center_width) / 2;
        let tall = side_width == 7 && !self.compact;
        let height = if tall { 3 } else { 1 };
        for row in 0..height {
            let groups = [
                (
                    left.as_slice(),
                    center - left.len() * (side_width + 1),
                    side_width,
                    self.theme.button,
                ),
                (primary.as_slice(), center, center_width, self.theme.primary),
                (
                    right.as_slice(),
                    center + center_width + 1,
                    side_width,
                    self.theme.button,
                ),
            ];
            let mut line = Vec::new();
            let mut targets = Vec::new();
            let mut used = 0;
            for (buttons, offset, width, style) in groups {
                for (index, &(label, field)) in buttons.iter().enumerate() {
                    let start = offset + index * (width + 1);
                    let label = if row == height / 2 { label } else { "" };
                    let spare = width - label.width();
                    line.push(Span::raw(" ".repeat(start - used)));
                    line.push(Span::styled(
                        format!(
                            "{}{label}{}",
                            " ".repeat(spare / 2),
                            " ".repeat(spare - spare / 2)
                        ),
                        style,
                    ));
                    if let Some(field) = field {
                        targets.push(RowTarget {
                            hit: Hit::Field(field),
                            start: start as u16,
                            width: width as u16,
                        });
                    }
                    used = start + width;
                }
            }
            self.rows.push(Row {
                line: Line::from(line),
                targets,
                next_update: None,
                focus_group: None,
            });
        }
    }

    fn compact_media_controls(&mut self, mut actions: &[(&str, Option<Field>)]) {
        let minimum_target = 3.min(self.width);
        let button_width = |label: &str| label.width().max(minimum_target);
        while let Some(&(first, field)) = actions.first() {
            let mut used = 0;
            let count = actions
                .iter()
                .take_while(|(label, _)| {
                    let next = used + button_width(label) + 1;
                    if next > self.width + 1 {
                        return false;
                    }
                    used = next;
                    true
                })
                .count();
            if count == 0 {
                if let Some(field) = field {
                    self.action(first, Hit::Field(field), false, false);
                } else {
                    self.note(first, self.theme.dim);
                }
                actions = &actions[1..];
                continue;
            }
            let mut start = (self.width + 1 - used) / 2;
            let mut spans = vec![Span::raw(" ".repeat(start))];
            let mut targets = Vec::with_capacity(count);
            let (visible, remaining) = actions.split_at(count);
            for &(label, field) in visible {
                let width = button_width(label);
                let spare = width - label.width();
                let style = match field {
                    Some(Field::Media(_, MediaAction::Play | MediaAction::Pause)) => self.theme.primary,
                    None if matches!(label, "▶" | "Ⅱ") => self.theme.primary,
                    _ => self.theme.button,
                };
                spans.push(Span::styled(
                    format!(
                        "{}{label}{}",
                        " ".repeat(spare / 2),
                        " ".repeat(spare.div_ceil(2))
                    ),
                    style,
                ));
                spans.push(Span::raw(" "));
                if let Some(field) = field {
                    targets.push(RowTarget {
                        hit: Hit::Field(field),
                        start: start as u16,
                        width: width as u16,
                    });
                }
                start += width + 1;
            }
            spans.pop();
            self.rows.push(Row {
                line: Line::from(spans),
                targets,
                next_update: None,
                focus_group: None,
            });
            actions = remaining;
        }
    }

    fn inline_controls(&mut self, label: &str, actions: &[(&str, Field)]) {
        if actions.is_empty() {
            self.note(label, self.theme.strong);
            return;
        }
        let padded = self.width
            >= actions
                .iter()
                .map(|(text, _)| text.width() + 3)
                .sum::<usize>()
                + 8;
        let chrome = usize::from(padded) * 2;
        let controls_width = actions
            .iter()
            .map(|(text, _)| text.width() + chrome)
            .sum::<usize>()
            + actions.len()
            - 1;
        if controls_width + usize::from(!label.is_empty()) > self.width {
            if !label.is_empty() {
                self.note(label, self.theme.strong);
            }
            for (text, field) in actions {
                self.action(text, Hit::Field(*field), false, false);
            }
            return;
        }

        let start = self.width - controls_width;
        let label = clip(label, start.saturating_sub(1));
        let spacing = start - label.width();
        let mut spans = vec![
            Span::styled(label, self.theme.strong),
            Span::raw(" ".repeat(spacing)),
        ];
        let mut targets = Vec::with_capacity(actions.len());
        let mut start = start as u16;
        for (text, field) in actions {
            let text = if padded {
                format!(" {text} ")
            } else {
                (*text).into()
            };
            let width = text.width() as u16;
            spans.push(Span::styled(text, self.theme.button));
            spans.push(Span::raw(" "));
            targets.push(RowTarget {
                hit: Hit::Field(*field),
                start,
                width,
            });
            start += width + 1;
        }
        spans.pop();
        self.rows.push(Row {
            line: Line::from(spans),
            targets,
            next_update: None,
            focus_group: None,
        });
    }

    fn daemon(&mut self, service: &ServiceStatus) {
        let mut status = format!("Daemon: {}", service.state.label());
        if let Some(enabled) = service.enabled {
            status.push_str(if enabled {
                " · enabled"
            } else {
                " · disabled"
            });
        }
        let controls = [
            (
                service.run_label(),
                Field::RunService,
                service.controls_available(),
            ),
            (
                service.enable_label(),
                Field::EnableService,
                service.enable_control_available(),
            ),
        ];
        let controls_width = controls
            .iter()
            .map(|(label, _, _)| label.width() + 2)
            .sum::<usize>()
            + 1;
        let mut spans = Vec::new();
        let mut targets = Vec::new();
        let mut start = 0;
        if status.width() + 2 + controls_width <= self.width {
            start = self.width - controls_width;
            spans.push(Span::styled(format!("{status:<start$}"), self.theme.dim));
        } else {
            self.note(&status, self.theme.dim);
        }
        for (label, field, enabled) in controls {
            let width = (label.width() + 2).min(self.width);
            if start + width > self.width {
                self.rows.push(Row {
                    line: Line::from(std::mem::take(&mut spans)),
                    targets: std::mem::take(&mut targets),
                    next_update: None,
                    focus_group: None,
                });
                start = 0;
            }
            let style = if enabled {
                self.theme.button
            } else {
                self.theme.dim
            };
            spans.push(Span::styled(clip(&format!(" {label} "), width), style));
            if enabled {
                targets.push(RowTarget {
                    hit: Hit::Field(field),
                    start: start as u16,
                    width: width as u16,
                });
            }
            start += width;
            if start < self.width {
                spans.push(Span::raw(" "));
                start += 1;
            }
        }
        self.rows.push(Row {
            line: Line::from(spans),
            targets,
            next_update: None,
            focus_group: None,
        });
        if service.error.is_some() {
            let message = if service.state == ServiceState::Unavailable {
                "Could not reach the VOW service."
            } else {
                "Could not change the VOW service."
            };
            self.note(message, self.theme.dim);
        }
    }

    fn audio(&mut self, app: &App) {
        self.request(app);
        self.heading("Audio");
        self.setting(
            "Output device",
            &app.output_selection_label(),
            Field::Output,
            app.focus,
        );
        self.action(
            if app.scanning() {
                "Scanning sound devices…"
            } else {
                "Rescan sound devices"
            },
            Hit::Field(Field::RefreshAudio),
            app.focus == Field::RefreshAudio,
            false,
        );
    }

    fn about(&mut self, app: &App) {
        self.heading(APP_NAME);
        self.note(
            concat!("Version ", env!("CARGO_PKG_VERSION")),
            self.theme.dim,
        );
        self.action(
            "GitHub repository ↗",
            Hit::Field(Field::OpenGitHub),
            app.focus == Field::OpenGitHub,
            false,
        );
    }
}

fn next_elapsed_update(
    advancing: Option<MediaAdvance>,
    position: u64,
    duration: u64,
) -> Option<Instant> {
    let wait_ms = 1_000 - position % 1_000;
    advancing
        .filter(|_| duration.saturating_sub(position) >= wait_ms)
        .map(|animation| animation.next_frame(wait_ms, PROGRESS_FRAME_MIN))
}

fn media_time_label(elapsed: &str, total: &str, width: usize) -> String {
    let used = elapsed.width() + total.width();
    if used < width {
        format!("{elapsed}{}{total}", " ".repeat(width - used))
    } else {
        format!("{elapsed} / {total}")
    }
}

fn media_elapsed_label(time: &str) -> String {
    format!("Elapsed {time}")
}

fn device_label(kind: DeviceKind) -> (&'static str, &'static str) {
    match kind {
        DeviceKind::Desktop => ("▰", "Desktop"),
        DeviceKind::Laptop => ("▤", "Laptop"),
        DeviceKind::Ipad => ("▯", "iPad"),
        DeviceKind::Android => ("◫", "Android"),
        DeviceKind::Ios => ("◧", "iOS"),
        DeviceKind::Pc => ("▣", "PC"),
        DeviceKind::Unknown => ("◇", "Device"),
    }
}

fn selected_peer(app: &App) -> Option<&Peer> {
    app.selected_device()
}

fn selected_status(app: &App) -> Option<&'static str> {
    if app.live.as_ref().is_some_and(|live| live.stats.receive_only) {
        Some("Sending paused")
    } else if app.recovering().is_some() {
        Some("Reconnecting")
    } else if app
        .live
        .as_ref()
        .is_none_or(|live| live.stats.peer.is_none())
    {
        Some("Connecting")
    } else {
        None
    }
}

fn clip(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut result = String::new();
    let mut remaining = width - 1; // Reserve one column for the ellipsis.
    for grapheme in Span::raw(text).styled_graphemes(Style::default()) {
        let cols = grapheme.symbol.width();
        if cols > remaining {
            break;
        }
        result.push_str(grapheme.symbol);
        remaining -= cols;
    }
    result.push('…');
    result
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    if text.is_empty() || width == 0 {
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
        for grapheme in Span::raw(word).styled_graphemes(Style::default()) {
            let symbol = if grapheme.symbol.width() > width {
                "…"
            } else {
                grapheme.symbol
            };
            let cols = symbol.width();
            if used > 0 && used + cols > width {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push_str(symbol);
            used += cols;
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
#[path = "ui_preference_tests.rs"]
mod preference_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::{measured_snapshot, DaemonCommand, DaemonSnapshot},
        service::ServiceState,
    };
    use airbridge_core::{LatencyOrigin, MediaAction, MediaPlayback};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn peer_actions_stay_at_right_with_long_names_and_small_viewports() {
        for width in [23, 36, 80] {
            let mut rows = Rows::new(width, Theme::new());
            let field = Field::Peer(0);
            rows.device_row(
                "非常に長いコンピューターの名前",
                DeviceKind::Laptop,
                None,
                DeviceActions::Link {
                    field: Some(field),
                    audio: None,
                    connected: false,
                },
            );
            let row = rows
                .rows
                .iter()
                .find(|row| !row.targets.is_empty())
                .unwrap();
            let label = row_text(row);
            assert!(label.contains('▤'));
            assert!(label.contains(CONNECT_GLYPH));
            assert_eq!(label.width(), width);
            let [target] = row.targets.as_slice() else {
                panic!("expected only the link to be actionable");
            };
            let link_width = if width >= 36 { 5 } else { 3 };
            assert_eq!(
                (target.start, target.width),
                ((width - link_width - 3) as u16, link_width as u16)
            );
            assert!(target.hit == Hit::Field(field));
        }
    }

    #[test]
    fn connected_pair_has_independent_targets_and_a_filled_unlink() {
        for width in [7, 23, 36, 80] {
            let theme = Theme::new();
            let mut rows = Rows::new(width, theme);
            rows.device_row(
                "Phone",
                DeviceKind::Android,
                None,
                DeviceActions::Link {
                    field: Some(Field::Disconnect),
                    audio: Some(Field::PeerAudio),
                    connected: true,
                },
            );
            let row = rows
                .rows
                .iter()
                .find(|row| !row.targets.is_empty())
                .unwrap();
            let [audio, link] = &row.targets[..] else {
                panic!("expected both icon segments to be actionable");
            };
            assert!(audio.hit == Hit::Field(Field::PeerAudio));
            assert!(link.hit == Hit::Field(Field::Disconnect));
            assert_eq!(audio.start + audio.width + 1, link.start);
            assert!(usize::from(link.start + link.width) < width);
            let unlink = row
                .line
                .spans
                .iter()
                .find(|span| span.content.contains(DISCONNECT_GLYPH))
                .unwrap();
            assert_eq!(unlink.style, theme.connected_action);
            if width >= 36 {
                assert!(row_text(&rows.rows[0]).contains("╭───┬─────╮"));
                assert!(row_text(&rows.rows[2]).contains("╰───┴─────╯"));
            }
        }
    }

    #[test]
    fn home_utility_pages_and_refresh_have_mouse_targets() {
        let mut terminal = Terminal::new(TestBackend::new(28, 10)).unwrap();
        let mut app = App::default();
        let mut view = View::new();
        let service = ServiceStatus::default();
        terminal
            .draw(|frame| view.draw(frame, &mut app, &service))
            .unwrap();
        for field in [
            Field::Connections,
            Field::About,
            Field::Settings,
            Field::Refresh,
        ] {
            let (rect, _) = view
                .hits
                .iter()
                .find(|(_, hit)| *hit == Hit::Field(field))
                .unwrap();
            assert!(view.hit_at(rect.x, rect.y) == Some(Hit::Field(field)));
        }
        app.activate(Field::Settings);
        terminal
            .draw(|frame| view.draw(frame, &mut app, &service))
            .unwrap();
        assert!(view
            .hits
            .iter()
            .any(|(_, hit)| *hit == Hit::Field(Field::Output)));
        assert!(!view
            .hits
            .iter()
            .any(|(_, hit)| *hit == Hit::Field(Field::Capture)));
        assert!(!view
            .hits
            .iter()
            .any(|(_, hit)| *hit == Hit::Field(Field::Refresh)));
        app.activate(Field::Home);
        app.activate(Field::About);
        terminal
            .draw(|frame| view.draw(frame, &mut app, &service))
            .unwrap();
        assert!(view
            .hits
            .iter()
            .any(|(_, hit)| *hit == Hit::Field(Field::OpenGitHub)));
        assert!(!view
            .hits
            .iter()
            .any(|(_, hit)| *hit == Hit::Field(Field::Settings)));
    }

    #[test]
    fn narrow_header_preserves_visible_mouse_navigation() {
        for width in [5, 8, 12, 16] {
            let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
            let mut app = App::default();
            let mut view = View::new();
            let service = ServiceStatus::default();
            for (page, actions) in [
                (
                    Page::Home,
                    [("⚙", Field::Settings), (CONNECT_GLYPH, Field::Connections)],
                ),
                (
                    Page::Connections,
                    [("‹", Field::Home), ("⚙", Field::Settings)],
                ),
            ] {
                if page == Page::Connections {
                    app.activate(Field::Connections);
                }
                terminal
                    .draw(|frame| view.draw(frame, &mut app, &service))
                    .unwrap();
                for (glyph, field) in actions {
                    let x = (0..width)
                        .find(|&column| {
                            terminal
                                .backend()
                                .buffer()
                                .cell((column, 1))
                                .unwrap()
                                .symbol()
                                == glyph
                        })
                        .unwrap();
                    assert!(view.hit_at(x, 1) == Some(Hit::Field(field)));
                    assert!(view.hit_at(x, 0) != Some(Hit::Field(field)));
                }
                assert!(!app.fields().contains(&Field::About));
            }
        }
    }

    #[test]
    fn about_hitbox_follows_the_painted_center_on_both_pages() {
        for width in [16, 28, 53, 54, 100] {
            let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
            let mut app = App::default();
            let mut view = View::new();
            let service = ServiceStatus::default();
            for page in [Page::Home, Page::Connections] {
                if page == Page::Connections {
                    app.activate(Field::Connections);
                }
                terminal
                    .draw(|frame| view.draw(frame, &mut app, &service))
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let first = (0..width)
                    .find(|&column| buffer.cell((column, 0)).unwrap().symbol() == "V")
                    .unwrap();
                for (offset, symbol) in ["V", "O", "W"].into_iter().enumerate() {
                    let column = first + offset as u16;
                    assert_eq!(buffer.cell((column, 0)).unwrap().symbol(), symbol);
                    assert!(view.hit_at(column, 0) == Some(Hit::Field(Field::About)));
                }
                assert!(!app.fields().contains(&Field::About));
            }
            app.help();
            terminal
                .draw(|frame| view.draw(frame, &mut app, &service))
                .unwrap();
            assert!(!view
                .hits
                .iter()
                .any(|(_, hit)| *hit == Hit::Field(Field::About)));
        }
    }

    #[test]
    fn nearby_count_keeps_refresh_and_hides_an_empty_group() {
        let mut app = App::default();
        let mut wide = Rows::new(40, Theme::new());
        wide.nearby(&app, "↻", Instant::now());
        assert_eq!(wide.rows.len(), 1);
        let heading = row_text(&wide.rows[0]);
        assert!(heading.starts_with("0 nearby devices"));
        assert!(heading.trim_end().ends_with('↻'));
        let mut view = View::new();
        let active_icon = view.refresh_icon(true);
        assert_ne!(active_icon, "↻");
        let mut refreshing = Rows::new(40, Theme::new());
        refreshing.nearby(&app, active_icon, Instant::now());
        let idle_target = &wide.rows[0].targets[0];
        let animated_target = &refreshing.rows[0].targets[0];
        assert_eq!(
            (animated_target.start, animated_target.width),
            (idle_target.start, idle_target.width),
        );
        assert!(row_text(&refreshing.rows[0])
            .trim_end()
            .ends_with(active_icon));
        assert_eq!(view.refresh_icon(false), "↻");

        let mut narrow = Rows::new(18, Theme::new());
        let mut snapshot = DaemonSnapshot::default();
        snapshot.peers.push(airbridge_core::discovery::Device {
            id: "peer".into(),
            name: "Phone".into(),
            kind: DeviceKind::Android,
        });
        app.apply_snapshot(snapshot);
        narrow.nearby(&app, "↻", Instant::now());
        assert_eq!(row_text(&narrow.rows[0]), "1 nearby device");
        assert_eq!(row_text(&narrow.rows[1]).trim(), "↻");
        assert!(row_text(&narrow.rows[2]).starts_with('╭'));
    }

    fn row_text(row: &Row) -> String {
        row.line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn backend_failures_render_plain_notices_and_preserve_route_guidance() {
        const BACKEND_DETAIL: &str = "Backend example error QZ-47";
        let mut snapshot = connected_media_state(vec![]);
        snapshot.discovery_error = Some(BACKEND_DETAIL.into());
        snapshot.scan_error = Some(BACKEND_DETAIL.into());
        snapshot.live.as_mut().unwrap().audio_error = Some(BACKEND_DETAIL.into());
        let mut app = App::new();
        app.apply_snapshot(snapshot.clone());
        let mut terminal = Terminal::new(TestBackend::new(78, 27)).unwrap();
        let mut view = View::with_motion(false, false);
        let service = ServiceStatus {
            state: ServiceState::Failed,
            enabled: Some(false),
            error: Some(BACKEND_DETAIL.into()),
            ..ServiceStatus::default()
        };
        let audio_notice = "Audio failed. Check the selected audio devices.";
        for page in [Page::Home, Page::PeerAudio, Page::Settings] {
            if page == Page::PeerAudio {
                app.activate(Field::PeerAudio);
            } else if page == Page::Settings {
                app.activate(Field::Home);
                app.activate(Field::Settings);
            }
            assert_eq!(app.page, page);
            terminal
                .draw(|frame| view.draw(frame, &mut app, &service))
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert!(!buffer_contains(buffer, BACKEND_DETAIL));
            assert_eq!(
                buffer_contains(buffer, "Could not find nearby devices. Try Refresh."),
                page == Page::Home
            );
            assert_eq!(
                buffer_contains(buffer, audio_notice),
                page != Page::Settings,
                "unexpected audio warning on {page:?}"
            );
            if page == Page::Settings {
                assert!(buffer_contains(buffer, "Could not change the VOW service."));
                assert!(buffer_contains(
                    buffer,
                    "Sound device scan failed. Rescan sound devices."
                ));
                assert!(view
                    .hits
                    .iter()
                    .any(|(_, hit)| *hit == Hit::Field(Field::RunService)));
            }
        }

        let guidance = crate::audio::PEER_OUTPUT_GUIDANCE;
        snapshot.live.as_mut().unwrap().audio_error = Some(format!(
            "Sending audio: {BACKEND_DETAIL}. Playing peer audio: {guidance}."
        ));
        app.apply_snapshot(snapshot);
        app.activate(Field::Home);
        terminal
            .draw(|frame| view.draw(frame, &mut app, &service))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert!(buffer_contains(buffer, guidance));
        assert!(!buffer_contains(buffer, BACKEND_DETAIL));
    }

    #[test]
    fn live_metrics_do_not_present_network_timing_as_audio_latency() {
        let mut snapshot = connected_media_state(vec![]);
        let stats = &mut snapshot.live.as_mut().unwrap().stats;
        stats.rtt_ms = Some(30.0);
        stats.audio_error_permille = Some(72);
        let mut app = App::new();
        app.apply_snapshot(snapshot);

        let mut rows = Rows::new(40, Theme::new());
        rows.expanded_device(&app, Instant::now());
        let lines: Vec<_> = rows.rows.iter().map(row_text).collect();
        assert!(lines.iter().any(|line| line.contains("Send latency —")));
        assert!(lines.iter().any(|line| line.contains("Error 7.2%")));
        assert!(lines.iter().all(|line| !line.contains("15.0 ms")));
    }

    #[test]
    fn audio_latency_shows_directional_bounds_and_expires_visible_rows() {
        let mut snapshot = connected_media_state(vec![]);
        snapshot.direction = Direction::Duplex;
        let base = airbridge_core::monotonic_ns();
        let live = snapshot.live.as_mut().unwrap();
        live.receive_latency = Some(measured_snapshot(
            LatencyOrigin::PresentedAt(base),
            28_100_000,
            32_500_000,
            base + 1_000_000_000,
        ));
        live.send_latency = Some(measured_snapshot(
            LatencyOrigin::MappedEarliest(base),
            60_000_000,
            60_000_000,
            base + 2_000_000_000,
        ));
        live.stats.audio_error_permille = Some(0);
        let now = Instant::now();
        let error_until = now + Duration::from_millis(750);
        let mut app = App::new();
        app.apply_snapshot_at(snapshot.clone(), now);
        let mut display = app.displayed_metrics;
        display.error_until = Some(error_until);
        let live = snapshot.live.as_mut().unwrap();

        let mut duplex = Rows::new(120, Theme::new());
        duplex.link_metrics(Direction::Duplex, live, display, now, base + 900_000_000);
        assert_eq!(
            row_text(&duplex.rows[0]),
            "Latency 28–33 ms   Send latency 60 ms   Error 0.0%"
        );
        assert_eq!(
            duplex.rows[0].next_update,
            Some(now + Duration::from_millis(100))
        );

        let mut send = Rows::new(80, Theme::new());
        send.link_metrics(Direction::Send, live, display, now, base + 900_000_000);
        assert_eq!(row_text(&send.rows[0]), "Send latency 60 ms   Error 0.0%");

        let mut historical = Rows::new(80, Theme::new());
        historical.link_metrics(Direction::Receive, live, display, now, base + 1_000_000_000);
        assert_eq!(
            row_text(&historical.rows[0]),
            "Last measured latency 28–33 ms   Error 0.0%"
        );

        display.receive = None;
        let mut compact = Rows::new(18, Theme::new());
        compact.link_metrics(Direction::Receive, live, display, now, base + 1_000_000_000);
        assert_eq!(row_text(&compact.rows[0]), "Latency —");
        assert_eq!(row_text(&compact.rows[1]), "Error 0.0%");
        assert_eq!(compact.rows[0].next_update, Some(error_until));

        live.stats.audio_error_permille = None;
        let mut idle = Rows::new(50, Theme::new());
        idle.link_metrics(Direction::Receive, live, display, now, base + 1_000_000_000);
        assert_eq!(row_text(&idle.rows[0]), "Latency —   Error unavailable");
        assert!(idle.rows[0].next_update.is_none());

        let mut paused = Rows::new(50, Theme::new());
        paused.link_metrics(Direction::Paused, live, display, now, base + 900_000_000);
        assert_eq!(row_text(&paused.rows[0]), "Latency —   Error unavailable");
    }

    #[test]
    fn home_labels_the_previous_audio_measurement_during_a_gap() {
        let mut state = connected_media_state(Vec::new());
        let origin = airbridge_core::monotonic_ns();
        let sample = measured_snapshot(
            LatencyOrigin::MappedEarliest(origin),
            24_000_000,
            27_000_000,
            origin + 1_000_000_000,
        );
        let now = Instant::now();
        state.live.as_mut().unwrap().send_latency = Some(sample);
        let mut app = App::new();
        app.apply_snapshot_at(state.clone(), now);
        let mut terminal = Terminal::new(TestBackend::new(78, 22)).unwrap();
        let mut view = View::with_motion(false, false);
        let service = ServiceStatus::default();
        terminal
            .draw(|frame| view.draw(frame, &mut app, &service))
            .unwrap();
        assert!(buffer_contains(
            terminal.backend().buffer(),
            "Send latency 24–27 ms"
        ));

        let metric_row_count = |app: &App, width, at| {
            let mut rows = Rows::new(width, Theme::new());
            rows.expanded_device(app, at);
            rows.rows.len()
        };
        let widths = [15, 31, 43, 80];
        let heights = widths.map(|width| metric_row_count(&app, width, now));
        let history_until = app.displayed_metrics.send.unwrap().until;
        state
            .live
            .as_mut()
            .unwrap()
            .send_latency
            .as_mut()
            .unwrap()
            .observation = None;
        app.apply_snapshot_at(state, now + Duration::from_millis(250));
        assert_eq!(
            heights,
            widths.map(|width| metric_row_count(&app, width, now + Duration::from_secs(1)))
        );
        terminal
            .draw(|frame| view.draw(frame, &mut app, &service))
            .unwrap();
        assert!(buffer_contains(
            terminal.backend().buffer(),
            "Last measured send latency 24–27 ms"
        ));
        let mut waiting = Rows::new(76, Theme::new());
        waiting.expanded_device(&app, history_until - Duration::from_secs(1));
        assert!(waiting
            .rows
            .iter()
            .any(|row| row.next_update == Some(history_until)));
        let mut expired = Rows::new(76, Theme::new());
        expired.expanded_device(&app, history_until);
        assert!(expired
            .rows
            .iter()
            .any(|row| row_text(row).contains("Send latency —")));
        assert!(expired
            .rows
            .iter()
            .all(|row| !row_text(row).contains("24–27 ms")));
    }

    #[test]
    fn home_expires_error_after_stalled_status_and_accepts_fresh_zero() {
        let now = Instant::now();
        let mut state = connected_media_state(Vec::new());
        state.live.as_mut().unwrap().stats.audio_error_permille = Some(250);
        let mut app = App::new();
        app.apply_status(state.clone(), now);
        let mut terminal = Terminal::new(TestBackend::new(78, 22)).unwrap();
        let mut view = View::with_motion(false, false);
        let service = ServiceStatus::default();
        let mut display = |app: &mut App, at, text| {
            terminal
                .draw(|frame| view.draw_at(frame, app, &service, at))
                .unwrap();
            assert!(buffer_contains(terminal.backend().buffer(), text));
            view.next_animation_frame()
        };
        assert_eq!(
            display(&mut app, now, "Error 25.0%"),
            Some(now + Duration::from_millis(750))
        );
        let observed = now + Duration::from_millis(400);
        app.apply_status(state.clone(), observed);
        display(&mut app, now + Duration::from_millis(900), "Error 25.0%");
        display(
            &mut app,
            observed + Duration::from_millis(750),
            "Error unavailable",
        );
        assert!(app.apply_status(state.clone(), now + Duration::from_millis(1400)));
        display(&mut app, now + Duration::from_millis(1400), "Error 25.0%");
        state.live.as_mut().unwrap().stats.audio_error_permille = Some(0);
        app.apply_status(state.clone(), now + Duration::from_secs(2));
        display(&mut app, now + Duration::from_secs(2), "Error 0.0%");
        for rate in [Some(1001), None] {
            state.live.as_mut().unwrap().stats.audio_error_permille = rate;
            app.apply_status(state.clone(), now + Duration::from_secs(2));
            display(&mut app, now + Duration::from_secs(2), "Error unavailable");
        }
    }

    #[test]
    fn connections_only_list_saved_devices_with_forget() {
        let mut app = App::default();
        let mut snapshot = DaemonSnapshot::default();
        snapshot.known_peers.push(Peer {
            id: "saved-phone".into(),
            name: "Saved phone".into(),
            kind: DeviceKind::Android,
        });
        app.apply_snapshot(snapshot);
        app.activate(Field::Connections);
        let mut rows = Rows::new(40, Theme::new());
        rows.connections(&app);
        assert!(rows
            .rows
            .iter()
            .any(|row| row_text(row).contains("Saved phone")));
        assert!(!rows
            .rows
            .iter()
            .any(|row| row_text(row).contains("Offline")));
        let targets: Vec<_> = rows.rows.iter().flat_map(|row| &row.targets).collect();
        assert_eq!(targets.len(), 1);
        assert!(targets[0].hit == Hit::Field(Field::Forget(0)));
    }

    #[test]
    fn peer_failures_render_in_their_home_rows_and_never_in_utility_pages() {
        let mut app = App::default();
        let mut snapshot = DaemonSnapshot::default();
        snapshot.peers.extend([
            Peer {
                id: "android-1".into(),
                name: "Phone".into(),
                kind: DeviceKind::Android,
            },
            Peer {
                id: "android-2".into(),
                name: "Phone".into(),
                kind: DeviceKind::Android,
            },
        ]);
        snapshot.known_peers.push(Peer {
            id: "saved".into(),
            name: "Offline laptop".into(),
            kind: DeviceKind::Laptop,
        });
        app.apply_snapshot(snapshot);
        let connect_warning = "The peer refused the connection";
        let forget_warning = "Could not change saved connections";
        app.show_action_error(
            app.capture_action(DaemonCommand::Connect {
                peer_id: "android-2".into(),
            }),
            connect_warning.into(),
        );
        app.show_action_error(
            app.capture_action(DaemonCommand::Forget {
                peer_id: "saved".into(),
            }),
            forget_warning.into(),
        );

        let mut terminal = Terminal::new(TestBackend::new(75, 22)).unwrap();
        let mut view = View::new();
        let mut render = |app: &mut App| {
            terminal
                .draw(|frame| view.draw(frame, app, &ServiceStatus::default()))
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        let home = render(&mut app);
        assert!(home.contains(&format!("Offline laptop · {forget_warning}")));
        assert!(home.contains("2 nearby devices"));
        assert!(home.contains("Phone (1)"));
        assert!(home.find("Phone (2)").unwrap() < home.find(connect_warning).unwrap());
        assert_eq!(home.matches(connect_warning).count(), 1);
        for page in [Field::Connections, Field::Settings] {
            app.activate(page);
            let screen = render(&mut app);
            assert!(!screen.contains(connect_warning));
            assert!(!screen.contains(forget_warning));
        }
    }

    fn media_fixture() -> MediaPlayer {
        MediaPlayer {
            id: 17,
            name: "Remote player".into(),
            title: Some("Remote track".into()),
            artist: None,
            playback: MediaPlayback::Paused,
            can_play: true,
            can_pause: false,
            can_next: true,
            can_previous: true,
            can_seek_backward: true,
            can_seek_forward: false,
            can_rewind: false,
            can_fast_forward: false,
            position_ms: Some(12_000),
            duration_ms: Some(24_000),
            seek_token: None,
        }
    }

    fn connected_media_state(players: Vec<MediaPlayer>) -> crate::app::DaemonSnapshot {
        use airbridge_core::{MediaSnapshot, Stats};

        let peer = Peer {
            id: "phone".into(),
            name: "Phone".into(),
            kind: DeviceKind::Android,
        };
        let mut snapshot = crate::app::DaemonSnapshot::default();
        snapshot.live = Some(serde_json::from_value(serde_json::json!({
            "id": "link",
            "session_id": "media-layout",
            "peer_name": peer.name,
            "peer": peer,
            "stats": Stats { peer: Some("127.0.0.1:49760".parse().unwrap()), ..Default::default() },
            "media": MediaSnapshot { supported: true, players },
            "phase": "Running",
            "dropped_frames": 0,
        })).unwrap());
        snapshot
    }

    #[test]
    fn persistent_reconnecting_media_rows_stay_readonly_through_retries_loading_and_inventory() {
        let now = Instant::now();
        for width in [27, 88] {
            let mut player = media_fixture();
            player.name = "Music".into();
            player.title = Some("Track".into());
            player.seek_token = Some(91);
            let known = connected_media_state(vec![player]);
            let peer = known.live.as_ref().unwrap().peer.clone().unwrap();
            let mut value = serde_json::to_value(&known).unwrap();
            value["selected"] = serde_json::json!({"id": "link", "peer": peer, "audio_warning": null});
            let known: crate::app::DaemonSnapshot = serde_json::from_value(value.clone()).unwrap();
            let mut app = App::new();
            app.apply_snapshot_at(known.clone(), now);
            let mut view = View::with_motion(false, false);
            let mut terminal = Terminal::new(TestBackend::new(width, 60)).unwrap();
            terminal.draw(|frame| view.draw_at(frame, &mut app, &ServiceStatus::default(), now)).unwrap();
            assert!(view.hits.iter().any(|(_, hit)| *hit == Hit::Field(Field::Media(17, MediaAction::Play))));
            value["live"]["stats"]["peer"] = serde_json::Value::Null;
            value["recovering"] = value["selected"].take();
            let loss: crate::app::DaemonSnapshot = serde_json::from_value(value.clone()).unwrap();
            let loss_at = now + Duration::from_millis(500);
            app.apply_snapshot_at(loss, loss_at);
            let rows = app.recovery_media_rows().unwrap();
            let mut shapes = Rows::new(23, Theme::new());
            shapes.recovery_media_player(&rows[0]);
            assert!(shapes.rows.iter().all(|row| row.targets.is_empty() && row.next_update.is_none()));
            let mut original_shapes = Rows::new(23, Theme::new());
            let known_player = &known.live.as_ref().unwrap().media.players[0];
            original_shapes.media_player(known_player, known_player.position_ms, None);
            assert_eq!(shapes.rows.iter().map(row_text).collect::<Vec<_>>(),
                original_shapes.rows.iter().map(row_text).collect::<Vec<_>>());
            let mut original_glyph_cells = None;
            for (attempt, elapsed) in [0, 1_000, 4_000, 8_000, 15_000].into_iter().enumerate() {
                let at = loss_at + Duration::from_millis(elapsed);
                if elapsed > 0 {
                    value["live"] = serde_json::Value::Null;
                    value["approved"] = serde_json::json!(true);
                    value["pending"] = serde_json::json!({
                        "id": format!("retry-{attempt}"), "device": known.live.as_ref().unwrap().peer.clone(),
                        "direction": if attempt % 2 == 0 { "Incoming" } else { "Outgoing" },
                    });
                    app.apply_snapshot_at(serde_json::from_value(value.clone()).unwrap(), at);
                }
                terminal.draw(|frame| view.draw_at(frame, &mut app, &ServiceStatus::default(), at)).unwrap();
                let buffer = terminal.backend().buffer();
                for text in ["Reconnecting", "Music", "0:12", "▶"] { assert!(buffer_contains(buffer, text)); }
                assert!(!view.hits.iter().any(|(_, hit)| matches!(hit, Hit::Field(Field::Media(..) | Field::Seek(_)))));
                assert!(view.seek_offset(17, 12).is_none());
                let glyph_cells: Vec<_> = buffer.content().iter().enumerate()
                    .filter(|(_, cell)| matches!(cell.symbol(), "▶" | "⏮" | "⏭" | "↶"))
                    .map(|(index, cell)| (index, cell.symbol().to_owned(), cell.modifier)).collect();
                assert!(glyph_cells.iter().all(|(_, _, style)| style.contains(Modifier::DIM)));
                if let Some(original) = &original_glyph_cells { assert_eq!(&glyph_cells, original); }
                else { original_glyph_cells = Some(glyph_cells); }
                assert!(!app.fields().iter().any(|field| matches!(field, Field::Media(..) | Field::Seek(_))));
            }
            let mut loading = serde_json::to_value(&known).unwrap();
            loading["live"]["session_id"] = serde_json::json!("new-active-loading");
            loading["live"]["media"] = serde_json::json!({"supported": false, "players": []});
            for elapsed in [16, 30] {
                let at = loss_at + Duration::from_secs(elapsed);
                app.apply_snapshot_at(serde_json::from_value(loading.clone()).unwrap(), at);
                terminal.draw(|frame| view.draw_at(frame, &mut app, &ServiceStatus::default(), at)).unwrap();
                assert!(app.active_live().is_some());
                let buffer = terminal.backend().buffer();
                for text in ["Music", "Track", "0:12", "▶"] { assert!(buffer_contains(buffer, text)); }
                assert!(buffer.content().iter().find(|cell| cell.symbol() == "▶").unwrap().modifier.contains(Modifier::DIM));
                assert!(!view.hits.iter().any(|(_, hit)| matches!(hit, Hit::Field(Field::Media(..) | Field::Seek(_)))));
                assert!(view.seek_offset(17, 12).is_none());
                assert!(!app.fields().iter().any(|field| matches!(field, Field::Media(..) | Field::Seek(_))));
            }
            let mut fresh = loading.clone();
            fresh["live"]["media"] = serde_json::to_value(&known.live.as_ref().unwrap().media).unwrap();
            app.apply_snapshot_at(serde_json::from_value(fresh.clone()).unwrap(), loss_at + Duration::from_secs(31));
            terminal.draw(|frame| view.draw_at(frame, &mut app, &ServiceStatus::default(), loss_at + Duration::from_secs(31))).unwrap();
            assert!(app.recovery_media_rows().is_none());
            assert!(view.hits.iter().any(|(_, hit)| *hit == Hit::Field(Field::Media(17, MediaAction::Play))));
            let mut unknown = fresh.clone();
            let row = &mut unknown["live"]["media"]["players"][0];
            row["playback"] = serde_json::json!("Unknown");
            row["title"] = serde_json::json!("New item");
            row["can_play"] = serde_json::json!(false);
            for key in ["position_ms", "duration_ms", "seek_token"] { row[key] = serde_json::Value::Null; }
            app.apply_snapshot_at(serde_json::from_value(unknown.clone()).unwrap(), loss_at + Duration::from_secs(32));
            terminal.draw(|frame| view.draw_at(frame, &mut app, &ServiceStatus::default(), loss_at + Duration::from_secs(32))).unwrap();
            assert!(buffer_contains(terminal.backend().buffer(), "New item"));
            assert!(!buffer_contains(terminal.backend().buffer(), "Track"));
            assert!(!view.hits.iter().any(|(_, hit)| matches!(hit, Hit::Field(Field::Media(..) | Field::Seek(_)))));
            let mut lost_unknown = unknown.clone();
            lost_unknown["live"]["stats"]["peer"] = serde_json::Value::Null;
            lost_unknown["recovering"] = lost_unknown["selected"].take();
            app.apply_snapshot_at(serde_json::from_value(lost_unknown).unwrap(), loss_at + Duration::from_secs(33));
            terminal.draw(|frame| view.draw_at(frame, &mut app, &ServiceStatus::default(), loss_at + Duration::from_secs(33))).unwrap();
            assert!(buffer_contains(terminal.backend().buffer(), "New item"));
            assert!(!buffer_contains(terminal.backend().buffer(), "▶"));
            unknown["live"]["media"]["players"] = serde_json::json!([]);
            for (offset, state) in [(34, unknown), (35, loading)] {
                app.apply_snapshot_at(serde_json::from_value(state).unwrap(), loss_at + Duration::from_secs(offset));
                terminal.draw(|frame| view.draw_at(frame, &mut app, &ServiceStatus::default(), loss_at + Duration::from_secs(offset))).unwrap();
                assert!(!buffer_contains(terminal.backend().buffer(), "Music"));
            }
            app.apply_snapshot_at(serde_json::from_value(fresh.clone()).unwrap(), loss_at + Duration::from_secs(36));
            fresh["live"]["stats"]["peer"] = serde_json::Value::Null;
            fresh["recovering"] = fresh["selected"].take();
            app.apply_snapshot_at(serde_json::from_value(fresh).unwrap(), loss_at + Duration::from_secs(37));
            app.activate(Field::Disconnect);
            terminal.draw(|frame| view.draw_at(frame, &mut app, &ServiceStatus::default(), loss_at + Duration::from_secs(37))).unwrap();
            assert!(!buffer_contains(terminal.backend().buffer(), "Music"));
        }
    }

    #[test]
    fn unknown_media_retains_disabled_control_geometry_without_hits_or_animation() {
        for width in [27, 88] {
            let mut player = media_fixture();
            player.seek_token = Some(91);
            let known = connected_media_state(vec![player]);
            let mut app = App::new();
            app.apply_snapshot(known.clone());
            let mut view = View::with_motion(false, false);
            let mut terminal = Terminal::new(TestBackend::new(width, 60)).unwrap();
            terminal.draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default())).unwrap();
            let before = terminal.backend().buffer().clone();
            let controls: Vec<_> = view.hits.iter().copied().filter(|(_, hit)| {
                matches!(hit, Hit::Field(Field::Media(..) | Field::Seek(_)))
            }).collect();
            assert!(!controls.is_empty());
            let mut unavailable = known.clone();
            let player = &mut unavailable.live.as_mut().unwrap().media.players[0];
            player.playback = MediaPlayback::Unknown;
            player.can_play = false;
            player.can_previous = false;
            player.can_next = false;
            player.can_seek_backward = false;
            player.position_ms = None;
            player.duration_ms = None;
            player.seek_token = None;
            app.apply_snapshot(unavailable);
            terminal.draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default())).unwrap();
            let after = terminal.backend().buffer();
            for (rect, _) in controls {
                assert!(view.hit_at(rect.x, rect.y).is_none());
                for y in rect.y..rect.bottom() {
                    for x in rect.x..rect.right() {
                        assert_eq!(before[(x, y)].symbol(), after[(x, y)].symbol(), "{width} columns at{x},{y}");
                        assert!(after[(x, y)].modifier.contains(Modifier::DIM));
                    }
                }
            }
            assert!(!view.hits.iter().any(|(_, hit)| matches!(hit, Hit::Field(Field::Media(..) | Field::Seek(_)))));
            assert!(view.seek_offset(17, 12).is_none());
            let live = app.active_live().unwrap();
            let player = &live.media.players[0];
            let mut rows = Rows::new(23, Theme::new());
            rows.unavailable_media_player(player, app.unavailable_media_layout(player).unwrap());
            assert!(rows.rows.iter().all(|row| row.targets.is_empty() && row.next_update.is_none()));
            drop(view);
            assert!(app.unavailable_media_layout(player).is_none());
            let mut view = View::with_motion(false, false);
            terminal.draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default())).unwrap();
            assert!(!buffer_contains(terminal.backend().buffer(), "▶"));
            assert!(!view.hits.iter().any(|(_, hit)| matches!(hit, Hit::Field(Field::Media(..) | Field::Seek(_)))));
            app.apply_snapshot(known);
            terminal.draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default())).unwrap();
            assert!(view.hits.iter().any(|(_, hit)| *hit == Hit::Field(Field::Media(17, MediaAction::Play))));
            assert!(view.seek_offset(17, 12).is_some());
        }
    }

    #[test]
    fn trackless_unknown_keeps_transport_and_following_player_in_place() {
        let mut first = media_fixture();
        first.name = "Player A".into();
        first.title = Some("Old A item".into());
        first.position_ms = Some(8_000);
        first.duration_ms = Some(37_000);
        first.seek_token = Some(91);
        first.can_seek_backward = false;
        let mut second = first.clone();
        second.id = 18;
        second.name = "Player B".into();
        second.title = Some("Other item".into());
        second.position_ms = Some(12_000);
        second.duration_ms = Some(24_000);
        second.seek_token = Some(92);
        let known = connected_media_state(vec![first, second]);
        let mut unavailable = known.clone();
        let first = &mut unavailable.live.as_mut().unwrap().media.players[0];
        first.playback = MediaPlayback::Unknown;
        first.title = None;
        first.position_ms = None;
        first.duration_ms = None;
        first.seek_token = None;
        first.can_play = false;
        first.can_previous = false;
        first.can_next = false;

        let mut recovered = known.clone();
        let first = &mut recovered.live.as_mut().unwrap().media.players[0];
        first.title = Some("Fresh A item".into());
        first.seek_token = Some(93);
        first.duration_ms = Some(31_000);

        let player_hits = |view: &View, player| {
            view.hits
                .iter()
                .copied()
                .filter(|(_, hit)| matches!(hit,
                    Hit::Field(Field::Media(id, _) | Field::Seek(id)) if *id == player))
                .collect::<Vec<_>>()
        };
        let header_y = |buffer: &Buffer| {
            (0..buffer.area.height)
                .find(|&y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                        .contains("Player B")
                })
                .unwrap()
        };
        let play = Field::Media(17, MediaAction::Play);
        for width in [88, 27] {
            let now = Instant::now();
            let mut app = App::new();
            app.apply_snapshot_at(known.clone(), now);
            let mut view = View::with_motion(false, false);
            let mut terminal = Terminal::new(TestBackend::new(width, 40)).unwrap();
            let service = ServiceStatus::default();
            terminal.draw(|frame| view.draw_at(frame, &mut app, &service, now)).unwrap();

            let first_hits = player_hits(&view, 17);
            let second_hits = player_hits(&view, 18);
            assert!(!second_hits.is_empty());
            let before = terminal.backend().buffer();
            let second_header_y = header_y(before);
            let first_play = first_hits.iter()
                .filter(|(_, hit)| *hit == Hit::Field(play))
                .find_map(|(rect, _)| {
                    (rect.x..rect.right())
                        .find(|&x| before[(x, rect.y)].symbol() == "▶")
                        .map(|x| (x, rect.y))
                })
                .unwrap();
            assert!(!before[first_play].modifier.contains(Modifier::DIM));
            assert!(buffer_contains(before, "Old A item"));
            assert!(buffer_contains(before, "0:08"));
            assert!(buffer_contains(before, "0:37"));
            let old_track = first_hits.iter()
                .find(|(_, hit)| *hit == Hit::Field(Field::Seek(17)))
                .unwrap().0;

            app.activate(play);
            app.begin_pointer_seek(17, 1, 2);
            app.finish_pointer_seek();
            assert_eq!(app.focus, Field::Seek(17));

            for (step, via_about) in [(1, false), (2, false), (3, true)] {
                let at = now + Duration::from_secs(step);
                if via_about {
                    app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
                    terminal.draw(|frame| view.draw_at(frame, &mut app, &service, at)).unwrap();
                    assert_eq!(app.page, Page::About);
                    assert!(buffer_contains(
                        terminal.backend().buffer(),
                        concat!("Version ", env!("CARGO_PKG_VERSION")),
                    ));
                    assert!(view.hits.iter().all(|(_, hit)| {
                        !matches!(hit, Hit::Field(Field::Media(..) | Field::Seek(_)))
                    }));
                    assert!(app.take_actions().is_empty());
                    // Return in the same painter with the same Unknown snapshot.
                    app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                    assert_eq!(app.page, Page::Home);
                } else {
                    app.apply_snapshot_at(unavailable.clone(), at);
                }
                terminal.draw(|frame| view.draw_at(frame, &mut app, &service, at)).unwrap();
                let after = terminal.backend().buffer();
                assert_eq!(header_y(after), second_header_y, "{width} columns");
                assert!(
                    player_hits(&view, 18) == second_hits,
                    "Player B hit regions changed at {width} columns on step {step} (via About: {via_about})",
                );
                assert!(player_hits(&view, 17).is_empty());
                assert_eq!(after[first_play].symbol(), "▶");
                assert!(after[first_play].modifier.contains(Modifier::DIM));
                assert!(view.hit_at(first_play.0, first_play.1).is_none());
                assert!(view.seek_offset(17, old_track.x).is_none());
                for y in old_track.y..=old_track.y + 1 {
                    for x in old_track.x..old_track.right() {
                        assert_eq!(after[(x, y)].symbol(), " ");
                        assert!(view.hit_at(x, y).is_none());
                    }
                }
                for text in ["Old A item", "0:08", "0:37"] {
                    assert!(!buffer_contains(after, text), "stale {text}");
                }
                assert!(!matches!(app.focus, Field::Media(17, _) | Field::Seek(17)));
                assert!(!app.fields().iter().any(|field| {
                    matches!(field, Field::Media(17, _) | Field::Seek(17))
                }));
                let player = &app.active_live().unwrap().media.players[0];
                let (position, animation) = app.media_position_at(player, at);
                assert!(position.is_none() && animation.is_none());
                assert!(app.take_actions().is_empty());
            }

            // Stale callers may still invoke the helpers directly without a hit.
            app.activate(play);
            app.begin_pointer_seek(17, 1, 2);
            app.finish_pointer_seek();
            assert!(app.take_actions().is_empty());

            let at = now + Duration::from_secs(4);
            app.apply_snapshot_at(recovered.clone(), at);
            terminal.draw(|frame| view.draw_at(frame, &mut app, &service, at)).unwrap();
            assert!(buffer_contains(terminal.backend().buffer(), "Fresh A item"));
            let hits = player_hits(&view, 17);
            let track = hits.iter()
                .find(|(_, hit)| *hit == Hit::Field(Field::Seek(17)))
                .unwrap().0;
            let (offset, extent) = view.seek_offset(17, track.right() - 1).unwrap();
            app.begin_pointer_seek(17, offset, extent);
            app.finish_pointer_seek();
            let commands: Vec<_> = app.take_actions().into_iter().map(|action| action.command).collect();
            assert_eq!(commands, [DaemonCommand::SeekMedia {
                session_id: "media-layout".into(),
                player_id: 17,
                track_token: 93,
                position_ms: 31_000,
            }]);
        }
    }

    #[test]
    fn trackless_unknown_keeps_passive_timeline_space() {
        let play = Field::Media(17, MediaAction::Play);
        let second_seek = Field::Seek(18);
        let row_text = |buffer: &Buffer, y| {
            (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>()
        };
        let row_with = |buffer: &Buffer, text: &str| {
            (0..buffer.area.height).find(|&y| row_text(buffer, y).contains(text)).unwrap()
        };
        let second_hits = |view: &View| {
            view.hits.iter().copied().filter(|(_, hit)| {
                matches!(hit, Hit::Field(Field::Media(18, _) | Field::Seek(18)))
            }).collect::<Vec<_>>()
        };

        for (position, duration, elapsed_text, total_text) in [
            (Some(8_000), Some(37_000), "0:08", Some("0:37")),
            (None, Some(37_000), UNKNOWN_MEDIA_TIME, Some("0:37")),
            (Some(8_000), None, "Elapsed 0:08", None),
            (Some(8_000), Some(0), "Elapsed 0:00", None),
        ] {
            let mut first = media_fixture();
            first.name = "Player A".into();
            first.title = Some("Old A item".into());
            first.position_ms = position;
            first.duration_ms = duration;
            first.can_seek_backward = false;
            let mut second = media_fixture();
            second.name = "Player B".into();
            second.title = Some("Other item".into());
            second.id = 18;
            second.seek_token = Some(92);
            second.can_seek_backward = false;
            let known = connected_media_state(vec![first, second]);
            let mut unavailable = known.clone();
            let first = &mut unavailable.live.as_mut().unwrap().media.players[0];
            first.playback = MediaPlayback::Unknown;
            first.title = None;
            first.position_ms = None;
            first.duration_ms = None;
            first.can_play = false;
            first.can_previous = false;
            first.can_next = false;

            for width in [88, 27] {
                let now = Instant::now();
                let mut app = App::new();
                app.apply_snapshot_at(known.clone(), now);
                let mut view = View::with_motion(false, false);
                let mut terminal = Terminal::new(TestBackend::new(width, 40)).unwrap();
                let service = ServiceStatus::default();
                terminal.draw(|frame| view.draw_at(frame, &mut app, &service, now)).unwrap();

                let before = terminal.backend().buffer();
                let first_play = view.hits.iter().filter(|(_, hit)| *hit == Hit::Field(play))
                    .find_map(|(rect, _)| {
                        (rect.x..rect.right())
                            .find(|&x| before[(x, rect.y)].symbol() == "▶")
                            .map(|x| (x, rect.y))
                    })
                    .unwrap();
                let b_header = row_with(before, "Player B");
                let b_hits = second_hits(&view);
                let pane = b_hits.iter().find(|(_, hit)| *hit == Hit::Field(second_seek)).unwrap().0;
                let start_y = row_with(before, "Old A item") + 1;
                let label_y = start_y + u16::from(total_text.is_some());
                let label = row_text(before, label_y);
                assert!(label.contains(elapsed_text));
                if let Some(total) = total_text {
                    assert!(label.contains(total));
                    assert!(row_text(before, start_y).contains('┈'));
                }
                assert!(!app.fields().contains(&Field::Seek(17)));
                assert!(view.seek_offset(17, pane.x).is_none());

                app.activate(play);
                let at = now + Duration::from_secs(1);
                app.apply_snapshot_at(unavailable.clone(), at);
                terminal.draw(|frame| view.draw_at(frame, &mut app, &service, at)).unwrap();

                let after = terminal.backend().buffer();
                assert_eq!(row_with(after, "Player B"), b_header);
                assert!(
                    second_hits(&view) == b_hits,
                    "Player B hit regions changed at {width} columns (position: {position:?}, duration: {duration:?})",
                );
                assert_eq!(after[first_play].symbol(), "▶");
                assert!(after[first_play].modifier.contains(Modifier::DIM));
                assert!(view.hit_at(first_play.0, first_play.1).is_none());
                for y in start_y..=label_y {
                    for x in pane.x..pane.right() {
                        assert_eq!(after[(x, y)].symbol(), " ");
                        assert!(view.hit_at(x, y).is_none());
                    }
                }
                assert!(!buffer_contains(after, "Old A item"));
                assert!(view.hits.iter().all(|(_, hit)| {
                    !matches!(hit, Hit::Field(Field::Media(17, _) | Field::Seek(17)))
                }));
                assert!(!app.fields().iter().any(|field| {
                    matches!(field, Field::Media(17, _) | Field::Seek(17))
                }));
                let player = &app.active_live().unwrap().media.players[0];
                let (position, animation) = app.media_position_at(player, at);
                assert!(position.is_none() && animation.is_none());
                assert!(app.take_actions().is_empty());
            }
        }
    }

    #[test]
    fn trackless_zero_duration_keeps_the_clamped_elapsed_label_height() {
        let mut player = media_fixture();
        player.name = "Player".into();
        player.title = None;
        player.position_ms = Some(600_000);
        player.duration_ms = Some(0);
        player.can_play = false;
        player.can_previous = false;
        player.can_next = false;
        player.can_seek_backward = false;

        let now = Instant::now();
        let mut app = App::new();
        app.apply_snapshot_at(connected_media_state(vec![player.clone()]), now);
        let known = &app.active_live().unwrap().media.players[0];
        let (position, advancing) = app.media_position_at(known, now);
        assert_eq!(position, Some(0));
        let mut before = Rows::new(12, Theme::new());
        before.media_player(known, position, advancing);
        assert_eq!(before.rows.len(), 2);
        assert_eq!(row_text(&before.rows[1]), "Elapsed 0:00");

        player.playback = MediaPlayback::Unknown;
        player.position_ms = None;
        player.duration_ms = None;
        app.apply_snapshot_at(connected_media_state(vec![player]), now + Duration::from_secs(1));
        let trackless = &app.active_live().unwrap().media.players[0];
        let layout = app.unavailable_media_layout(trackless).unwrap();
        assert_eq!(layout.trackless_timeline, Some(MediaTimelineShape::Elapsed { time_columns: 4 }));
        let mut after = Rows::new(12, Theme::new());
        after.unavailable_media_player(trackless, layout);
        assert_eq!(after.rows.len(), before.rows.len());
        let reserved = &after.rows[1];
        assert!(reserved.line.spans.is_empty() && reserved.targets.is_empty());
        assert!(reserved.focus_group.is_none() && reserved.next_update.is_none());
    }

    #[test]
    fn blank_timeline_follows_sampled_label_wrapping_at_tiny_widths() {
        for width in [1, 2, 4, 7, 12, 13, 24] {
            let assert_shape = |known: &Rows, shape| {
                let mut blank = Rows::new(width, Theme::new());
                blank.blank_media_timeline(shape);
                assert_eq!(blank.rows.len(), known.rows.len(), "{width} columns");
                assert!(blank.rows.iter().all(|row| {
                    row.line.spans.is_empty() && row.targets.is_empty()
                        && row.focus_group.is_none() && row.next_update.is_none()
                }));
            };
            for (position, elapsed_columns) in [(Some(59_000), 4), (None, 1)] {
                let mut progress = Rows::new(width, Theme::new());
                progress.media_progress(None, position, 36_000_000, None);
                assert_shape(&progress, MediaTimelineShape::Progress { elapsed_columns, total_columns: 8 });
            }

            let mut elapsed = Rows::new(width, Theme::new());
            let position = 36_000_000;
            elapsed.note(&media_elapsed_label(&media_time(position)), elapsed.theme.dim);
            assert_shape(&elapsed, MediaTimelineShape::Elapsed { time_columns: 8 });
        }
    }

    #[test]
    fn home_keeps_both_media_rows_and_scoped_controls_during_a_status_gap() {
        use std::io;

        use crate::{ipc::Update, DaemonStatus, DAEMON_STATUS_GRACE, UI_POLL_INTERVAL};

        let players = ["Music", "Radio"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| {
                let mut player = media_fixture();
                player.id += index as u32;
                player.name = name.into();
                player.title = None;
                player
            });
        let mut snapshot = connected_media_state(players.collect());
        let phone = snapshot.selected_device().unwrap().clone();
        snapshot.peers.extend([
            phone,
            Peer {
                id: "tablet".into(),
                name: "Tablet".into(),
                kind: DeviceKind::Android,
            },
        ]);
        let first_play = Field::Media(17, MediaAction::Play);
        let second_play = Field::Media(18, MediaAction::Play);
        let retry = || Update::Status(Err(io::ErrorKind::TimedOut.into()));
        let connected = || Update::Status(Ok(snapshot.clone()));

        for width in [76, 12] {
            for manager_stopped in [false, true] {
                let now = Instant::now();
                let mut app = App::new();
                let mut daemon = DaemonStatus::default();
                let mut view = View::with_motion(false, false);
                let mut terminal = Terminal::new(TestBackend::new(width, 48)).unwrap();
                let service = ServiceStatus::default();
                let mut render = |app: &mut App, at, phase: &str, attached, stale, rejected| {
                    terminal
                        .draw(|frame| view.draw_at(frame, app, &service, at))
                        .unwrap();
                    let buffer = terminal.backend().buffer();
                    let targets = [Field::PeerAudio, Field::Disconnect, first_play, second_play];
                    assert_eq!(app.status_is_stale(), stale, "{width} columns, {phase}");
                    assert_eq!(
                        app.peer_notices().any(|notice| matches!(&notice.message,
                            Notice::Error(text) if text == "Rejected")),
                        rejected,
                        "{width} columns, {phase}: wrong peer rejection state",
                    );
                    assert_eq!(buffer_contains(buffer, "Rejected"), rejected,
                        "{width} columns, {phase}: wrong rendered rejection state");
                    if stale {
                        assert!(matches!(app.visible_notice(), Some(Notice::Error(text))
                            if text.contains("Showing last known status.")),
                            "{width} columns, {phase}: missing stale notice");
                        if width == 76 {
                            assert!(buffer_contains(buffer, "Showing last known status."),
                                "{width} columns, {phase}: stale notice did not render");
                        }
                    }
                    if attached {
                        let row = |text: &str| {
                            let mut matches = buffer
                                .content()
                                .chunks(usize::from(width))
                                .enumerate()
                                .filter(|(_, cells)| {
                                    cells
                                        .iter()
                                        .map(|cell| cell.symbol())
                                        .collect::<String>()
                                        .contains(text)
                                });
                            let (y, _) = matches.next().unwrap_or_else(|| panic!("{width} columns, {phase}: missing {text}"));
                            assert!(matches.next().is_none(), "{width} columns, {phase}: repeated {text}");
                            y as u16
                        };
                        let [phone, music, radio, tablet] =
                            ["Phone", "Music", "Radio", "Tablet"].map(row);
                        assert!(phone < music && music < radio && radio < tablet);
                        let controls_end = if rejected {
                            let warning = row("Rejected");
                            assert!(phone < warning && warning < music);
                            warning
                        } else {
                            music
                        };
                        let [audio, disconnect, play_music, play_radio] = targets.map(|field| {
                            let (rect, _) = view
                                .hits
                                .iter()
                                .find(|(_, hit)| *hit == Hit::Field(field))
                                .unwrap_or_else(|| panic!("{width} columns, {phase}: missing {field:?}"));
                            assert!(view.hit_at(rect.x, rect.y) == Some(Hit::Field(field)));
                            rect.y
                        });
                        assert!((phone..controls_end).contains(&audio));
                        assert!((phone..controls_end).contains(&disconnect));
                        assert!((music + 1..radio).contains(&play_music));
                        assert!((radio + 1..tablet).contains(&play_radio));
                    } else {
                        for text in ["Music", "Radio", "Rejected"] {
                            assert!(!buffer_contains(buffer, text), "{width} columns, {phase}: retained {text}");
                        }
                        for field in targets {
                            assert!(!view.hits.iter().any(|(_, hit)| *hit == Hit::Field(field)),
                                "{width} columns, {phase}: retained {field:?} hitbox");
                        }
                    }
                };

                daemon.tick(&mut app, Some(true), false, vec![connected()], now);
                app.activate(first_play);
                let mut actions = app.take_actions();
                assert_eq!(actions.len(), 1);
                let action = actions.pop().unwrap();
                assert_eq!(
                    action.command,
                    DaemonCommand::MediaAction {
                        session_id: "media-layout".into(),
                        player_id: 17,
                        action: MediaAction::PlayPause,
                    },
                    "{width} columns: fresh click must dispatch a scoped toggle"
                );
                daemon.tick(
                    &mut app,
                    Some(true),
                    false,
                    vec![Update::Action(action, Err(io::Error::other("Rejected")))],
                    now,
                );
                render(&mut app, now, "initial rejection", true, false, true);

                let first_miss = now + UI_POLL_INTERVAL;
                daemon.tick(&mut app, Some(true), false, vec![retry()], first_miss);
                let grace_elapsed = first_miss + DAEMON_STATUS_GRACE;
                for at in [grace_elapsed, grace_elapsed + UI_POLL_INTERVAL] {
                    daemon.tick(&mut app, Some(true), false, vec![], at);
                    render(&mut app, at, "single missed poll", true, false, true);
                }

                let recovered = grace_elapsed + 2 * UI_POLL_INTERVAL;
                daemon.tick(&mut app, Some(true), false, vec![connected()], recovered);
                render(&mut app, recovered, "fresh status", true, false, true);

                let next_miss = recovered + UI_POLL_INTERVAL;
                daemon.tick(&mut app, Some(true), false, vec![retry()], next_miss);
                let (running, updates, at) = if manager_stopped {
                    (false, vec![connected()], next_miss + UI_POLL_INTERVAL)
                } else {
                    (true, vec![retry()], next_miss + DAEMON_STATUS_GRACE)
                };
                daemon.tick(&mut app, Some(running), false, updates, at);
                if manager_stopped {
                    render(&mut app, at, "confirmed stop", false, false, false);
                    assert!(app.take_actions().is_empty(), "{width} columns: stop retained commands");
                } else {
                    render(&mut app, at, "repeated status timeout", true, true, true);
                    assert!(app.take_actions().is_empty(), "{width} columns: timeout replayed a command");
                    app.activate(first_play);
                    render(&mut app, at, "new stale click", true, true, false);
                    let actions = app.take_actions();
                    assert_eq!(actions.len(), 1, "{width} columns: stale click must dispatch once");
                    assert_eq!(
                        actions[0].command,
                        DaemonCommand::MediaAction {
                            session_id: "media-layout".into(),
                            player_id: 17,
                            action: MediaAction::Play,
                        },
                        "{width} columns: stale click must dispatch scoped explicit Play"
                    );
                    daemon.tick(&mut app, Some(true), false, vec![connected()], at + UI_POLL_INTERVAL);
                    render(&mut app, at + UI_POLL_INTERVAL, "status recovered from stale", true, false, false);
                    assert!(app.take_actions().is_empty(), "{width} columns: recovery replayed a command");
                }
            }
        }
    }

    #[test]
    fn unicode_labels_keep_graphemes_within_their_cell_budget() {
        assert_eq!(clip("❤️❤️ Live", 4), "❤️…");
        assert_eq!(clip("👩‍🎤 Live", 3), "👩‍🎤…");
        assert_eq!(clip("e\u{301} Live", 2), "e\u{301}…");
        assert_eq!(clip("❤️", 0), "");
        assert_eq!(wrap("❤️❤️❤️", 4), ["❤️❤️", "❤️"]);
        assert_eq!(wrap("👩‍🎤👩‍🎤", 2), ["👩‍🎤", "👩‍🎤"]);
        assert_eq!(wrap("❤️x", 1), ["…", "x"]);
        assert_eq!(wrap("e\u{301}e\u{301}", 1), ["e\u{301}", "e\u{301}"]);
        assert_eq!(wrap("❤️", 0), [""]);
    }

    #[test]
    fn unicode_media_title_renders_with_the_play_control() {
        let mut player = media_fixture();
        player.name = "VLC".into();
        player.title = Some(format!("Mix {} Live", "❤️".repeat(12)));
        let play = Field::Media(player.id, MediaAction::Play);
        let snapshot = connected_media_state(vec![player]);
        for width in [27, 12, 76] {
            let mut app = App::new();
            app.apply_snapshot(snapshot.clone());
            app.focus(play);
            let mut view = View::with_motion(false, false);
            let mut terminal = Terminal::new(TestBackend::new(width, 50)).unwrap();
            terminal
                .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert!(buffer_contains(buffer, "VLC"));
            assert!(buffer_contains(buffer, "❤️"));
            assert!(app.focus == play);
            let (button, _) = view
                .hits
                .iter()
                .find(|(_, hit)| *hit == Hit::Field(play))
                .unwrap();
            assert!(view.hit_at(button.x, button.y) == Some(Hit::Field(play)));
            app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            let actions = app.take_actions();
            assert_eq!(actions.len(), 1);
            assert!(matches!(
                actions[0].command,
                DaemonCommand::MediaAction {
                    player_id: 17,
                    action: MediaAction::PlayPause,
                    ..
                }
            ));
        }
    }

    #[test]
    fn live_players_have_thin_noninteractive_separators_without_a_trailing_rule() {
        for (width, compact) in [(76, false), (27, false), (12, true), (8, true)] {
            for count in 0usize..=3 {
                let players = (0..count)
                    .map(|index| {
                        let mut player = media_fixture();
                        player.id += index as u32;
                        player.name = format!("Player {index}");
                        player
                    })
                    .collect();
                let mut app = App::default();
                app.apply_snapshot(connected_media_state(players));
                let theme = Theme::new();
                let mut rows = Rows::new(width, theme);
                rows.compact = compact;
                let inset = rows.panel_inset();
                rows.expanded_device(&app, Instant::now());
                let rule = "─".repeat(width - inset * 2);
                let separators: Vec<_> = rows
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, row)| row_text(row).trim_matches(['│', ' ']) == rule)
                    .map(|(index, row)| {
                        assert!(row.targets.is_empty());
                        assert!(index + 1 < rows.rows.len(), "no trailing separator");
                        index
                    })
                    .collect();
                assert_eq!(separators.len(), count.saturating_sub(1));
                let height = rows.rows.len().max(1) as u16;
                let mut terminal = Terminal::new(TestBackend::new(width as u16, height)).unwrap();
                let mut view = View::with_motion(false, false);
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        view.draw_rows(
                            frame,
                            area,
                            std::mem::take(&mut rows.rows),
                            &mut Scroll::default(),
                            None,
                        );
                    })
                    .unwrap();
                let buffer = terminal.backend().buffer();
                for y in separators {
                    for x in inset..width - inset {
                        let cell = &buffer[(x as u16, y as u16)];
                        assert_eq!(cell.symbol(), "─");
                        assert_eq!(Some(cell.fg), theme.border.fg);
                        assert!(view.hit_at(x as u16, y as u16).is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn source_visibility_tracks_confirmed_and_displayed_send_without_stale_targets() {
        fn check(app: &App, visible: bool) {
            let fields = app.fields();
            assert_eq!(fields.contains(&Field::Capture), visible);
            let send = fields
                .iter()
                .position(|field| *field == Field::PeerSend)
                .unwrap();
            assert_eq!(
                fields[send + 1],
                if visible {
                    Field::Capture
                } else {
                    Field::PeerReceive
                }
            );
            for (width, compact) in [(18, true), (72, false)] {
                let mut rows = Rows::new(width, Theme::new());
                rows.compact = compact;
                rows.peer_audio(app);
                let source = rows.rows.iter().position(|row| {
                    row.targets
                        .iter()
                        .any(|target| target.hit == Hit::Field(Field::Capture))
                });
                assert_eq!(source.is_some(), visible);
                if let Some(source) = source {
                    let send = rows
                        .rows
                        .iter()
                        .position(|row| {
                            row.targets
                                .iter()
                                .any(|target| target.hit == Hit::Field(Field::PeerSend))
                        })
                        .unwrap();
                    let receive = rows
                        .rows
                        .iter()
                        .position(|row| {
                            row.targets
                                .iter()
                                .any(|target| target.hit == Hit::Field(Field::PeerReceive))
                        })
                        .unwrap();
                    assert!(send < source && source < receive);
                }
            }
        }

        for direction in [
            Direction::Send,
            Direction::Duplex,
            Direction::Receive,
            Direction::Paused,
        ] {
            let mut snapshot = connected_media_state(Vec::new());
            snapshot.direction = direction;
            let mut app = App::default();
            app.apply_snapshot(snapshot.clone());
            app.activate(Field::PeerAudio);
            check(&app, direction.capture());

            // Neither an unacknowledged stop nor an unacknowledged start exposes Source.
            app.activate(Field::PeerSend);
            check(&app, false);
            app.activate(Field::Capture);
            assert!(app.overlay.is_none());
            let action = app.take_actions().pop().unwrap();
            app.show_action_error(action, "Request did not apply".into());
            check(&app, direction.capture());

            app.activate(Field::PeerSend);
            check(&app, false);
            snapshot.direction = app.peer_audio_toggle_direction();
            let confirmed_capture = snapshot.direction.capture();
            app.apply_snapshot(snapshot);
            check(&app, confirmed_capture);
        }
    }

    #[test]
    fn playback_boost_is_visible_and_actionable_for_the_saved_peer() {
        let mut snapshot = connected_media_state(Vec::new());
        snapshot.direction = Direction::Receive;
        snapshot
            .known_peers
            .push(snapshot.live.as_ref().unwrap().peer.clone().unwrap());
        let field = Field::PeerPlaybackGain;
        let service = ServiceStatus::default();

        for (width, height, use_pointer) in [(16, 10, true), (23, 10, true), (72, 16, false)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::default();
            let mut view = View::with_motion(false, false);
            app.apply_snapshot(snapshot.clone());
            app.activate(Field::PeerAudio);
            assert_eq!(app.focus, Field::PeerSend);
            for _ in 0..app.fields().len() {
                if app.focus == field {
                    break;
                }
                app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            }
            assert_eq!(app.focus, field);

            terminal
                .draw(|frame| view.draw(frame, &mut app, &service))
                .unwrap();
            let gain = view
                .hits
                .iter()
                .find(|(_, hit)| *hit == Hit::Field(field))
                .unwrap()
                .0;
            let point = (gain.right() - 1, gain.y);
            assert!(view.hit_at(point.0, point.1) == Some(Hit::Field(field)));
            let label = if width == 16 {
                "Boost"
            } else {
                "Playback boost"
            };
            assert!(buffer_contains(terminal.backend().buffer(), label));
            assert!(buffer_contains(terminal.backend().buffer(), "100%"));
            assert!(buffer_contains(terminal.backend().buffer(), "Enter Change"));

            if use_pointer {
                assert!(app.hover_field(Field::PeerSend));
                assert!(view.set_pointer(Some(point)));
                terminal
                    .draw(|frame| view.draw(frame, &mut app, &service))
                    .unwrap();
                assert_eq!(
                    terminal.backend().buffer().cell(point).unwrap().bg,
                    Color::Rgb(255, 255, 255)
                );
                assert!(view.hovered_hit() == Some(Hit::Field(field)));
                app.activate(field);
                view.set_pointer(None);
            } else {
                app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            }
            app.key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
            terminal
                .draw(|frame| view.draw(frame, &mut app, &service))
                .unwrap();
            let Some(Overlay::Picker(picker)) = &app.overlay else {
                panic!("expected a playback boost picker");
            };
            let choice = picker.index;
            let choice_hit = Hit::Choice(choice);
            let target = view
                .hits
                .iter()
                .find(|(_, hit)| *hit == choice_hit)
                .unwrap()
                .0;
            assert!(buffer_contains(terminal.backend().buffer(), "200%"));
            assert!(view.hit_at(target.x, target.y) == Some(choice_hit));
            if use_pointer {
                app.choose(choice);
            } else {
                app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            }
            let actions = app.take_actions();
            assert!(matches!(&actions[..], [action] if matches!(
                &action.command,
                DaemonCommand::SetPeerPlaybackGain { peer_id, percent: 200 } if peer_id == "phone"
            )));

            let mut send_only = snapshot.clone();
            send_only.direction = Direction::Send;
            app.apply_snapshot(send_only.clone());
            terminal
                .draw(|frame| view.draw(frame, &mut app, &service))
                .unwrap();
            assert!(view.hits.iter().any(|(_, hit)| *hit == Hit::Field(field)));

            send_only.known_peers.clear();
            app.apply_snapshot(send_only);
            terminal
                .draw(|frame| view.draw(frame, &mut app, &service))
                .unwrap();
            assert!(!view.hits.iter().any(|(_, hit)| *hit == Hit::Field(field)));
        }
    }

    #[test]
    fn known_duration_has_a_read_only_track_until_position_is_available() {
        let mut player = media_fixture();
        player.position_ms = None;
        player.seek_token = Some(3);
        let mut rows = Rows::new(25, Theme::new());
        rows.media_player(&player, None, None);
        assert_eq!(row_text(&rows.rows[1]), "┈".repeat(25));
        assert!(row_text(&rows.rows[2]).starts_with('—'));
        assert!(row_text(&rows.rows[2]).ends_with("0:24"));
        assert_eq!(rows.rows[1].next_update, None);
        assert!(rows.rows[1].targets.is_empty());

        player.position_ms = Some(0);
        let mut rows = Rows::new(25, Theme::new());
        rows.media_player(&player, player.position_ms, None);
        assert_eq!(row_text(&rows.rows[1]), "▒".repeat(25));
        assert!(row_text(&rows.rows[2]).starts_with("0:00"));
        assert!(rows.rows[1].targets[0].hit == Hit::Field(Field::Seek(17)));
    }

    #[test]
    fn only_visible_advancing_progress_rows_schedule_appearance_updates() {
        let service = ServiceStatus::default();
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let mut player = media_fixture();
        player.playback = MediaPlayback::Playing;
        player.seek_token = Some(3);
        player.position_ms = Some(0);
        let mut app = App::new();
        app.apply_snapshot_at(connected_media_state(vec![player.clone()]), now);
        let mut terminal = Terminal::new(TestBackend::new(92, 26)).unwrap();
        let mut view = View::with_motion(false, false);
        terminal
            .draw(|frame| view.draw_at(frame, &mut app, &service, now))
            .unwrap();
        let first = view.next_animation_frame().unwrap();
        assert_eq!(first, at(50));
        let band = view
            .hits
            .iter()
            .find(|(_, hit)| *hit == Hit::Field(Field::Seek(17)))
            .unwrap()
            .0;
        let start = (band.x, band.y);
        assert_eq!(
            terminal.backend().buffer().cell(start).unwrap().symbol(),
            "▒"
        );
        terminal
            .draw(|frame| view.draw_at(frame, &mut app, &service, first))
            .unwrap();
        assert_eq!(
            terminal.backend().buffer().cell(start).unwrap().symbol(),
            "▏"
        );
        assert_eq!(view.next_animation_frame(), Some(at(100)));

        let mut narrow = Terminal::new(TestBackend::new(27, 8)).unwrap();
        narrow
            .draw(|frame| view.draw_at(frame, &mut app, &service, at(158)))
            .unwrap();
        assert!(view.next_animation_frame().is_none());

        app.activate(Field::Connections);
        terminal
            .draw(|frame| view.draw_at(frame, &mut app, &service, at(200)))
            .unwrap();
        assert!(view.next_animation_frame().is_none());

        app.activate(Field::Home);
        player.playback = MediaPlayback::Paused;
        app.apply_snapshot_at(connected_media_state(vec![player.clone()]), at(210));
        terminal
            .draw(|frame| view.draw_at(frame, &mut app, &service, at(500)))
            .unwrap();
        assert!(view.next_animation_frame().is_none());
        assert_eq!(
            terminal.backend().buffer().cell(start).unwrap().symbol(),
            "▋"
        );

        player.playback = MediaPlayback::Playing;
        app.apply_snapshot_at(connected_media_state(vec![player]), at(600));
        terminal
            .draw(|frame| view.draw_at(frame, &mut app, &service, at(3_372)))
            .unwrap();
        assert_eq!(view.next_animation_frame(), Some(at(3_390)));
        terminal
            .draw(|frame| view.draw_at(frame, &mut app, &service, at(3_390)))
            .unwrap();
        assert!(view.next_animation_frame().is_none());
    }

    #[test]
    fn media_controls_stay_below_timeline_and_only_show_supported_actions() {
        let mut player = media_fixture();
        for width in [10, 23, 50] {
            let mut rows = Rows::new(width, Theme::new());
            rows.media_player(&player, player.position_ms, None);
            let controls = rows
                .rows
                .iter()
                .position(|row| !row.targets.is_empty())
                .unwrap();
            let timeline = rows
                .rows
                .iter()
                .position(|row| row_text(row).contains('┈'))
                .unwrap();
            assert!(timeline > 0 && controls > timeline + 1);
            assert!(rows.rows[timeline].targets.is_empty());
            assert_eq!(
                row_text(&rows.rows[timeline]),
                format!(
                    "{}{}{}",
                    "─".repeat(width / 2),
                    if width % 2 == 0 { "" } else { "╴" },
                    "┈".repeat(width / 2),
                )
            );
            let mut actions = Vec::new();
            for target in rows.rows[controls..].iter().flat_map(|row| &row.targets) {
                if !actions.contains(&target.hit) {
                    actions.push(target.hit);
                }
            }
            assert_eq!(actions.len(), 4);
            for (hit, action) in actions.into_iter().zip([
                MediaAction::Previous,
                MediaAction::SeekBackward,
                MediaAction::Play,
                MediaAction::Next,
            ]) {
                assert!(hit == Hit::Field(Field::Media(17, action)));
            }
            if width >= 23 {
                let labels = row_text(&rows.rows[0]);
                assert!(labels.starts_with("Remote") && labels.rfind("Remote").unwrap() > 0);
                assert_eq!(labels.width(), width);
                let times = row_text(&rows.rows[timeline + 1]);
                assert!(times.starts_with("0:12") && times.ends_with("0:24"));
                let play = rows.rows[controls]
                    .targets
                    .iter()
                    .find(|target| target.hit == Hit::Field(Field::Media(17, MediaAction::Play)))
                    .unwrap();
                assert!(play.width >= 3);
                assert!((2 * play.start + play.width).abs_diff(width as u16) <= 1);
            }
        }

        player.can_rewind = true;
        player.can_fast_forward = true;
        player.can_seek_forward = true;
        let expected = [
            MediaAction::Previous,
            MediaAction::Rewind,
            MediaAction::SeekBackward,
            MediaAction::Play,
            MediaAction::SeekForward,
            MediaAction::FastForward,
            MediaAction::Next,
        ];
        for width in [13, 23, 80] {
            let mut rows = Rows::new(width, Theme::new());
            rows.media_player(&player, player.position_ms, None);
            let targets: Vec<_> = rows.rows.iter().flat_map(|row| &row.targets).collect();
            for action in expected {
                assert!(targets
                    .iter()
                    .any(|target| target.hit == Hit::Field(Field::Media(17, action))));
            }
            for row in &rows.rows {
                assert!(row.line.width() <= width);
                assert!(row
                    .targets
                    .windows(2)
                    .all(|pair| pair[0].start + pair[0].width < pair[1].start));
            }
        }
    }

    #[test]
    fn compact_media_controls_fit_one_line_before_wrapping_visible_actions() {
        let mut player = media_fixture();
        player.can_seek_backward = false;
        player.can_seek_forward = true;
        player.can_fast_forward = true;
        let mut asymmetric = Rows::new(19, Theme::new());
        asymmetric.media_controls(&player);
        assert_eq!(asymmetric.rows.len(), 1);
        assert_eq!(asymmetric.rows[0].targets.len(), 5);
        assert!(asymmetric.rows[0]
            .targets
            .iter()
            .all(|target| target.width >= 3));

        player.can_seek_backward = true;
        player.can_rewind = true;
        let minimum_width = media_actions(&player)
            .map(|(label, _)| label.width().max(3) + 1)
            .sum::<usize>()
            - 1;
        let mut single_line = Rows::new(minimum_width, Theme::new());
        single_line.media_controls(&player);
        assert_eq!(single_line.rows.len(), 1);
        assert_eq!(single_line.rows[0].targets.len(), 7);

        let mut wrapped = Rows::new(minimum_width - 1, Theme::new());
        wrapped.media_controls(&player);
        assert!(wrapped.rows.len() > 1);
        let ordered_hits: Vec<_> = wrapped.rows.iter().flat_map(|row| &row.targets).collect();
        assert_eq!(ordered_hits.len(), 7);
        for (target, (_, action)) in ordered_hits.into_iter().zip(media_actions(&player)) {
            assert!(target.hit == Hit::Field(Field::Media(player.id, action)));
            assert!(target.width >= 3);
        }
        assert_eq!(
            wrapped
                .rows
                .iter()
                .filter(|row| row_text(row).contains('▶'))
                .count(),
            1
        );
    }

    #[test]
    fn seek_progress_draws_full_blocks_and_only_targets_the_visible_track() {
        let mut rows = Rows::new(50, Theme::new());
        rows.media_progress(Some(17), Some(12_000), 24_000, None);
        let row = &rows.rows[0];
        assert_eq!(
            row_text(row),
            format!("{}{}", "█".repeat(25), "▒".repeat(25))
        );
        assert_eq!(row.line.spans[0].style.fg, rows.theme.button.fg);
        assert_eq!(row.line.spans[2].style.fg, rows.theme.border.fg);
        let target = &row.targets[0];
        assert!(target.hit == Hit::Field(Field::Seek(17)));
        assert_eq!((target.start, target.width), (0, 50));
        assert_eq!(rows.rows.len(), 2);
        assert!(rows.rows[1].targets.is_empty());
        assert_eq!(
            row_text(&rows.rows[1]),
            format!("0:12{}0:24", " ".repeat(42))
        );
        let mut view = View::new();
        view.hits
            .push((Rect::new(10, 5, target.width, 1), target.hit));
        assert_eq!(view.seek_offset(17, 9), Some((0, 49)));
        assert_eq!(view.seek_offset(17, 60), Some((49, 49)));
        assert!(view.hit_at(60, 5).is_none());

        let mut narrow = Rows::new(13, Theme::new().without_colors());
        narrow.compact = true;
        narrow.media_progress(Some(17), Some(0), 24_000, None);
        assert_eq!(row_text(&narrow.rows[0]), "▒".repeat(13));
        assert_eq!(row_text(&narrow.rows[1]), "0:00     0:24");
        assert!(narrow.rows[1].targets.is_empty());
        narrow.rows.clear();
        narrow.media_progress(Some(17), Some(24_000), 24_000, None);
        assert_eq!(row_text(&narrow.rows[0]), "█".repeat(13));
        for (position, blocks, partial) in [(6_000, 3, "▎"), (12_000, 6, "▌"), (18_000, 9, "▊")]
        {
            narrow.rows.clear();
            narrow.media_progress(Some(17), Some(position), 24_000, None);
            assert_eq!(
                row_text(&narrow.rows[0]),
                format!("{}{partial}{}", "█".repeat(blocks), "▒".repeat(12 - blocks))
            );
            assert_eq!(narrow.rows[0].targets[0].width, 13);
        }

        for (position, glyph) in [(500, '▏'), (1_500, '▍'), (2_500, '▋'), (3_500, '▉')] {
            let mut rows = Rows::new(2, Theme::new());
            rows.media_progress(Some(17), Some(position), 8_000, None);
            assert_eq!(row_text(&rows.rows[0]), format!("{glyph}▒"));
            assert_eq!(rows.rows[0].targets[0].width, 2);
        }
    }

    #[test]
    fn long_track_shows_the_first_fraction_as_soon_as_playback_advances() {
        const DURATION: u64 = 34 * 60 * 1_000;
        let start = Instant::now();
        let mut player = media_fixture();
        player.playback = MediaPlayback::Playing;
        player.position_ms = Some(0);
        player.duration_ms = Some(DURATION);
        let mut app = App::new();
        app.apply_snapshot_at(connected_media_state(vec![player.clone()]), start);

        for width in [12, 50] {
            for (seek, empty, partial, full) in
                [(Some(player.id), "▒", "▏", "█"), (None, "┈", "╴", "─")]
            {
                let render = |position: Option<u64>, advance| {
                    let mut rows = Rows::new(width, Theme::new());
                    rows.media_progress(seek, position, DURATION, advance);
                    rows.rows.remove(0)
                };
                let (position, advance) = app.media_position_at(&player, start);
                let zero = render(position, advance);
                assert_eq!(row_text(&zero), empty.repeat(width));
                let first = start + PROGRESS_FRAME_MIN;
                assert_eq!(zero.next_update, Some(first));

                let (position, advance) = app.media_position_at(&player, first);
                let early = render(position, advance);
                assert_eq!(
                    row_text(&early),
                    format!("{partial}{}", empty.repeat(width - 1))
                );
                assert!(early.next_update.unwrap() > first + PROGRESS_FRAME_MIN);
                assert_eq!(early.targets.len(), usize::from(seek.is_some()));
                let paused = render(position, None);
                assert_eq!(row_text(&paused), row_text(&early));
                assert!(paused.next_update.is_none());
                assert_eq!(row_text(&render(None, None)), empty.repeat(width));
                assert_eq!(row_text(&render(Some(DURATION), None)), full.repeat(width));
            }
        }
    }

    #[test]
    fn rendered_media_timeline_and_pause_have_separate_hits_and_follow_keyboard_focus() {
        let mut player = media_fixture();
        player.playback = MediaPlayback::Playing;
        player.can_pause = true;
        player.can_rewind = true;
        player.can_seek_forward = true;
        player.can_fast_forward = true;
        player.seek_token = Some(3);
        let snapshot = connected_media_state(vec![player]);

        let seek = Field::Seek(17);
        let previous = Field::Media(17, MediaAction::Previous);
        let pause = Field::Media(17, MediaAction::Pause);
        for (width, height) in [(76, 26), (27, 13)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::new();
            let mut view = View::with_motion(true, false);
            app.apply_snapshot(snapshot.clone());
            app.focus(seek);
            terminal
                .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
                .unwrap();
            let band = view
                .hits
                .iter()
                .find(|(_, hit)| *hit == Hit::Field(seek))
                .unwrap()
                .0;
            let first = view.seek_offset(17, band.x).unwrap();
            let last = view.seek_offset(17, band.right() - 1).unwrap();
            assert_eq!(first, (0, band.width - 1));
            assert_eq!(last, (band.width - 1, band.width - 1));
            assert!(view.hit_at(band.x, band.y) == Some(Hit::Field(seek)));
            let buffer = terminal.backend().buffer();
            let elapsed = buffer.cell((band.x, band.y)).unwrap();
            let remaining = buffer.cell((band.right() - 1, band.y)).unwrap();
            assert_eq!(elapsed.symbol(), "█");
            assert_eq!(remaining.symbol(), "▒");
            assert_eq!(Some(elapsed.fg), view.theme.selected_action.bg);
            assert_eq!(Some(remaining.fg), view.theme.dim.fg);
            assert!(view.hit_at(band.x, band.y + 1).is_none());

            app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            assert!(app.focus == previous);
            app.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
            assert!(app.focus == seek);
            for _ in 0..4 {
                app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            }
            assert!(app.focus == pause);
            terminal
                .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
                .unwrap();
            let button = view
                .hits
                .iter()
                .find(|(_, hit)| *hit == Hit::Field(pause))
                .unwrap()
                .0;
            assert!(button.width >= 3);
            assert!(view.hit_at(button.right() - 1, button.y) == Some(Hit::Field(pause)));
            assert!(view
                .hits
                .iter()
                .filter(|(_, hit)| *hit == Hit::Field(seek))
                .all(|(track, _)| track.y + 1 < button.y));
            assert!(buffer_contains(terminal.backend().buffer(), "Ⅱ"));
            app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            let actions = app.take_actions();
            assert_eq!(actions.len(), 1);
            assert_eq!(
                actions[0].command,
                DaemonCommand::MediaAction {
                    session_id: "media-layout".into(),
                    player_id: 17,
                    action: MediaAction::PlayPause,
                },
            );
            terminal
                .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let footer: String = (0..width).map(|x| buffer[(x, height - 1)].symbol()).collect();
            assert!(footer.contains("Sending player command…"));
            assert!(view.hit_at(button.right() - 1, button.y) == Some(Hit::Field(pause)));
        }
    }

    #[test]
    fn retained_picker_keeps_stale_status_visible_until_refresh() {
        for (width, height) in [(64, 16), (27, 6)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::default();
            let snapshot = DaemonSnapshot::default();
            app.apply_snapshot(snapshot.clone());
            app.activate(Field::Settings);
            app.activate(Field::Output);
            assert!(matches!(app.overlay, Some(Overlay::Picker(_))));
            app.daemon_status_unavailable(None);
            let mut view = View::with_motion(false, false);
            terminal
                .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
                .unwrap();
            assert!(buffer_contains(
                terminal.backend().buffer(),
                "Last known status"
            ));
            assert!(view
                .hits
                .iter()
                .any(|(_, hit)| matches!(hit, Hit::Choice(_))));
            app.apply_status(snapshot, Instant::now());
            terminal
                .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
                .unwrap();
            assert!(!buffer_contains(
                terminal.backend().buffer(),
                "Last known status"
            ));
            assert!(matches!(app.overlay, Some(Overlay::Picker(_))));
        }
    }

    #[test]
    fn help_is_clickable_and_returns_to_an_open_picker() {
        let mut terminal = Terminal::new(TestBackend::new(64, 16)).unwrap();
        let mut app = App::default();
        let mut view = View::new();
        terminal
            .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
            .unwrap();
        let (area, _) = view.hits.iter().find(|(_, hit)| *hit == Hit::Help).unwrap();
        assert!(matches!(view.hit_at(area.x, area.y), Some(Hit::Help)));
        app.help();
        assert!(matches!(app.overlay, Some(Overlay::Help)));
        app.close_overlay();

        app.activate(Field::Settings);
        app.activate(Field::Output);
        app.key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        assert!(matches!(app.overlay, Some(Overlay::Help)));
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.overlay, Some(Overlay::Picker(_))));
    }

    #[test]
    fn navigation_fades_the_content_without_changing_chrome_or_hitboxes() {
        let mut terminal = Terminal::new(TestBackend::new(27, 13)).unwrap();
        let mut app = App::default();
        let mut view = View::with_motion(true, false);
        let service = ServiceStatus::default();
        let now = Instant::now();
        let mut snapshot = DaemonSnapshot::default();
        snapshot.known_peers.push(Peer {
            id: "saved".into(),
            name: "Saved phone".into(),
            kind: DeviceKind::Android,
        });
        app.apply_snapshot(snapshot.clone());
        terminal
            .draw(|frame| view.draw_at(frame, &mut app, &service, now))
            .unwrap();
        assert!(view.next_animation_frame().is_none());

        let next = now + Duration::from_millis(1);
        app.activate(Field::Connections);
        app.focus(Field::Forget(0));
        let mut previous = 0;
        let mut targets = None;
        for elapsed in [0, 32, 64, 96, 128, 160] {
            let now = next + Duration::from_millis(elapsed);
            terminal
                .draw(|frame| view.draw_at(frame, &mut app, &service, now))
                .unwrap();
            let hits = targets.get_or_insert_with(|| view.hits.clone());
            assert!(view.hits == *hits);
            let body = hits
                .iter()
                .find(|(_, hit)| *hit == Hit::Field(Field::Forget(0)))
                .unwrap()
                .0;
            let header = hits
                .iter()
                .find(|(_, hit)| *hit == Hit::Field(Field::Home))
                .unwrap()
                .0;
            let buffer = terminal.backend().buffer();
            assert_eq!(
                buffer[(header.x, header.y)].bg,
                view.theme.button.bg.unwrap()
            );
            assert!(view.hit_at(body.x, body.y) == Some(Hit::Field(Field::Forget(0))));
            let Color::Rgb(gray, _, _) = buffer[(body.x, body.y)].bg else {
                panic!("expected a monochrome button")
            };
            assert!(gray > previous);
            previous = gray;
            assert_eq!(view.next_animation_frame().is_some(), elapsed < 160);
        }
        assert_eq!(previous, 255);

        snapshot.known_peers[0].name = "New name".into();
        app.apply_snapshot(snapshot);
        terminal
            .draw(|frame| view.draw_at(frame, &mut app, &service, next + TRANSITION_DURATION))
            .unwrap();
        assert!(view.next_animation_frame().is_none());
        assert!(buffer_contains(terminal.backend().buffer(), "New name"));
    }

    #[test]
    fn reduced_motion_draws_the_final_route_without_scheduling_frames() {
        let mut terminal = Terminal::new(TestBackend::new(64, 16)).unwrap();
        let mut app = App::default();
        let mut view = View::with_motion(false, true);
        let service = ServiceStatus::default();
        terminal
            .draw(|frame| view.draw(frame, &mut app, &service))
            .unwrap();
        app.help();
        terminal
            .draw(|frame| view.draw(frame, &mut app, &service))
            .unwrap();
        assert!(view.next_animation_frame().is_none());
        assert!(buffer_contains(terminal.backend().buffer(), "Help"));
        assert_eq!(view.refresh_icon(true), "…");
    }

    #[test]
    fn colorless_navigation_reveals_text_in_stages_without_hiding_or_moving_it() {
        let mut terminal = Terminal::new(TestBackend::new(64, 16)).unwrap();
        let mut app = App::default();
        let mut view = View::with_motion(true, true);
        let service = ServiceStatus::default();
        let now = Instant::now();
        terminal
            .draw(|frame| view.draw_at(frame, &mut app, &service, now))
            .unwrap();
        app.activate(Field::About);
        app.focus(Field::OpenGitHub);
        let start = now + Duration::from_millis(1);
        let mut original = None;
        let mut counts = Vec::new();
        for elapsed in [0, 32, 64, 96, 128, 160] {
            terminal
                .draw(|frame| {
                    view.draw_at(
                        frame,
                        &mut app,
                        &service,
                        start + Duration::from_millis(elapsed),
                    );
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let cells = buffer.content();
            let link = view
                .hits
                .iter()
                .find(|(_, hit)| *hit == Hit::Field(Field::OpenGitHub))
                .unwrap()
                .0;
            let focused = buffer[(link.x, link.y)].modifier;
            assert!(focused.contains(Modifier::REVERSED));
            if elapsed == 0 {
                assert!(focused.contains(Modifier::DIM));
            }
            assert!(cells
                .iter()
                .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset));
            let text = cells.iter().map(|cell| cell.symbol()).collect::<String>();
            assert_eq!(text.as_str(), original.get_or_insert(text.clone()).as_str());
            assert!(buffer_contains(buffer, "Version 0.1.0"));
            assert!(cells
                .iter()
                .all(|cell| !cell.modifier.contains(Modifier::BOLD | Modifier::DIM)));
            let dimmed = cells
                .iter()
                .filter(|cell| cell.symbol() != " " && cell.modifier.contains(Modifier::DIM))
                .count();
            counts.push(dimmed);
            assert!(
                (0..buffer.area.width).all(|x| !buffer[(x, 0)].modifier.contains(Modifier::DIM))
            );
            assert!(
                (0..buffer.area.width).all(|x| !buffer[(x, 15)].modifier.contains(Modifier::DIM))
            );
        }
        assert!(counts.windows(2).all(|pair| pair[0] >= pair[1]));
        counts.dedup();
        assert!(counts.len() >= 3);
        assert_eq!(counts.last(), Some(&0));
    }

    #[test]
    fn compact_settings_advertises_horizontal_navigation() {
        let mut terminal = Terminal::new(TestBackend::new(27, 13)).unwrap();
        let mut app = App::new();
        app.activate(Field::Settings);
        let mut view = View::with_motion(false, false);
        terminal
            .draw(|frame| view.draw(frame, &mut app, &ServiceStatus::default()))
            .unwrap();
        assert!(buffer_contains(terminal.backend().buffer(), "←/→ Move"));
    }

    #[test]
    fn pointer_and_keyboard_share_the_white_highlight_without_activation() {
        let mut terminal = Terminal::new(TestBackend::new(72, 18)).unwrap();
        let mut app = App::default();
        let mut view = View::with_motion(false, false);
        let service = ServiceStatus {
            state: ServiceState::Stopped,
            enabled: Some(false),
            ..ServiceStatus::default()
        };
        for (page, hit) in [
            (Page::Home, Hit::Field(Field::Settings)),
            (Page::Home, Hit::Help),
            (Page::Settings, Hit::Field(Field::RunService)),
            (Page::Settings, Hit::Field(Field::EnableService)),
        ] {
            if app.page != page {
                app.activate(Field::Settings);
            }
            view.set_pointer(None);
            terminal
                .draw(|frame| view.draw(frame, &mut app, &service))
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer.cell((0, 0)).unwrap().bg, Color::Rgb(0, 0, 0));
            assert_eq!(
                buffer_contains(buffer, "Daemon: Stopped"),
                page == Page::Settings
            );
            let rect = view
                .hits
                .iter()
                .find(|(_, candidate)| *candidate == hit)
                .unwrap()
                .0;
            let point = (rect.x, rect.y);
            if hit != Hit::Help {
                assert_eq!(buffer.cell(point).unwrap().bg, Color::Rgb(61, 61, 61));
            }
            assert!(view.set_pointer(Some(point)));
            terminal
                .draw(|frame| view.draw(frame, &mut app, &service))
                .unwrap();
            let cell = terminal.backend().buffer().cell(point).unwrap();
            assert_eq!(cell.bg, Color::Rgb(255, 255, 255));
            assert_eq!(cell.fg, Color::Rgb(24, 24, 24));
            assert!(app.page == page);
            assert!(app.overlay.is_none());
        }
        view.set_pointer(None);
        app.hover_field(Field::RunService);
        terminal
            .draw(|frame| view.draw(frame, &mut app, &service))
            .unwrap();
        let rect = view
            .hits
            .iter()
            .find(|(_, hit)| *hit == Hit::Field(Field::RunService))
            .unwrap()
            .0;
        let cell = terminal.backend().buffer().cell((rect.x, rect.y)).unwrap();
        assert_eq!(cell.bg, Color::Rgb(255, 255, 255));
        assert_eq!(cell.fg, Color::Rgb(24, 24, 24));
        app.help();
        terminal
            .draw(|frame| view.draw(frame, &mut app, &service))
            .unwrap();
        assert!(!view
            .hits
            .iter()
            .any(|(_, hit)| matches!(hit, Hit::Field(Field::RunService | Field::EnableService))));
        assert!(!buffer_contains(
            terminal.backend().buffer(),
            "Daemon: Stopped"
        ));
    }

    fn buffer_contains(buffer: &ratatui::buffer::Buffer, text: &str) -> bool {
        (0..buffer.area.height).any(|y| {
            (0..buffer.area.width)
                .filter_map(|x| buffer.cell((x, y)))
                .map(|cell| cell.symbol())
                .collect::<String>()
                .contains(text)
        })
    }
}
