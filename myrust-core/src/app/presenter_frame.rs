//! Frame-to-frame presentation state shared by the native GPU presenters.

use crate::ui::{diff, Damage, DisplayList, RenderSize, RenderStats};

/// Tracks the last presented display list and the damage for the next one.
pub(crate) struct PresenterFrameState {
    size: RenderSize,
    display: Option<DisplayList>,
    stats: RenderStats,
}

impl PresenterFrameState {
    pub(crate) fn new(size: RenderSize) -> Self {
        Self {
            size,
            display: None,
            stats: RenderStats::default(),
        }
    }

    pub(crate) fn size(&self) -> RenderSize {
        self.size
    }

    pub(crate) fn stats(&self) -> &RenderStats {
        &self.stats
    }

    /// Records a surface resize and makes the next frame draw completely.
    pub(crate) fn resize(&mut self, size: RenderSize) -> bool {
        if size == self.size {
            return false;
        }
        self.size = size;
        self.display = None;
        true
    }

    /// Returns what changed since the last committed frame.
    pub(crate) fn damage(&self, display: &DisplayList, size: RenderSize) -> Damage {
        if size != self.size {
            return Damage::full();
        }
        self.display
            .as_ref()
            .map_or_else(Damage::full, |previous| diff(previous, display, size))
    }

    /// Commits the display list that the renderer has just presented.
    pub(crate) fn commit(&mut self, display: &DisplayList, stats: RenderStats) {
        self.display = Some(display.clone());
        self.stats = stats;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{Color, DrawCommand};

    fn frame(caret: bool) -> DisplayList {
        let mut commands = vec![
            DrawCommand::Rect {
                x: 0.0,
                y: 0.0,
                width: 320.0,
                height: 200.0,
                color: Color::rgb(24, 24, 27),
            },
            DrawCommand::Rect {
                x: 20.0,
                y: 20.0,
                width: 280.0,
                height: 36.0,
                color: Color::rgb(40, 40, 44),
            },
        ];
        if caret {
            commands.push(DrawCommand::Rect {
                x: 48.0,
                y: 26.0,
                width: 2.0,
                height: 24.0,
                color: Color::WHITE,
            });
        }
        DisplayList { commands }
    }

    #[test]
    fn first_frame_is_full() {
        let size = RenderSize::new(320, 200);
        let state = PresenterFrameState::new(size);
        let damage = state.damage(&frame(false), size);
        assert!(damage.is_full());
        assert!(damage.rects().is_empty());
    }

    #[test]
    fn unchanged_frame_redraws_nothing() {
        let size = RenderSize::new(320, 200);
        let display = frame(false);
        let mut state = PresenterFrameState::new(size);
        let stats = RenderStats::default();
        state.commit(&display, stats.clone());
        let damage = state.damage(&display, size);
        assert!(damage.is_empty());
        assert_eq!(state.stats().draw_calls, stats.draw_calls);
    }

    #[test]
    fn caret_change_only_damages_the_caret() {
        let size = RenderSize::new(320, 200);
        let mut state = PresenterFrameState::new(size);
        state.commit(&frame(false), RenderStats::default());
        let damage = state.damage(&frame(true), size);
        assert!(!damage.is_full());
        assert_eq!(damage.rects().len(), 1, "one caret rectangle");
        let rect = damage.rects()[0];
        assert!(
            rect.width <= 4.0 && rect.height <= 28.0,
            "caret damage: {rect:?}"
        );
    }

    #[test]
    fn resize_forces_a_full_frame_at_the_new_size() {
        let old = RenderSize::new(320, 200);
        let new = RenderSize::new(640, 400);
        let mut state = PresenterFrameState::new(old);
        state.commit(&frame(false), RenderStats::default());
        assert!(state.resize(new));
        assert_eq!(state.size(), new);
        assert!(state.damage(&frame(false), new).is_full());
        assert!(!state.resize(new));
    }
}
