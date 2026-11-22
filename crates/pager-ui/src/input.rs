//! Stable joystick direction detection and repeat timing.

use embedded_graphics::prelude::Point;
use pager_core::Pager;

use crate::standby::{Screen, Ui};

const DEADZONE: i32 = 600;
const INITIAL_REPEAT_DELAY_MS: u64 = 350;
const REPEAT_INTERVAL_MS: u64 = 160;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoystickDirection {
    Up,
    Down,
    Left,
    Right,
}

/// A debounced touchscreen gesture event in LCD pixel coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchEvent {
    Started(Point),
    Moved(Point),
    Released(Point),
}

const TOUCH_MOVE_THRESHOLD_PX: u32 = 4;

#[derive(Default)]
pub struct TouchTracker {
    last_position: Option<Point>,
}

impl TouchTracker {
    /// Turn sampled touch positions into start, meaningful movement, and release events.
    pub fn poll(&mut self, position: Option<Point>) -> Option<TouchEvent> {
        match (self.last_position, position) {
            (None, Some(position)) => {
                self.last_position = Some(position);
                Some(TouchEvent::Started(position))
            }
            (Some(last), Some(position))
                if position.x.abs_diff(last.x) >= TOUCH_MOVE_THRESHOLD_PX
                    || position.y.abs_diff(last.y) >= TOUCH_MOVE_THRESHOLD_PX =>
            {
                self.last_position = Some(position);
                Some(TouchEvent::Moved(position))
            }
            (Some(last), None) => {
                self.last_position = None;
                Some(TouchEvent::Released(last))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchEffect {
    None,
    Wake,
    Redraw,
    ScreenChanged { from: Screen, to: Screen },
}

#[derive(Default)]
pub struct TouchGesture {
    started_on: Option<Screen>,
}

impl TouchGesture {
    /// Apply a completed touch gesture to the shared UI and report app-level work.
    pub fn apply(&mut self, event: TouchEvent, ui: &mut Ui, pager: &mut Pager) -> TouchEffect {
        match event {
            TouchEvent::Started(point) => {
                if ui.wake_if_asleep() {
                    self.started_on = None;
                    return TouchEffect::Wake;
                }
                self.started_on = Some(ui.screen);
                if ui.screen == Screen::AreaEditor {
                    ui.begin_area_paint(point);
                }
                TouchEffect::Redraw
            }
            TouchEvent::Moved(point) => {
                if self.started_on == Some(Screen::AreaEditor) && ui.screen == Screen::AreaEditor {
                    ui.continue_area_paint(point);
                    TouchEffect::Redraw
                } else {
                    TouchEffect::None
                }
            }
            TouchEvent::Released(point) => {
                let started_on = self.started_on.take();
                ui.end_area_paint();
                if started_on != Some(ui.screen)
                    || ui.is_asleep()
                    || started_on == Some(Screen::AreaEditor)
                {
                    return TouchEffect::None;
                }
                let from = ui.screen;
                if ui.lcd_click(point, pager) {
                    TouchEffect::ScreenChanged {
                        from,
                        to: ui.screen,
                    }
                } else {
                    TouchEffect::None
                }
            }
        }
    }
}

/// Convert raw 12-bit ADC values to one direction, using the startup sample as center.
pub fn classify_joystick(
    raw_x: u16,
    raw_y: u16,
    center_x: u16,
    center_y: u16,
) -> Option<JoystickDirection> {
    let delta_x = i32::from(raw_x) - i32::from(center_x);
    let delta_y = i32::from(raw_y) - i32::from(center_y);
    let (delta, horizontal) = if delta_x.abs() >= delta_y.abs() {
        (delta_x, true)
    } else {
        (delta_y, false)
    };

    if delta.abs() < DEADZONE {
        return None;
    }

    Some(match (horizontal, delta.is_positive()) {
        (true, true) => JoystickDirection::Right,
        (true, false) => JoystickDirection::Left,
        (false, true) => JoystickDirection::Down,
        (false, false) => JoystickDirection::Up,
    })
}

#[derive(Default)]
pub struct JoystickRepeater {
    held_direction: Option<JoystickDirection>,
    repeat_at_ms: u64,
}

impl JoystickRepeater {
    /// Emit once on direction change, then repeat while held.
    pub fn poll(
        &mut self,
        direction: Option<JoystickDirection>,
        now_ms: u64,
    ) -> Option<JoystickDirection> {
        let Some(direction) = direction else {
            self.release();
            return None;
        };
        if self.held_direction != Some(direction) {
            self.held_direction = Some(direction);
            self.repeat_at_ms = now_ms.saturating_add(INITIAL_REPEAT_DELAY_MS);
            return Some(direction);
        }

        if now_ms >= self.repeat_at_ms {
            self.repeat_at_ms = now_ms.saturating_add(REPEAT_INTERVAL_MS);
            Some(direction)
        } else {
            None
        }
    }

    pub fn release(&mut self) {
        self.held_direction = None;
        self.repeat_at_ms = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adc_values_map_to_directions_around_the_calibrated_center() {
        let center = (1992, 1993);
        assert_eq!(classify_joystick(1992, 1993, center.0, center.1), None);
        assert_eq!(
            classify_joystick(1200, 1993, center.0, center.1),
            Some(JoystickDirection::Left)
        );
        assert_eq!(
            classify_joystick(2800, 1993, center.0, center.1),
            Some(JoystickDirection::Right)
        );
        assert_eq!(
            classify_joystick(1992, 1200, center.0, center.1),
            Some(JoystickDirection::Up)
        );
        assert_eq!(
            classify_joystick(1992, 2800, center.0, center.1),
            Some(JoystickDirection::Down)
        );
    }

    #[test]
    fn diagonal_input_uses_the_axis_with_the_larger_deflection() {
        assert_eq!(
            classify_joystick(2700, 1000, 2000, 2000),
            Some(JoystickDirection::Up)
        );
        assert_eq!(
            classify_joystick(2800, 2700, 2000, 2000),
            Some(JoystickDirection::Right)
        );
        assert_eq!(
            classify_joystick(2800, 1200, 2000, 2000),
            Some(JoystickDirection::Right)
        );
    }

    #[test]
    fn joystick_repeats_after_a_delay_and_resets_on_release_or_direction_change() {
        let mut repeater = JoystickRepeater::default();
        assert_eq!(
            repeater.poll(Some(JoystickDirection::Down), 100),
            Some(JoystickDirection::Down)
        );
        assert_eq!(repeater.poll(Some(JoystickDirection::Down), 449), None);
        assert_eq!(
            repeater.poll(Some(JoystickDirection::Down), 450),
            Some(JoystickDirection::Down)
        );
        assert_eq!(repeater.poll(Some(JoystickDirection::Down), 609), None);
        assert_eq!(
            repeater.poll(Some(JoystickDirection::Down), 610),
            Some(JoystickDirection::Down)
        );
        assert_eq!(
            repeater.poll(Some(JoystickDirection::Left), 611),
            Some(JoystickDirection::Left)
        );
        assert_eq!(repeater.poll(None, 612), None);
        assert_eq!(
            repeater.poll(Some(JoystickDirection::Left), 613),
            Some(JoystickDirection::Left)
        );
    }

    #[test]
    fn deadzone_suppresses_adc_noise() {
        assert_eq!(classify_joystick(2500, 2200, 2000, 2000), None);
        assert_eq!(
            classify_joystick(2601, 2000, 2000, 2000),
            Some(JoystickDirection::Right)
        );
    }

    #[test]
    fn touch_tracker_reports_start_move_and_release_once() {
        let mut tracker = TouchTracker::default();
        let start = Point::new(40, 50);
        let moved = Point::new(44, 50);
        assert_eq!(tracker.poll(Some(start)), Some(TouchEvent::Started(start)));
        assert_eq!(tracker.poll(Some(moved)), Some(TouchEvent::Moved(moved)));
        assert_eq!(tracker.poll(None), Some(TouchEvent::Released(moved)));
        assert_eq!(tracker.poll(None), None);
    }

    #[test]
    fn touch_tracker_ignores_small_jitter_and_accumulates_movement_from_last_event() {
        let mut tracker = TouchTracker::default();
        assert_eq!(
            tracker.poll(Some(Point::new(100, 100))),
            Some(TouchEvent::Started(Point::new(100, 100)))
        );
        assert_eq!(tracker.poll(Some(Point::new(102, 102))), None);
        assert_eq!(
            tracker.poll(Some(Point::new(104, 102))),
            Some(TouchEvent::Moved(Point::new(104, 102)))
        );
    }

    #[test]
    fn touch_wakes_without_also_activating_the_tap() {
        let mut tracker = TouchGesture::default();
        let mut ui = Ui::default();
        let mut pager = Pager::default();
        ui.apply(crate::standby::Action::Sleep, &mut pager);

        assert_eq!(
            tracker.apply(TouchEvent::Started(Point::new(20, 50)), &mut ui, &mut pager),
            TouchEffect::Wake
        );
        assert_eq!(
            tracker.apply(
                TouchEvent::Released(Point::new(20, 50)),
                &mut ui,
                &mut pager
            ),
            TouchEffect::None
        );
        assert_eq!(ui.screen, Screen::Standby);
        assert_eq!(pager.mode, pager_core::Mode::Armed);
    }

    #[test]
    fn touch_release_cannot_activate_an_action_after_the_screen_changes() {
        let mut gesture = TouchGesture::default();
        let mut ui = Ui::default();
        let mut pager = Pager::default();
        let point = Point::new(20, 50);

        assert_eq!(
            gesture.apply(TouchEvent::Started(point), &mut ui, &mut pager),
            TouchEffect::Redraw
        );
        ui.apply(crate::standby::Action::Settings, &mut pager);
        assert_eq!(
            gesture.apply(TouchEvent::Released(point), &mut ui, &mut pager),
            TouchEffect::None
        );
        assert_eq!(ui.screen, Screen::Settings);
    }

    #[test]
    fn touch_tap_opens_area_settings_and_reports_the_screen_transition() {
        let mut gesture = TouchGesture::default();
        let mut ui = Ui::default();
        let mut pager = Pager::default();
        ui.apply(crate::standby::Action::Settings, &mut pager);
        let point = Point::new(20, 50);

        gesture.apply(TouchEvent::Started(point), &mut ui, &mut pager);
        assert_eq!(
            gesture.apply(TouchEvent::Released(point), &mut ui, &mut pager),
            TouchEffect::ScreenChanged {
                from: Screen::Settings,
                to: Screen::AreaCameras,
            }
        );
        assert_eq!(ui.screen, Screen::AreaCameras);
    }

    #[test]
    fn touch_drag_paints_cells_only_after_the_snapshot_is_ready() {
        let mut gesture = TouchGesture::default();
        let mut ui = Ui::default();
        let mut pager = Pager::default();
        ui.set_cameras(vec![crate::standby::AreaCamera::new(1, "Backyard")]);
        ui.screen = Screen::AreaCameras;
        ui.apply(crate::standby::Action::SelectAreaCamera, &mut pager);
        assert_eq!(ui.screen, Screen::AreaEditor);
        let first = Point::new(23, 40);
        let second = Point::new(38, 40);

        gesture.apply(TouchEvent::Started(first), &mut ui, &mut pager);
        ui.set_camera_image(
            1,
            Some(vec![
                embedded_graphics::pixelcolor::Rgb565::new(31, 63, 31);
                (crate::standby::AREA_IMAGE_WIDTH * crate::standby::AREA_IMAGE_HEIGHT)
                    as usize
            ]),
        );
        gesture.apply(TouchEvent::Moved(second), &mut ui, &mut pager);
        gesture.apply(TouchEvent::Released(second), &mut ui, &mut pager);
        assert!(!ui.cameras()[0].mask[0][0]);
        assert!(!ui.cameras()[0].mask[0][1]);

        gesture.apply(TouchEvent::Started(first), &mut ui, &mut pager);
        gesture.apply(TouchEvent::Moved(second), &mut ui, &mut pager);
        gesture.apply(TouchEvent::Released(second), &mut ui, &mut pager);
        assert!(ui.cameras()[0].mask[0][0]);
        assert!(ui.cameras()[0].mask[0][1]);
    }
}
