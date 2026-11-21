//! Stable joystick direction detection and repeat timing.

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
}
