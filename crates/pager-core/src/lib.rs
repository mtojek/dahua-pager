//! Platform-independent alarm state. All times are monotonic milliseconds.
pub const AUDIO_LIMIT_MS: u64 = 300_000;
pub const QUEUE_LIMIT: usize = 128;
pub const ALARM_SAMPLE_RATE: u32 = 22_050;
pub const ALARM_CYCLE_SECONDS: usize = 3;
pub const DISPLAY_IDLE_TIMEOUT_MS: u64 = 60_000;

/// Tracks user activity against a monotonic millisecond clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InactivityTimer {
    timeout_ms: u64,
    last_activity_ms: u64,
}

impl InactivityTimer {
    pub fn new(timeout_ms: u64, now_ms: u64) -> Self {
        Self {
            timeout_ms,
            last_activity_ms: now_ms,
        }
    }

    pub fn record_activity(&mut self, now_ms: u64) {
        self.last_activity_ms = now_ms;
    }

    pub fn has_timed_out(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.last_activity_ms) >= self.timeout_ms
    }
}

/// Converts sampled button levels into debounced state transitions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Debouncer {
    debounce_ms: u64,
    candidate_pressed: bool,
    stable_pressed: bool,
    candidate_since_ms: u64,
}

impl Debouncer {
    pub fn new(initial_pressed: bool, debounce_ms: u64, now_ms: u64) -> Self {
        Self {
            debounce_ms,
            candidate_pressed: initial_pressed,
            stable_pressed: initial_pressed,
            candidate_since_ms: now_ms,
        }
    }

    /// Return the new stable state only when a debounced transition completes.
    pub fn sample(&mut self, pressed: bool, now_ms: u64) -> Option<bool> {
        if pressed != self.candidate_pressed {
            self.candidate_pressed = pressed;
            self.candidate_since_ms = now_ms;
            return None;
        }
        if self.candidate_pressed != self.stable_pressed
            && now_ms.saturating_sub(self.candidate_since_ms) >= self.debounce_ms
        {
            self.stable_pressed = self.candidate_pressed;
            Some(self.stable_pressed)
        } else {
            None
        }
    }

    pub fn candidate_pressed(&self) -> bool {
        self.candidate_pressed
    }

    pub fn stable_pressed(&self) -> bool {
        self.stable_pressed
    }

    pub fn candidate_since_ms(&self) -> u64 {
        self.candidate_since_ms
    }
}

/// Apply a bounded integer gain to a signed PCM sample without wrapping.
pub fn amplify_alarm_sample(sample: i16, gain: u8) -> i16 {
    sample.saturating_mul(i16::from(gain))
}

/// One sample from the repeating three-burst pager pattern used on both targets.
pub fn pager_alarm_sample(frame: usize) -> i16 {
    let sample_rate = ALARM_SAMPLE_RATE as usize;
    let position = frame % (sample_rate * ALARM_CYCLE_SECONDS);
    let elapsed = position % (sample_rate * 3 / 10);
    let active = position < sample_rate * 9 / 10 && elapsed < sample_rate * 18 / 100;
    let edge_frames = sample_rate / 50;
    let envelope = if active {
        (elapsed as f32 / edge_frames as f32)
            .min(1.0)
            .min(((sample_rate * 18 / 100 - elapsed) as f32 / edge_frames as f32).min(1.0))
    } else {
        0.0
    };
    let phase = position as f32 / ALARM_SAMPLE_RATE as f32 * 880.0 * std::f32::consts::TAU;
    (phase.sin() * envelope * (0.32 * i16::MAX as f32)) as i16
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiConfigError {
    InvalidJson,
    MissingWifiSection,
    MissingSsid,
    MissingPassword,
    SsidTooLong,
    PasswordTooLong,
}

impl std::fmt::Display for WifiConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidJson => "configuration is not valid JSON",
            Self::MissingWifiSection => "configuration is missing esp32.wifi",
            Self::MissingSsid => "configuration is missing esp32.wifi.ssid",
            Self::MissingPassword => "configuration is missing esp32.wifi.password",
            Self::SsidTooLong => "configured Wi-Fi SSID exceeds 32 bytes",
            Self::PasswordTooLong => "configured Wi-Fi password exceeds 63 bytes",
        })
    }
}

