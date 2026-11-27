//! Local wall clock for the display and schedule, maintained by Dahua or RTC time.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static TIME_TRUSTED: AtomicBool = AtomicBool::new(false);
const VALID_EPOCH_FLOOR: u64 = 1_577_836_800; // 2020-01-01 UTC

pub fn configure_local_timezone() {
    unsafe {
        std::env::set_var("TZ", "CET-1CEST,M3.5.0/2,M10.5.0/3");
        esp_idf_svc::sys::tzset();
    }
}

pub fn set_utc_millis(timestamp_ms: u64, source: &str) -> bool {
    let seconds = timestamp_ms / 1_000;
    if seconds < VALID_EPOCH_FLOOR {
        return false;
    }
    let value = esp_idf_svc::sys::timeval {
        tv_sec: seconds as esp_idf_svc::sys::time_t,
        tv_usec: ((timestamp_ms % 1_000) * 1_000) as _,
    };
    if unsafe { esp_idf_svc::sys::settimeofday(&value, std::ptr::null()) } != 0 {
        log::warn!("[TIME] could not set wall clock from {source}");
        return false;
    }
    configure_local_timezone();
    TIME_TRUSTED.store(true, Ordering::Release);
    log::info!("[TIME] wall clock initialized from {source}");
    true
}

pub fn unix_millis() -> Option<u64> {
    TIME_TRUSTED
        .load(Ordering::Acquire)
        .then(observed_unix_millis)?
}

pub fn is_trusted() -> bool {
    TIME_TRUSTED.load(Ordering::Acquire)
}

pub fn observed_unix_millis() -> Option<u64> {
    let value = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    (value.as_secs() >= VALID_EPOCH_FLOOR).then_some(value.as_millis() as u64)
}

pub fn local_minute() -> Option<(i64, u16)> {
    // ESP-IDF may retain a valid RTC-backed system clock across a restart.
    // Use it for schedule evaluation immediately when a valid RTC-backed clock
    // is already present. A cold boot with no valid clock still returns None.
    let seconds = observed_unix_millis()? / 1_000;
    let raw = seconds as esp_idf_svc::sys::time_t;
    let mut local = esp_idf_svc::sys::tm::default();
    if unsafe { esp_idf_svc::sys::localtime_r(&raw, &mut local) }.is_null() {
        return None;
    }
    let key = i64::from(local.tm_year) * 366 + i64::from(local.tm_yday);
    let minute = (local.tm_hour * 60 + local.tm_min) as u16;
    Some((key, minute))
}

pub fn parse_local_timestamp_ms(value: &str) -> Option<u64> {
    let (year, month, day, hour, minute, second) =
        pager_dahua::parse_local_datetime_components(value)?;
    let mut local = esp_idf_svc::sys::tm {
        tm_sec: second as i32,
        tm_min: minute as i32,
        tm_hour: hour as i32,
        tm_mday: day as i32,
        tm_mon: month as i32 - 1,
        tm_year: year - 1900,
        tm_isdst: -1,
        ..Default::default()
    };
    let seconds = unsafe { esp_idf_svc::sys::mktime(&mut local) };
    u64::try_from(seconds).ok()?.checked_mul(1_000)
}

pub fn display_time() -> String {
    // A valid RTC clock can survive reboot even though TIME_TRUSTED is a
    // process-local flag reset on every boot. Match local_minute() so the LCD
    // can display retained RTC time while the NVR connection is starting.
    let Some(seconds) =
        observed_unix_millis().map(|value| (value / 1_000) as esp_idf_svc::sys::time_t)
    else {
        return "--:--".to_owned();
    };
    let mut local = esp_idf_svc::sys::tm::default();
    if unsafe { esp_idf_svc::sys::localtime_r(&seconds, &mut local) }.is_null() {
        return "--:--".to_owned();
    }
    format!("{:02}:{:02}", local.tm_hour, local.tm_min)
}

pub fn local_timestamp() -> Option<String> {
    let seconds = unix_millis()? / 1_000;
    let raw = seconds as esp_idf_svc::sys::time_t;
    let mut local = esp_idf_svc::sys::tm::default();
    if unsafe { esp_idf_svc::sys::localtime_r(&raw, &mut local) }.is_null() {
        return None;
    }
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        local.tm_year + 1900,
        local.tm_mon + 1,
        local.tm_mday,
        local.tm_hour,
        local.tm_min,
        local.tm_sec
    ))
}
