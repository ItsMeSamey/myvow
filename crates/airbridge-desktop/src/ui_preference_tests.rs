use super::*;
use ratatui::{backend::TestBackend, Terminal};

#[test]
fn playback_priority_keeps_its_two_endpoints_on_one_row() {
    for (width, left, right) in [
        (54, "Lower latency", "Fewer dropouts"),
        (28, "Lower latency", "Fewer dropouts"),
        (27, "Latency", "Dropouts"),
        (16, "Latency", "Dropouts"),
        (15, "Lag", "Gaps"),
        (8, "Lag", "Gaps"),
        (7, "‹", "›"),
        (2, "‹", "›"),
    ] {
        let mut rows = Rows::new(width, Theme::new());
        rows.playback_priority_slider(50, Field::PlaybackPriority);
        let bar = rows
            .rows
            .iter()
            .position(|row| !row.targets.is_empty())
            .unwrap();
        let [captions] = &rows.rows[bar + 1..] else {
            panic!("both ends should share the row below the slider at {width} cells");
        };
        let text = captions.line.to_string();
        assert_eq!(text.width(), width);
        assert!(text.starts_with(left) && text.ends_with(right), "{text}");
        assert!(captions.targets.is_empty());
    }
}

#[test]
fn preference_hitboxes_cover_only_the_visible_bar_and_clamp_endpoints() {
    let hit = Hit::Field(Field::PlaybackPriority);
    for width in [1, 2, 8, 27, 76] {
        let mut rows = Rows::new(width, Theme::new());
        rows.playback_priority_slider(7, Field::PlaybackPriority);
        let bar_index = rows
            .rows
            .iter()
            .position(|row| row.line.spans.iter().any(|span| span.content.contains('█')))
            .unwrap();
        for (index, row) in rows.rows.iter().enumerate() {
            assert!(row.line.width() <= width);
            if index != bar_index {
                assert!(row.targets.is_empty());
            }
        }
        let mut terminal = Terminal::new(TestBackend::new(
            width as u16 + 4,
            rows.rows.len() as u16 + 2,
        ))
        .unwrap();
        let mut view = View::with_motion(false, false);
        let mut scroll = Scroll::default();
        terminal
            .draw(|frame| {
                let bounds = Rect::new(2, 1, width as u16, rows.rows.len() as u16);
                let content = std::mem::take(&mut rows.rows);
                view.draw_rows(frame, bounds, content, &mut scroll, None);
            })
            .unwrap();
        if width == 1 {
            assert!(view.hits.is_empty());
            assert!(view.preference_offset(2).is_none());
        } else {
            let [(rect, actual)] = view.hits.as_slice() else {
                panic!("exactly one adjustable bar");
            };
            assert!(*actual == hit);
            assert_eq!(*rect, Rect::new(2, bar_index as u16 + 1, width as u16, 1));
            assert!(view.hit_at(1, rect.y).is_none());
            assert!(view.hit_at(rect.right(), rect.y).is_none());
            for x in rect.x..rect.right() {
                assert!(view.hit_at(x, rect.y) == Some(hit));
            }
            assert_eq!(view.preference_offset(0), Some((0, width as u16 - 1)));
            assert_eq!(
                view.preference_offset(u16::MAX),
                Some((width as u16 - 1, width as u16 - 1))
            );
        }
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(2, bar_index as u16 + 1)].symbol(), "█");
    }
}

#[test]
fn backwards_focus_keeps_the_slider_label_and_bar_together() {
    for (width, capacity) in [(27, 5), (76, 3), (8, 2), (2, 1)] {
        let mut rows = Rows::new(width, Theme::new());
        for _ in 0..8 {
            rows.note("Earlier setting", Theme::new().base);
        }
        let field = Field::PlaybackPriority;
        let hit = Hit::Field(field);
        rows.playback_priority_slider(100, field);
        for _ in 0..8 {
            rows.note("Later setting", Theme::new().base);
        }
        let first = rows
            .rows
            .iter()
            .position(|row| row.focus_group == Some(hit))
            .unwrap();
        let action = rows
            .rows
            .iter()
            .position(|row| row.targets.iter().any(|target| target.hit == hit))
            .unwrap();
        let mut scroll = Scroll {
            offset: action + 5,
            follow: true,
        };
        fit(&mut scroll, &rows.rows, capacity, Some(hit));
        assert!(scroll.offset <= action && action < scroll.offset + capacity);
        if action - first < capacity {
            assert_eq!(scroll.offset, first);
        }
        let mut terminal = Terminal::new(TestBackend::new(width as u16, capacity as u16)).unwrap();
        let mut view = View::with_motion(false, false);
        terminal
            .draw(|frame| {
                let content = std::mem::take(&mut rows.rows);
                view.draw_rows(frame, frame.area(), content, &mut scroll, Some(hit));
            })
            .unwrap();
        assert!(view.hits.iter().any(|(_, target)| *target == hit));
        let bar_y = (action - scroll.offset) as u16;
        assert_eq!(terminal.backend().buffer()[(0, bar_y)].symbol(), "█");
    }
}