/// Parse Wi-Fi credentials without including their values in errors or debug output.
pub fn parse_wifi_credentials(json: &str) -> Result<(String, String), WifiConfigError> {
    let config: serde_json::Value =
        serde_json::from_str(json).map_err(|_| WifiConfigError::InvalidJson)?;
    let wifi = config
        .pointer("/esp32/wifi")
        .ok_or(WifiConfigError::MissingWifiSection)?;
    let ssid = wifi
        .get("ssid")
        .and_then(serde_json::Value::as_str)
        .filter(|ssid| !ssid.trim().is_empty())
        .ok_or(WifiConfigError::MissingSsid)?;
    let password = wifi
        .get("password")
        .and_then(serde_json::Value::as_str)
        .ok_or(WifiConfigError::MissingPassword)?;

    if ssid.len() > 32 {
        return Err(WifiConfigError::SsidTooLong);
    }
    if password.len() > 63 {
        return Err(WifiConfigError::PasswordTooLong);
    }

    Ok((ssid.to_owned(), password.to_owned()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Armed,
    Muted,
    Disarmed,
}

#[derive(Debug)]
pub struct Alarm {
    pub sequence: u64,
    pub camera: u8,
    pub started_ms: u64,
    pub rectangle: Option<Rectangle>,
    pub acknowledged: bool,
    sound_requested: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rectangle {
    pub left: u16,
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
}

pub struct Pager {
    pub mode: Mode,
    pub alarms: Vec<Alarm>,
    pub selected: usize,
    pub overflow: u64,
    sequence: u64,
    audio_start: Option<u64>,
}

impl Default for Pager {
    fn default() -> Self {
        Self {
            mode: Mode::Armed,
            alarms: Vec::new(),
            selected: 0,
            overflow: 0,
            sequence: 0,
            audio_start: None,
        }
    }
}

impl Pager {
    /// Record a detection when the caller has no rectangle geometry.
    pub fn detect(&mut self, camera: u8, now: u64) {
        let _ = self.detect_with_rectangle(camera, now, None);
    }

    /// Record an accepted detection. Returns its ID in ARMED and MUTED modes;
    /// only ARMED detections enter the active alarm queue.
    pub fn detect_with_rectangle(
        &mut self,
        camera: u8,
        now: u64,
        rectangle: Option<Rectangle>,
    ) -> Option<u64> {
        self.tick(now);
        if self.mode == Mode::Disarmed || camera >= 6 {
            return None;
        }
        let sound_requested = self.mode == Mode::Armed;
        if sound_requested && self.alarms.len() == QUEUE_LIMIT {
            self.overflow += 1;
            return None;
        }
        self.sequence += 1;
        let sequence = self.sequence;
        if !sound_requested {
            // MUTED detections get an ID for history/snapshot handling but do
            // not enter the active alarm queue or trigger a visual alert.
            return Some(sequence);
        }
        self.alarms.push(Alarm {
            sequence,
            camera,
            started_ms: now,
            rectangle,
            acknowledged: false,
            sound_requested,
        });
        if sound_requested && self.audio_start.is_none() {
            self.audio_start = Some(now);
        }
        Some(sequence)
    }

    pub fn tick(&mut self, now: u64) {
        if self
            .audio_start
            .is_some_and(|start| now.saturating_sub(start) >= AUDIO_LIMIT_MS)
        {
            self.stop_audio();
        }
    }

    fn stop_audio(&mut self) {
        self.audio_start = None;
        for alarm in &mut self.alarms {
            alarm.sound_requested = false;
        }
    }

    pub fn set_mode(&mut self, mode: Mode) {
        if mode != Mode::Armed {
            self.stop_audio();
        }
        self.mode = mode;
    }

    /// Acknowledge every alarm received so far without changing the global mode.
    /// Later detections remain eligible to start a new audio episode.
    pub fn acknowledge_all(&mut self) {
        for alarm in &mut self.alarms {
            alarm.acknowledged = true;
        }
        self.stop_audio();
    }

    pub fn sounding(&self) -> bool {
        self.audio_start.is_some()
    }

    pub fn navigate(&mut self, forward: bool) {
        let len = self.alarms.len();
        if len > 0 {
            self.selected = (self.selected + if forward { 1 } else { len - 1 }) % len;
        }
    }

    pub fn close(&mut self) {
        if self.alarms.is_empty() {
            return;
        }
        self.alarms.remove(self.selected);
        self.selected = self.selected.min(self.alarms.len().saturating_sub(1));
        if !self.alarms.iter().any(|alarm| alarm.sound_requested) {
            self.stop_audio();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_pager_pattern_has_three_bursts_and_a_long_pause_without_clipping() {
        let sample_count = ALARM_SAMPLE_RATE as usize * ALARM_CYCLE_SECONDS;
        let samples = (0..sample_count)
            .map(pager_alarm_sample)
            .collect::<Vec<_>>();
        assert_eq!(samples.len(), sample_count);
        assert!(
            samples
                .iter()
                .all(|sample| sample.abs() <= (0.32 * i16::MAX as f32) as i16)
        );
        for (start, end) in [(0.0, 0.18), (0.3, 0.48), (0.6, 0.78)] {
            let burst = &samples[(start * ALARM_SAMPLE_RATE as f32) as usize
                ..(end * ALARM_SAMPLE_RATE as f32) as usize];
            assert!(burst.iter().any(|sample| sample.abs() > 6_000));
        }
        assert!(
            samples[ALARM_SAMPLE_RATE as usize..]
                .iter()
                .all(|sample| *sample == 0)
        );
    }

    #[test]
    fn alarm_amplification_increases_level_without_wrapping() {
        assert_eq!(amplify_alarm_sample(10_000, 2), 20_000);
        assert_eq!(amplify_alarm_sample(-10_000, 2), -20_000);
        assert_eq!(amplify_alarm_sample(20_000, 2), i16::MAX);
        assert_eq!(amplify_alarm_sample(-20_000, 2), i16::MIN);
    }

    #[test]
    fn button_debouncer_accepts_stable_press_and_release_once() {
        let mut button = Debouncer::new(false, 30, 0);
        assert_eq!(button.sample(true, 10), None);
        assert_eq!(button.sample(true, 25), None);
        assert_eq!(button.sample(true, 40), Some(true));
        assert_eq!(button.sample(true, 50), None);
        assert_eq!(button.sample(false, 60), None);
        assert_eq!(button.sample(false, 89), None);
        assert_eq!(button.sample(false, 90), Some(false));
        assert!(!button.stable_pressed());
    }

    #[test]
    fn inactivity_timer_resets_on_activity_and_expires_after_timeout() {
        let mut timer = InactivityTimer::new(DISPLAY_IDLE_TIMEOUT_MS, 100);
        assert!(!timer.has_timed_out(60_099));
        assert!(timer.has_timed_out(60_100));

        timer.record_activity(60_100);
        assert!(!timer.has_timed_out(120_099));
        assert!(timer.has_timed_out(120_100));
        assert!(!timer.has_timed_out(1));
    }

    #[test]
    fn button_debouncer_discards_short_pulses_and_restarts_after_bounce() {
        let mut button = Debouncer::new(false, 30, 0);
        assert_eq!(button.sample(true, 5), None);
        assert_eq!(button.sample(false, 20), None);
        assert_eq!(button.sample(false, 50), None);
        assert!(!button.stable_pressed());

        assert_eq!(button.sample(true, 60), None);
        assert_eq!(button.sample(true, 85), None);
        assert_eq!(button.sample(false, 89), None);
        assert_eq!(button.sample(true, 95), None);
        assert_eq!(button.sample(true, 125), Some(true));
        assert!(button.stable_pressed());
    }

    fn wifi_config(ssid: &str, password: &str) -> String {
        serde_json::json!({
            "esp32": { "wifi": { "ssid": ssid, "password": password } }
        })
        .to_string()
    }

    #[test]
    fn wifi_credentials_are_read_from_esp32_section() {
        let config = wifi_config("ExampleNetwork", "example-password");
        assert_eq!(
            parse_wifi_credentials(&config),
            Ok(("ExampleNetwork".into(), "example-password".into()))
        );
    }

    #[test]
    fn wifi_credentials_allow_an_empty_password_for_open_networks() {
        let config = wifi_config("OpenNetwork", "");
        assert_eq!(
            parse_wifi_credentials(&config),
            Ok(("OpenNetwork".into(), String::new()))
        );
    }

    #[test]
    fn wifi_credentials_reject_invalid_json_and_missing_fields() {
        assert_eq!(
            parse_wifi_credentials("not-json"),
            Err(WifiConfigError::InvalidJson)
        );
        assert_eq!(
            parse_wifi_credentials("{}"),
            Err(WifiConfigError::MissingWifiSection)
        );
        assert_eq!(
            parse_wifi_credentials(r#"{"esp32":{"wifi":{"password":"x"}}}"#),
            Err(WifiConfigError::MissingSsid)
        );
        assert_eq!(
            parse_wifi_credentials(r#"{"esp32":{"wifi":{"ssid":"Example"}}}"#),
            Err(WifiConfigError::MissingPassword)
        );
        assert_eq!(
            parse_wifi_credentials(r#"{"esp32":{"wifi":{"ssid":"  ","password":"x"}}}"#),
            Err(WifiConfigError::MissingSsid)
        );
    }

    #[test]
    fn wifi_credentials_accept_exact_byte_limits() {
        let config = wifi_config(&"s".repeat(32), &"p".repeat(63));
        let (ssid, password) = parse_wifi_credentials(&config).unwrap();
        assert_eq!(ssid.len(), 32);
        assert_eq!(password.len(), 63);
    }

    #[test]
    fn wifi_credentials_enforce_byte_limits_without_echoing_values() {
        let long_ssid = wifi_config(&"s".repeat(33), "password");
        let error = parse_wifi_credentials(&long_ssid).unwrap_err();
        assert_eq!(error, WifiConfigError::SsidTooLong);

        let multibyte_ssid = wifi_config(&"é".repeat(17), "password");
        assert_eq!(
            parse_wifi_credentials(&multibyte_ssid),
            Err(WifiConfigError::SsidTooLong)
        );

        let long_password = wifi_config("Example", &"p".repeat(64));
        let error = parse_wifi_credentials(&long_password).unwrap_err();
        assert_eq!(error, WifiConfigError::PasswordTooLong);
        assert!(!error.to_string().contains(&"p".repeat(64)));
    }

    #[test]
    fn concurrent_alarm_does_not_extend_deadline() {
        let mut p = Pager::default();
        p.detect(0, 0);
        p.detect(1, AUDIO_LIMIT_MS - 1);
        p.tick(AUDIO_LIMIT_MS);
        assert!(!p.sounding());
        assert_eq!(p.mode, Mode::Armed);
        assert_eq!(p.alarms.len(), 2);
        p.detect(2, AUDIO_LIMIT_MS + 1);
        assert!(p.sounding());
        p.close();
        p.close();
        assert!(p.sounding());
        p.close();
        assert!(!p.sounding());
    }
    #[test]
    fn muted_and_rearm_do_not_replay_old_alarms() {
        let mut p = Pager::default();
        p.detect(0, 0);
        p.set_mode(Mode::Muted);
        p.detect(1, 1);
        assert!(!p.sounding());
        assert_eq!(p.alarms.len(), 1);
        p.set_mode(Mode::Armed);
        assert!(!p.sounding());
        p.detect(2, 2);
        assert!(p.sounding());
        assert_eq!(p.alarms.len(), 2);
        p.set_mode(Mode::Disarmed);
        p.detect(3, 3);
        assert!(!p.sounding());
        assert_eq!(p.alarms.len(), 2);
    }
    #[test]
    fn navigation_and_closing_preserve_arrival_order() {
        let mut p = Pager::default();
        p.close();
        p.navigate(false);
        p.detect(4, 0);
        p.detect(2, 1);
        p.navigate(false);
        assert_eq!(p.alarms[p.selected].camera, 2);
        p.close();
        assert!(p.sounding());
        assert_eq!(p.alarms[0].camera, 4);
        p.close();
        assert!(!p.sounding());
    }
    #[test]
    fn queue_is_bounded_and_overflow_is_visible() {
        let mut p = Pager::default();
        for i in 0..QUEUE_LIMIT + 2 {
            p.detect(0, i as u64);
        }
        assert_eq!(p.alarms.len(), QUEUE_LIMIT);
        assert_eq!(p.overflow, 2);
    }

    #[test]
    fn ack_covers_all_existing_alarms_but_not_future_detections() {
        let mut p = Pager::default();
        p.detect(0, 0);
        p.detect(1, 10);
        p.navigate(true);
        p.acknowledge_all();
        assert!(!p.sounding());
        assert_eq!(p.mode, Mode::Armed);
        assert_eq!(p.alarms.len(), 2);
        assert!(p.alarms.iter().all(|alarm| alarm.acknowledged));
        p.acknowledge_all();
        p.detect(2, 20);
        assert!(p.sounding());
        assert!(!p.alarms[2].acknowledged);
        // Leaving an older acknowledged alarm must not stop the new alarm.
        p.close();
        assert!(p.sounding());
        p.acknowledge_all();
        assert!(!p.sounding());
    }

    #[test]
    fn ack_does_not_change_muted_mode_or_reenable_audio() {
        let mut p = Pager::default();
        p.set_mode(Mode::Muted);
        p.detect(0, 0);
        p.acknowledge_all();
        p.detect(1, 10);
        assert_eq!(p.mode, Mode::Muted);
        assert!(!p.sounding());
        assert!(p.alarms.is_empty());
    }

    #[test]
    fn muted_detections_get_history_ids_without_entering_the_alarm_queue() {
        let mut p = Pager::default();
        p.set_mode(Mode::Muted);

        let sequence = p.detect_with_rectangle(2, 10, None).unwrap();

        assert_eq!(sequence, 1);
        assert!(p.alarms.is_empty());
        assert!(!p.sounding());

        p.set_mode(Mode::Armed);
        let next_sequence = p.detect_with_rectangle(3, 20, None).unwrap();
        assert_eq!(next_sequence, 2);
        assert_eq!(p.alarms.len(), 1);
        assert_eq!(p.alarms[0].sequence, next_sequence);
        assert!(!p.alarms[0].acknowledged);
        assert!(p.sounding());
    }
}
