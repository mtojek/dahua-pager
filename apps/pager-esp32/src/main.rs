mod audio;
mod clock;
mod history;
mod inputs;
mod lcd;
mod leds;
mod nvr;
mod storage;
mod wifi;

use embedded_graphics::{pixelcolor::Rgb565, prelude::RgbColor};
use pager_core::{InactivityTimer, Pager, Rectangle, DISPLAY_IDLE_TIMEOUT_MS};
use pager_dahua::{
    Camera, CameraSettings, Config, DetectionKind, NvrConfig, ScheduleSettings, MAX_SNAPSHOT_BYTES,
};
use pager_ui::{
    classify_joystick, Action, AreaCamera, ConnectionStatus, HistoryEntry, JoystickRepeater,
    Rgb565AreaResizer, TouchEffect, TouchEvent, TouchGesture, TouchTracker, Ui,
    AREA_CELL_BUFFER_PIXELS, AREA_COLUMNS, AREA_IMAGE_HEIGHT, AREA_IMAGE_WIDTH, RENDER_TILE_PIXELS,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc,
    },
    thread,
};

const NVR_UPDATES_PER_LOOP: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SnapshotOwner {
    Alarm(u64),
    History(u64),
    Area(u32),
}

struct SnapshotRow {
    owner: SnapshotOwner,
    row: usize,
    pixels: Vec<Rgb565>,
    elapsed_ms: u128,
}

type AreaSnapshotResult = (u32, Result<Vec<Rgb565>, String>);
type AreaSnapshotWorker = (Receiver<AreaSnapshotResult>, Receiver<SnapshotRow>);
type HistorySnapshotResult = Result<Vec<Rgb565>, String>;
type PendingHistorySnapshot = (u64, Receiver<HistorySnapshotResult>);
type AlarmSnapshotRequest = (u64, u32);
type AlarmSnapshotResult = (u64, Result<(Vec<Rgb565>, Vec<u8>), String>);
type AlarmSnapshotWorker = (
    SyncSender<AlarmSnapshotRequest>,
    Receiver<AlarmSnapshotResult>,
    Receiver<SnapshotRow>,
);
type SnapshotSaveRequest = (u64, history::SnapshotWritePlan, Vec<u8>);
type SnapshotSaveResult = (u64, history::SnapshotWritePlan, Result<(), String>);

struct JpegBlockSink {
    owner: SnapshotOwner,
    sender: SyncSender<SnapshotRow>,
    source_width: usize,
    source_height: usize,
    next_target_row: usize,
    resizer: Option<Rgb565AreaResizer>,
    image: Vec<Rgb565>,
    callback_error: Option<String>,
    started_at: std::time::Instant,
}

type JpegBlockCallback = unsafe extern "C" fn(
    pixels: *const u8,
    length: usize,
    width: u16,
    height: u16,
    y: u16,
    context: *mut std::ffi::c_void,
) -> bool;

unsafe extern "C" {
    fn pager_jpeg_decode_blocks(
        jpeg: *const u8,
        jpeg_length: usize,
        callback: JpegBlockCallback,
        context: *mut std::ffi::c_void,
        image_width: *mut u16,
        image_height: *mut u16,
    ) -> i32;
}

unsafe extern "C" fn jpeg_block_ready(
    pixels: *const u8,
    length: usize,
    width: u16,
    height: u16,
    y: u16,
    context: *mut std::ffi::c_void,
) -> bool {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if pixels.is_null() || context.is_null() {
            return false;
        }
        // SAFETY: The C bridge passes a live output block and the pointer to the
        // sink owned by the synchronous decode call. It invokes this callback
        // serially before returning from each decode block.
        let sink = unsafe { &mut *context.cast::<JpegBlockSink>() };
        let block = unsafe { std::slice::from_raw_parts(pixels, length) };
        if sink.source_width == 0 && sink.source_height == 0 {
            sink.source_width = usize::from(width);
            sink.source_height = usize::from(height);
            sink.resizer = Rgb565AreaResizer::new(
                sink.source_width,
                sink.source_height,
                AREA_IMAGE_WIDTH as usize,
                AREA_IMAGE_HEIGHT as usize,
            );
            if sink.resizer.is_none() {
                sink.callback_error =
                    Some("JPEG dimensions cannot be downsampled to the LCD".to_owned());
                return false;
            }
        }
        let row_bytes = usize::from(width).saturating_mul(2);
        if usize::from(width) != sink.source_width
            || usize::from(height) != sink.source_height
            || row_bytes == 0
            || length % row_bytes != 0
        {
            sink.callback_error = Some("JPEG decoder returned an invalid block size".to_owned());
            return false;
        }
        let block_height = length / row_bytes;
        let block_top = usize::from(y);
        let target_width = AREA_IMAGE_WIDTH as usize;
        let Some(completed_rows) = sink
            .resizer
            .as_mut()
            .and_then(|resizer| resizer.push_block(block, block_top, block_height))
        else {
            sink.callback_error = Some("JPEG RGB565 block resampling failed".to_owned());
            return false;
        };

        for (target_y, output_row) in completed_rows {
            if output_row.len() != AREA_IMAGE_WIDTH as usize {
                sink.callback_error = Some("JPEG resampler returned an invalid row".to_owned());
                return false;
            }
            let image_offset = target_y * target_width;
            sink.image[image_offset..image_offset + target_width].copy_from_slice(&output_row);
            if sink
                .sender
                .send(SnapshotRow {
                    owner: sink.owner,
                    row: target_y,
                    pixels: output_row,
                    elapsed_ms: sink.started_at.elapsed().as_millis(),
                })
                .is_err()
            {
                sink.callback_error = Some("snapshot preview receiver disconnected".to_owned());
                return false;
            }
            sink.next_target_row = target_y + 1;
        }
        true
    }));
    result.unwrap_or_default()
}

fn main() {
    // Required so esp-idf-sys runtime patches are linked into the firmware.
    esp_idf_svc::sys::link_patches();

    esp_idf_svc::log::EspLogger::initialize_default();
    quiet_wifi_driver_logs();

    log::info!("[APP] Dahua Pager starting");
    log::info!("[APP] firmware version={}", env!("CARGO_PKG_VERSION"));
    log::info!("[APP] target=ESP32-S3; ESP-IDF=v6.1");
    log::info!("[INIT] ESP-IDF Rust logger initialized");
    log::info!("[INIT] pager-core, pager-ui, and pager-dahua are build dependencies");
    log::info!("[INIT] Wi-Fi station monitoring enabled when SD config is present");
    let psram_bytes =
        unsafe { esp_idf_svc::sys::heap_caps_get_total_size(esp_idf_svc::sys::MALLOC_CAP_SPIRAM) };
    log::info!("[MEMORY] external PSRAM available={} bytes", psram_bytes);

    let peripherals = match esp_idf_svc::hal::peripherals::Peripherals::take() {
        Ok(peripherals) => peripherals,
        Err(error) => {
            log::error!("[INIT] failed to acquire hardware peripherals: {error}");
            return;
        }
    };
    let mut pager = Pager::default();
    let mut status_leds = match leds::StatusLeds::new(
        peripherals.ledc.timer0,
        peripherals.ledc.channel0,
        peripherals.ledc.channel1,
        peripherals.pins.gpio1,
        peripherals.pins.gpio2,
    ) {
        Ok(status_leds) => status_leds,
        Err(error) => {
            log::error!("[LED] failed to configure status LEDs: {error}");
            return;
        }
    };
    if let Err(error) = status_leds.startup_test() {
        log::error!("[LED] startup LED test failed: {error}");
        return;
    }
    if let Err(error) = status_leds.set_armed(pager.mode == pager_core::Mode::Armed) {
        log::error!("[LED] failed to set initial armed status: {error}");
        return;
    }
    let _system_led = match leds::SystemLed::new(peripherals.pins.gpio38) {
        Ok(system_led) => Some(system_led),
        Err(error) => {
            log::warn!("[LED] built-in RGB status LED unavailable: {error}");
            None
        }
    };

    let adc = match esp_idf_svc::hal::adc::oneshot::AdcDriver::new(peripherals.adc1) {
        Ok(adc) => adc,
        Err(error) => {
            log::error!("[INPUT] failed to initialize ADC1: {error}");
            return;
        }
    };
    let axis_config = esp_idf_svc::hal::adc::oneshot::config::AdcChannelConfig {
        attenuation: esp_idf_svc::hal::adc::attenuation::DB_12,
        ..Default::default()
    };
    let mut joystick_x = match esp_idf_svc::hal::adc::oneshot::AdcChannelDriver::new(
        &adc,
        peripherals.pins.gpio5,
        &axis_config,
    ) {
        Ok(axis) => axis,
        Err(error) => {
            log::error!("[INPUT] failed to configure joystick X on GPIO5: {error}");
            return;
        }
    };
    let mut joystick_y = match esp_idf_svc::hal::adc::oneshot::AdcChannelDriver::new(
        &adc,
        peripherals.pins.gpio6,
        &axis_config,
    ) {
        Ok(axis) => axis,
        Err(error) => {
            log::error!("[INPUT] failed to configure joystick Y on GPIO6: {error}");
            return;
        }
    };
    let buttons = match inputs::create_buttons(
        peripherals.pins.gpio4,
        peripherals.pins.gpio7,
        peripherals.pins.gpio15,
        peripherals.pins.gpio16,
        peripherals.pins.gpio17,
    ) {
        Ok(buttons) => buttons,
        Err(error) => {
            log::error!("[INPUT] failed to configure buttons: {error}");
            return;
        }
    };
    log::info!("[INPUT] joystick axes use 12-bit ADC1 reads");

    let alarm_audio = match audio::AlarmAudio::new(
        peripherals.i2s0,
        peripherals.pins.gpio48,
        peripherals.pins.gpio47,
        peripherals.pins.gpio45,
        peripherals.pins.gpio21,
    ) {
        Ok(audio) => Some(Arc::new(audio)),
        Err(error) => {
            log::error!("[AUDIO] alarm audio initialization failed: {error}");
            None
        }
    };

    let acknowledge_available = Arc::new(AtomicBool::new(false));
    let acknowledge_pending = Arc::new(AtomicBool::new(false));
    let pending_button_count = Arc::new(AtomicUsize::new(0));
    let audio_for_buttons = alarm_audio.clone();
    let button_events = match inputs::spawn_button_scanner(
        buttons,
        Arc::clone(&acknowledge_available),
        Arc::clone(&acknowledge_pending),
        Arc::clone(&pending_button_count),
        move || {
            if let Some(audio) = &audio_for_buttons {
                audio.set_sounding(false);
            }
        },
    ) {
        Ok(events) => events,
        Err(error) => {
            log::error!("[INPUT] button scanner could not start: {error}");
            return;
        }
    };

    let storage = match storage::run_sd_self_test(
        peripherals.spi3,
        peripherals.pins.gpio39,
        peripherals.pins.gpio41,
        peripherals.pins.gpio40,
        peripherals.pins.gpio42,
        &mut status_leds,
    ) {
        Ok(storage) => Some(storage),
        Err(error) => {
            log::error!("[STORAGE] microSD self-test failed: {error}");
            None
        }
    };
    let mut config: Option<Config> = match storage.as_ref() {
        Some(storage) => match storage.load_config(&mut status_leds) {
            Ok(config) => Some(config),
            Err(error) => {
                log::warn!("[CONFIG] {error}");
                None
            }
        },
        None => {
            log::warn!("[CONFIG] SD unavailable; full device configuration not loaded");
            None
        }
    };
    clock::configure_local_timezone();
    if let Some(config) = config.as_ref() {
        let auto_schedule_enabled =
            config.schedule.auto_arm_enabled || config.schedule.auto_disarm_enabled;
        if auto_schedule_enabled {
            if let Some((_, minute)) = clock::local_minute() {
                if let Some(mode) = scheduled_mode_at(&config.schedule, minute) {
                    if pager.mode != mode {
                        log::info!(
                            "[SCHEDULE] startup mode {:?} -> {:?} from the system clock",
                            pager.mode,
                            mode
                        );
                        pager.set_mode(mode);
                        if let Err(error) = status_leds.set_armed(mode == pager_core::Mode::Armed) {
                            log::error!("[LED] failed to apply startup schedule mode: {error}");
                            return;
                        }
                    }
                }
            } else {
                log::warn!(
                    "[SCHEDULE] automatic schedule is enabled; waiting for a valid clock source"
                );
            }
        }
    }
    let mut connection_status = match config.as_ref() {
        Some(config) if config.esp32.wifi.is_some() => ConnectionStatus::WifiConnecting,
        Some(_) => ConnectionStatus::ConfigError,
        None => ConnectionStatus::NoConfig,
    };
    let mut event_history = match storage.as_ref() {
        Some(storage) => {
            match storage.with_activity(&mut status_leds, || history::EventHistory::load(storage)) {
                Ok(history) => Some(history),
                Err(error) => {
                    log::error!("[HISTORY] initialization failed: {error}");
                    None
                }
            }
        }
        None => None,
    };

    let mut display = match lcd::Lcd::new(
        peripherals.spi2,
        peripherals.pins.gpio12,
        peripherals.pins.gpio11,
        peripherals.pins.gpio13,
        peripherals.pins.gpio3,
        peripherals.pins.gpio10,
        peripherals.pins.gpio9,
        peripherals.pins.gpio14,
        peripherals.pins.gpio8,
        peripherals.pins.gpio18,
    ) {
        Ok(display) => display,
        Err(error) => {
            log::error!("[LCD] failed to configure SPI/GPIO: {error}");
            return;
        }
    };
    if let Err(error) = display.initialize() {
        log::error!("[LCD] initialization failed: {error}");
        return;
    }

    let mut ui = Ui::default();
    ui.set_cameras(configured_areas(&config));
    if let Some(history) = &event_history {
        ui.set_history(history.entries().to_vec());
    }
    if let Some(config) = &config {
        ui.set_schedule_values((
            config.schedule.auto_arm_enabled,
            config.schedule.auto_arm_hour,
            config.schedule.auto_arm_minute,
            config.schedule.auto_disarm_enabled,
            config.schedule.auto_disarm_hour,
            config.schedule.auto_disarm_minute,
        ));
    }
    let status_displayed_before_network_start = connection_status;
    let mut tile_buffer: Box<[Rgb565; RENDER_TILE_PIXELS]> =
        vec![Rgb565::BLACK; RENDER_TILE_PIXELS]
            .into_boxed_slice()
            .try_into()
            .expect("allocated buffer has the requested tile size");
    let mut transfer_buffer: Box<[u8; lcd::SPI_TRANSFER_BUFFER_SIZE]> =
        vec![0_u8; lcd::SPI_TRANSFER_BUFFER_SIZE]
            .into_boxed_slice()
            .try_into()
            .expect("allocated buffer has the requested SPI transfer size");
    let mut area_cell_buffer = [Rgb565::BLACK; AREA_CELL_BUFFER_PIXELS];
    if let Err(error) = display.render_ui(
        &ui,
        &pager,
        connection_status,
        "--:--",
        &mut tile_buffer,
        &mut transfer_buffer,
        || false,
    ) {
        log::error!("[LCD] shared pager UI render failed: {error}");
        return;
    }

    log::info!("[APP] startup complete; shared pager standby displayed");

    let mut wifi = match config.as_ref() {
        Some(config) => match wifi::WifiConnection::start(peripherals.modem, config) {
            Ok(wifi) => Some(wifi),
            Err(error) => {
                log::warn!("[WIFI] connection unavailable: {error}");
                connection_status = ConnectionStatus::ConfigError;
                None
            }
        },
        None => {
            log::warn!("[WIFI] skipped because the full ESP32 configuration was not loaded");
            None
        }
    };
    let mut nvr_monitor = None;
    let mut nvr_monitor_attempted = false;
    let mut wifi_loss_latched = false;
    let mut nvr_dropped_messages = 0_u64;
    let mut previous_connection_status = status_displayed_before_network_start;
    let mut camera_refresh: Option<Receiver<Result<Vec<Camera>, String>>> = None;
    let mut area_snapshot: Option<Receiver<AreaSnapshotResult>> = None;
    let mut area_snapshot_rows: Option<Receiver<SnapshotRow>> = None;
    let (mut alarm_snapshot_requests, mut alarm_snapshot_results, alarm_snapshot_rows) =
        match config.as_ref() {
            Some(config) => match spawn_alarm_snapshot_worker(config.nvr.clone()) {
                Ok((requests, results, rows)) => (Some(requests), Some(results), Some(rows)),
                Err(error) => {
                    log::error!("[SNAPSHOT] alarm worker could not start: {error}");
                    (None, None, None)
                }
            },
            None => (None, None, None),
        };
    let (mut history_snapshot_save_requests, mut history_snapshot_save_results) =
        if event_history.is_some() {
            match spawn_history_snapshot_writer() {
                Ok((requests, results)) => (Some(requests), Some(results)),
                Err(error) => {
                    log::error!("[HISTORY] snapshot writer could not start: {error}");
                    (None, None)
                }
            }
        } else {
            (None, None)
        };
    let mut alarm_history_ids = HashMap::<u64, (u64, u64)>::new();
    let mut history_snapshot_attempt = None::<(u64, Option<String>)>;
    let mut history_snapshot_receiver: Option<PendingHistorySnapshot> = None;
    let mut history_snapshot_rows: Option<Receiver<SnapshotRow>> = None;
    let mut previous_sounding = false;

    let demo_mode = config.as_ref().is_some_and(|config| config.dev.demo_mode);
    if demo_mode {
        log::info!("[DEMO] demo_mode enabled; synthetic alarm scheduled 15 seconds after launch");
    }
    let demo_alarm_delay = std::time::Duration::from_secs(15);
    let mut demo_alarm_fired = false;

    clock::configure_local_timezone();
    let mut last_schedule_minute = None::<i64>;
    let mut displayed_minute_key = None::<i64>;

    let started_at = std::time::Instant::now();
    let mut last_heartbeat = started_at;
    let mut last_axis_read = started_at;
    let mut inactivity_timer = InactivityTimer::new(DISPLAY_IDLE_TIMEOUT_MS, 0);
    let mut joystick_repeater = JoystickRepeater::default();
    let mut touch_tracker = TouchTracker::default();
    let mut touch_gesture = TouchGesture::default();
    let mut pending_button_events = VecDeque::<inputs::ButtonPress>::new();
    let mut seen_event_ids = std::collections::VecDeque::<(u32, DetectionKind, u64)>::new();
    let center_x = match joystick_x.read_raw() {
        Ok(value) => value,
        Err(error) => {
            log::error!("[JOYSTICK] initial X read failed: {error}");
            return;
        }
    };
    let center_y = match joystick_y.read_raw() {
        Ok(value) => value,
        Err(error) => {
            log::error!("[JOYSTICK] initial Y read failed: {error}");
            return;
        }
    };
    let joystick_center = (center_x, center_y);

    let mut redraw_pending = false;
    loop {
        let now_ms = started_at.elapsed().as_millis() as u64;
        pager.tick(now_ms);
        let mut redraw =
            std::mem::take(&mut redraw_pending) || connection_status != previous_connection_status;
        let mut redraw_button_legend = false;
        previous_connection_status = connection_status;

        while let Ok(button_press) = button_events.try_recv() {
            inactivity_timer.record_activity(started_at.elapsed().as_millis() as u64);
            if !button_press.acknowledged_alarm {
                pending_button_events.push_back(button_press);
                continue;
            }

            log::info!(
                "[INPUT] urgent ACK event received dispatch_delay_ms={}",
                button_press.accepted_at.elapsed().as_millis()
            );
            if ui.press_action_button(2, &mut pager) == Some(Action::Acknowledge) {
                if let Some(audio) = &alarm_audio {
                    audio.set_sounding(false);
                }
                acknowledge_pending.store(false, Ordering::Release);
                acknowledge_available.store(false, Ordering::Release);
                previous_sounding = false;
                pending_button_count.fetch_sub(1, Ordering::AcqRel);
                redraw_button_legend = true;
                log::info!("[INPUT] BTN3 action=Acknowledge; applied before NVR event dispatch");
                log::info!("[ALARM] acknowledged all alarms received so far");
            } else {
                log::warn!(
                    "[INPUT] ACK latch no longer matches UI screen={:?}; deferring button event",
                    ui.screen
                );
                acknowledge_pending.store(false, Ordering::Release);
                pending_button_events.push_back(button_press);
            }
        }

        if let Some(receiver) = &alarm_snapshot_rows {
            for _ in 0..8 {
                if !pending_button_events.is_empty() {
                    break;
                }
                if let Ok(button_press) = button_events.try_recv() {
                    pending_button_events.push_back(button_press);
                    break;
                }
                match receiver.try_recv() {
                    Ok(update) => {
                        if let SnapshotOwner::Alarm(sequence) = update.owner {
                            ui.set_alarm_snapshot_row(sequence, update.row, &update.pixels);
                            if ui.screen == pager_ui::Screen::Alarm
                                && pager
                                    .alarms
                                    .get(pager.selected)
                                    .is_some_and(|alarm| alarm.sequence == sequence)
                                && !ui.is_asleep()
                            {
                                if let Err(error) = display.render_snapshot_row(
                                    update.row,
                                    &update.pixels,
                                    &mut transfer_buffer,
                                ) {
                                    log::error!("[LCD] streaming alarm row write failed: {error}");
                                    return;
                                }
                                if update.row == 0 {
                                    log::info!(
                                        "[SNAPSHOT] first alarm LCD row drawn sequence={sequence} elapsed_ms={}",
                                        update.elapsed_ms
                                    );
                                }
                            }
                        }
                    }
                    Err(TryRecvError::Disconnected) => break,
                    Err(TryRecvError::Empty) => break,
                }
            }
        }

        if let Some(receiver) = &area_snapshot_rows {
            for _ in 0..8 {
                if !pending_button_events.is_empty() {
                    break;
                }
                if let Ok(button_press) = button_events.try_recv() {
                    pending_button_events.push_back(button_press);
                    break;
                }
                match receiver.try_recv() {
                    Ok(update) => {
                        if let SnapshotOwner::Area(channel) = update.owner {
                            ui.set_camera_image_row(channel, update.row, &update.pixels);
                            if ui.screen == pager_ui::Screen::AreaEditor
                                && ui
                                    .cameras()
                                    .get(ui.selected_camera())
                                    .is_some_and(|camera| camera.index == channel)
                                && !ui.is_asleep()
                            {
                                if let Err(error) = display.render_area_snapshot_row(
                                    update.row,
                                    &update.pixels,
                                    &mut transfer_buffer,
                                ) {
                                    log::error!(
                                        "[LCD] streaming Area Settings row write failed: {error}"
                                    );
                                    return;
                                }
                                if update.row == 0 {
                                    log::info!(
                                        "[SNAPSHOT] first Area Settings LCD row drawn channel={channel} elapsed_ms={}",
                                        update.elapsed_ms
                                    );
                                }
                            }
                        }
                    }
                    Err(TryRecvError::Disconnected) | Err(TryRecvError::Empty) => break,
                }
            }
        }

        if let Some(receiver) = &history_snapshot_rows {
            for _ in 0..8 {
                if !pending_button_events.is_empty() {
                    break;
                }
                if let Ok(button_press) = button_events.try_recv() {
                    pending_button_events.push_back(button_press);
                    break;
                }
                match receiver.try_recv() {
                    Ok(update) => {
                        if let SnapshotOwner::History(history_id) = update.owner {
                            ui.set_history_snapshot_row(history_id, update.row, &update.pixels);
                            if ui.screen == pager_ui::Screen::History
                                && ui
                                    .selected_history_entry()
                                    .is_some_and(|entry| entry.id == history_id)
                                && !ui.is_asleep()
                            {
                                if let Err(error) = display.render_snapshot_row(
                                    update.row,
                                    &update.pixels,
                                    &mut transfer_buffer,
                                ) {
                                    log::error!(
                                        "[LCD] streaming history row write failed: {error}"
                                    );
                                    return;
                                }
                                if update.row == 0 {
                                    log::info!(
                                        "[SNAPSHOT] first history LCD row drawn id={history_id} elapsed_ms={}",
                                        update.elapsed_ms
                                    );
                                }
                            }
                        }
                    }
                    Err(TryRecvError::Disconnected) | Err(TryRecvError::Empty) => break,
                }
            }
        }

        if let Some(wifi) = &mut wifi {
            if let Some(status) = wifi.poll() {
                if connection_status != status {
                    log::info!("[LINK] STATUS {connection_status:?} -> {status:?}");
                    connection_status = status;
                    redraw = true;
                }
                if status == ConnectionStatus::WifiOffline {
                    wifi_loss_latched = true;
                } else if status == ConnectionStatus::WifiConnected && wifi.is_online() {
                    wifi_loss_latched = false;
                }
            }
        }
        if let Some((day, minute)) = clock::local_minute() {
            let minute_key = day.saturating_mul(1_440) + i64::from(minute);
            if last_schedule_minute != Some(minute_key) {
                let scheduled_mode = if last_schedule_minute.is_none() {
                    config
                        .as_ref()
                        .and_then(|config| scheduled_mode_at(&config.schedule, minute))
                } else {
                    config
                        .as_ref()
                        .and_then(|config| scheduled_transition_at(&config.schedule, minute))
                };
                if let Some(mode) = scheduled_mode {
                    if pager.mode != mode {
                        log::info!("[SCHEDULE] mode {:?} -> {:?}", pager.mode, mode);
                        pager.set_mode(mode);
                        redraw = true;
                    }
                }
                last_schedule_minute = Some(minute_key);
            }
            if displayed_minute_key != Some(minute_key) {
                displayed_minute_key = Some(minute_key);
                redraw = true;
            }
        }

        if !nvr_monitor_attempted && wifi.as_ref().is_some_and(wifi::WifiConnection::is_online) {
            nvr_monitor_attempted = true;
            if let Some(config) = config.as_ref() {
                if config.nvr.tls_insecure {
                    log::info!(
                        "[NVR] starting event subscription; endpoint and credentials hidden"
                    );
                    match nvr::NvrMonitor::start(config.nvr.clone()) {
                        Ok(monitor) => nvr_monitor = Some(monitor),
                        Err(error) => {
                            connection_status = ConnectionStatus::ConfigError;
                            log::error!("[NVR] {error}");
                            redraw = true;
                        }
                    }
                } else {
                    connection_status = ConnectionStatus::ConfigError;
                    log::error!(
                        "[NVR] this firmware currently requires tls_insecure=true for HTTPS"
                    );
                    redraw = true;
                }
            }
        }
        if let Some(monitor) = &nvr_monitor {
            for _ in 0..NVR_UPDATES_PER_LOOP {
                let Some(update) = monitor.try_recv() else {
                    break;
                };
                match update {
                    nvr::NvrUpdate::Time(timestamp_ms) => {
                        if !clock::is_trusted() {
                            clock::set_utc_millis(timestamp_ms, "NVR HTTP Date header");
                            redraw = true;
                        }
                    }
                    nvr::NvrUpdate::LocalTime(local_time) => {
                        if !clock::is_trusted() {
                            match clock::parse_local_timestamp_ms(&local_time) {
                                Some(timestamp_ms) => {
                                    if clock::set_utc_millis(
                                        timestamp_ms,
                                        "Dahua getCurrentTime API",
                                    ) {
                                        redraw = true;
                                    }
                                }
                                None => log::warn!(
                                    "[TIME] NVR current-time response could not be converted using the configured local timezone"
                                ),
                            }
                        }
                    }
                    nvr::NvrUpdate::Status(status) => {
                        if wifi_loss_latched {
                            continue;
                        }
                        let status = status.with_dropped_messages(nvr_dropped_messages);
                        if connection_status != status {
                            log::info!("[NVR] STATUS {connection_status:?} -> {status:?}");
                            connection_status = status;
                            redraw = true;
                        }
                    }
                    nvr::NvrUpdate::Dropped(total) => {
                        nvr_dropped_messages = total;
                        if !wifi_loss_latched && connection_status == ConnectionStatus::Online {
                            connection_status = ConnectionStatus::Overflow;
                            redraw = true;
                        }
                        log::warn!("[NVR] cumulative dropped messages={total}");
                    }
                    nvr::NvrUpdate::Message(pager_dahua::Message::Heartbeat) => {
                        // Frequent heartbeats are omitted; state transitions
                        // carry the useful liveness signal.
                    }
                    nvr::NvrUpdate::Message(pager_dahua::Message::Event(event)) => {
                        if matches!(
                            event.code.as_str(),
                            "SmartMotionHuman" | "SmartMotionVehicle"
                        ) {
                            log::info!(
                                "[NVR] smart event code={} action={} channel={}",
                                event.code,
                                event.action,
                                event.channel
                            );
                        }
                        // The NVR's event timestamps are also a clock source when
                        // the device has no internet access. Do this for
                        // ordinary motion events too; waiting for a valid object
                        // alarm could leave the schedule disabled indefinitely.
                        let nvr_timestamp_ms =
                            pager_dahua::event_timestamp_utc_ms(&event).or_else(|| {
                                event
                                    .data
                                    .get("LocaleTime")
                                    .and_then(serde_json::Value::as_str)
                                    .and_then(clock::parse_local_timestamp_ms)
                            });
                        if !clock::is_trusted()
                            && nvr_timestamp_ms.is_some_and(|timestamp| {
                                clock::set_utc_millis(timestamp, "Dahua event timestamp")
                            })
                        {
                            redraw = true;
                        }
                        let Some((rectangles, timestamp, kind)) =
                            pager_dahua::smart_motion_detection(&event)
                        else {
                            if matches!(
                                event.code.as_str(),
                                "SmartMotionHuman" | "SmartMotionVehicle"
                            ) {
                                log::info!(
                                    "[DETECTION] ignored {} action={} (only valid Start events alarm)",
                                    event.code, event.action
                                );
                            }
                            continue;
                        };
                        let event_id = event.data.get("EventID").and_then(|value| value.as_u64());
                        if let Some(event_id) = event_id {
                            let key = (event.channel, kind, event_id);
                            if seen_event_ids.contains(&key) {
                                log::info!(
                                    "[DETECTION] ignored duplicate event channel={}",
                                    event.channel
                                );
                                continue;
                            }
                            seen_event_ids.push_back(key);
                            if seen_event_ids.len() > 128 {
                                seen_event_ids.pop_front();
                            }
                        }
                        let Some(rectangle) = rectangles
                            .into_iter()
                            .map(|rect| Rectangle {
                                left: rect[0],
                                top: rect[1],
                                right: rect[2],
                                bottom: rect[3],
                            })
                            .find(|rect| ui.area_contains(event.channel as u8, *rect))
                        else {
                            log::info!(
                                "[DETECTION] ignored {} event outside saved area; channel={}",
                                kind.label(),
                                event.channel
                            );
                            continue;
                        };
                        let screen_before = ui.screen;
                        if let Some(sequence) = pager.detect_with_rectangle(
                            event.channel as u8,
                            now_ms,
                            Some(rectangle),
                        ) {
                            inactivity_timer
                                .record_activity(started_at.elapsed().as_millis() as u64);
                            ui.sync_alarms(&pager);
                            acknowledge_available.store(
                                ui.physical_actions()[2] == Some(Action::Acknowledge)
                                    && !acknowledge_pending.load(Ordering::Acquire),
                                Ordering::Release,
                            );
                            ui.set_alarm_timestamp(sequence, timestamp.clone());
                            ui.set_alarm_description(sequence, kind.label());
                            let sounding =
                                pager.sounding() && !acknowledge_pending.load(Ordering::Acquire);
                            if sounding != previous_sounding {
                                if let Some(audio) = &alarm_audio {
                                    audio.set_sounding(sounding);
                                }
                                log::info!(
                                    "[AUDIO] alarm sound {}",
                                    if sounding { "started" } else { "stopped" }
                                );
                                previous_sounding = sounding;
                            }
                            if pager.mode == pager_core::Mode::Muted {
                                log::info!(
                                    "[DETECTION] {} recorded silently in MUTED sequence={sequence} channel={}",
                                    kind.label(),
                                    event.channel + 1
                                );
                            } else {
                                log::info!(
                                    "[ALARM] created from {} Start sequence={sequence} channel={} mode=Armed",
                                    kind.label(),
                                    event.channel + 1
                                );
                            }
                            redraw = true;
                            let camera_name = ui
                                .cameras()
                                .get(event.channel as usize)
                                .map(|camera| camera.name.clone())
                                .unwrap_or_else(|| format!("Camera {}", event.channel + 1));
                            let history_record = match (event_history.as_mut(), storage.as_ref()) {
                                (Some(history), Some(storage)) => storage
                                    .with_activity(&mut status_leds, || {
                                        history.refresh_capacity(storage)?;
                                        let history_id = history.record(
                                            timestamp.clone(),
                                            camera_name.clone(),
                                            kind.label().to_owned(),
                                        )?;
                                        if let Err(error) = history.refresh_capacity(storage) {
                                            log::warn!("[STORAGE] post-event capacity refresh failed: {error}");
                                        }
                                        Ok(history_id)
                                    }),
                                _ => Err("SD history is unavailable".to_owned()),
                            };
                            let history_record = match history_record {
                                Ok(history_id) => {
                                    if let Some(history) = &event_history {
                                        ui.retain_history_ids(&history.entry_ids());
                                    }
                                    ui.add_history_entry(HistoryEntry {
                                        id: history_id,
                                        camera_name,
                                        timestamp: timestamp.clone(),
                                        description: kind.label().to_owned(),
                                        snapshot_file: None,
                                    });
                                    Some((history_id, event_timestamp_ms(&event)))
                                }
                                Err(error) => {
                                    log::error!(
                                        "[HISTORY] event metadata could not be saved: {error}"
                                    );
                                    None
                                }
                            };
                            if let Some((history_id, timestamp_ms)) = history_record {
                                alarm_history_ids.insert(sequence, (history_id, timestamp_ms));
                            }
                            let snapshot_queued =
                                alarm_snapshot_requests.as_ref().is_some_and(|sender| {
                                    sender.try_send((sequence, event.channel + 1)).is_ok()
                                });
                            if !snapshot_queued {
                                if let Some((history_id, _)) = alarm_history_ids.remove(&sequence) {
                                    ui.set_history_snapshot_failed(history_id);
                                }
                                ui.set_alarm_snapshot(sequence, None);
                                log::error!("[SNAPSHOT] alarm queue full or worker unavailable; sequence={sequence}");
                            } else {
                                log::info!(
                                    "[SNAPSHOT] queued alarm={sequence} channel={}",
                                    event.channel + 1
                                );
                            }
                            if screen_before != ui.screen {
                                log::info!(
                                    "[UI] screen {screen_before:?} -> {:?} (new alarm)",
                                    ui.screen
                                );
                            }
                            break;
                        } else if pager.mode == pager_core::Mode::Disarmed {
                            log::info!("[ALARM] detection ignored because mode is DISARMED");
                        } else {
                            log::warn!("[ALARM] alarm queue full; new detection dropped");
                        }
                    }
                }
            }
        }

        if demo_mode && !demo_alarm_fired && started_at.elapsed() >= demo_alarm_delay {
            demo_alarm_fired = true;
            if let Some((channel, rectangle)) = random_demo_detection(&ui) {
                let timestamp_ms = clock::observed_unix_millis().unwrap_or(0);
                let timestamp =
                    clock::local_timestamp().unwrap_or_else(|| "Unknown time".to_owned());
                log::info!(
                    "[DEMO] firing synthetic human alarm inside saved area: channel={channel}, rect=[{},{},{},{}]",
                    rectangle.left,
                    rectangle.top,
                    rectangle.right,
                    rectangle.bottom
                );
                if let Some(sequence) =
                    pager.detect_with_rectangle(channel, now_ms, Some(rectangle))
                {
                    inactivity_timer.record_activity(started_at.elapsed().as_millis() as u64);
                    ui.sync_alarms(&pager);
                    acknowledge_available.store(
                        ui.physical_actions()[2] == Some(Action::Acknowledge)
                            && !acknowledge_pending.load(Ordering::Acquire),
                        Ordering::Release,
                    );
                    ui.set_alarm_timestamp(sequence, timestamp.clone());
                    let camera_name = ui
                        .cameras()
                        .get(channel as usize)
                        .map(|camera| camera.name.clone())
                        .unwrap_or_else(|| format!("Camera {}", channel + 1));
                    let history_record = match (event_history.as_mut(), storage.as_ref()) {
                        (Some(history), Some(storage)) => {
                            storage.with_activity(&mut status_leds, || {
                                history.refresh_capacity(storage)?;
                                let history_id = history.record(
                                    timestamp.clone(),
                                    camera_name.clone(),
                                    "Human".to_owned(),
                                )?;
                                if let Err(error) = history.refresh_capacity(storage) {
                                    log::warn!(
                                        "[STORAGE] post-demo capacity refresh failed: {error}"
                                    );
                                }
                                Ok(history_id)
                            })
                        }
                        _ => Err("SD history is unavailable".to_owned()),
                    };
                    match history_record {
                        Ok(history_id) => {
                            if let Some(history) = &event_history {
                                ui.retain_history_ids(&history.entry_ids());
                            }
                            ui.add_history_entry(HistoryEntry {
                                id: history_id,
                                camera_name,
                                timestamp: timestamp.clone(),
                                description: "Human".to_owned(),
                                snapshot_file: None,
                            });
                            alarm_history_ids.insert(sequence, (history_id, timestamp_ms));
                        }
                        Err(error) => {
                            log::error!(
                                "[HISTORY] demo event metadata could not be saved: {error}"
                            );
                        }
                    }
                    let queued = alarm_snapshot_requests.as_ref().is_some_and(|sender| {
                        sender.try_send((sequence, u32::from(channel) + 1)).is_ok()
                    });
                    if !queued {
                        if let Some((history_id, _)) = alarm_history_ids.remove(&sequence) {
                            ui.set_history_snapshot_failed(history_id);
                        }
                        ui.set_alarm_snapshot(sequence, None);
                        log::error!("[SNAPSHOT] demo alarm queue full or unavailable");
                    }
                    redraw = true;
                    if pager.mode == pager_core::Mode::Muted {
                        log::info!(
                            "[DEMO] synthetic detection recorded silently in MUTED sequence={sequence} channel={channel}"
                        );
                    } else {
                        log::info!(
                            "[ALARM] demo alarm created sequence={sequence} channel={channel}"
                        );
                    }
                } else {
                    log::warn!(
                        "[DEMO] synthetic alarm was rejected in mode {:?}",
                        pager.mode
                    );
                }
            } else {
                log::warn!("[DEMO] no alarm: select at least one area cell in Area Settings");
            }
        }

        if let Some(receiver) = camera_refresh.as_ref() {
            match receiver.try_recv() {
                Ok(Ok(mut cameras)) => {
                    camera_refresh = None;
                    let Some(config) = config.as_mut() else {
                        ui.fail_camera_refresh();
                        redraw = true;
                        continue;
                    };
                    for camera in &mut cameras {
                        if let Some(saved) = config
                            .cameras
                            .iter()
                            .find(|saved| saved.camera_id == camera.name)
                        {
                            match saved.decode_mask() {
                                Ok(mask) => camera.area_mask = mask,
                                Err(_) => {
                                    log::warn!("[CONFIG] invalid saved camera area mask; using an empty mask");
                                }
                            }
                        }
                    }
                    let camera_settings = cameras
                        .iter()
                        .map(|camera| CameraSettings::identified(&camera.name, &camera.area_mask))
                        .collect::<Result<Vec<_>, _>>();
                    match camera_settings {
                        Ok(camera_settings) => {
                            let previous = std::mem::replace(&mut config.cameras, camera_settings);
                            let save_result = storage
                                .as_ref()
                                .ok_or_else(|| "SD configuration is unavailable".to_owned())
                                .and_then(|storage| storage.save_config(config, &mut status_leds));
                            if let Err(error) = save_result {
                                config.cameras = previous;
                                ui.fail_camera_refresh();
                                log::error!("[CAMERAS] refresh could not save config: {error}");
                            } else {
                                log::info!("[CAMERAS] refreshed and saved {} enabled camera(s); identifiers omitted", cameras.len());
                                ui.set_cameras(
                                    cameras
                                        .into_iter()
                                        .map(|camera| {
                                            let mut area =
                                                AreaCamera::new(camera.index, camera.name)
                                                    .with_address(camera.address);
                                            for (offset, selected) in
                                                camera.area_mask.into_iter().enumerate()
                                            {
                                                area.mask[offset / AREA_COLUMNS]
                                                    [offset % AREA_COLUMNS] = selected;
                                            }
                                            area
                                        })
                                        .collect(),
                                );
                            }
                        }
                        Err(_) => {
                            ui.fail_camera_refresh();
                            log::error!("[CAMERAS] refresh returned an invalid area mask");
                        }
                    }
                    redraw = true;
                }
                Ok(Err(error)) => {
                    camera_refresh = None;
                    ui.fail_camera_refresh();
                    log::error!("[CAMERAS] refresh failed: {error}");
                    redraw = true;
                }
                Err(TryRecvError::Disconnected) => {
                    camera_refresh = None;
                    ui.fail_camera_refresh();
                    log::error!("[CAMERAS] refresh worker stopped unexpectedly");
                    redraw = true;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        if let Some(receiver) = area_snapshot.as_ref() {
            match receiver.try_recv() {
                Ok((channel, Ok(image))) => {
                    area_snapshot = None;
                    area_snapshot_rows = None;
                    ui.set_camera_image(channel, Some(image));
                    log::info!("[SNAPSHOT] Area Settings image decoded for channel={channel}");
                    redraw = true;
                }
                Ok((channel, Err(error))) => {
                    area_snapshot = None;
                    area_snapshot_rows = None;
                    ui.set_camera_image(channel, None);
                    log::error!(
                        "[SNAPSHOT] Area Settings snapshot failed for channel={channel}: {error}"
                    );
                    redraw = true;
                }
                Err(TryRecvError::Disconnected) => {
                    area_snapshot = None;
                    area_snapshot_rows = None;
                    if let Some(camera) = ui.cameras().get(ui.selected_camera()) {
                        ui.set_camera_image(camera.index, None);
                    }
                    log::error!("[SNAPSHOT] Area Settings worker stopped unexpectedly");
                    redraw = true;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        let mut alarm_snapshot_worker_disconnected = false;
        if let Some(receiver) = &alarm_snapshot_results {
            loop {
                match receiver.try_recv() {
                    Ok((sequence, Ok((image, jpeg)))) => {
                        ui.set_alarm_snapshot(sequence, Some(image));
                        if ui.screen == pager_ui::Screen::Alarm
                            && !ui.is_asleep()
                            && pager
                                .alarms
                                .get(pager.selected)
                                .is_some_and(|alarm| alarm.sequence == sequence)
                        {
                            if let Some(rectangle) = pager
                                .alarms
                                .get(pager.selected)
                                .and_then(|alarm| alarm.rectangle)
                            {
                                if let Err(error) =
                                    display.render_alarm_rectangle(rectangle, &mut transfer_buffer)
                                {
                                    log::error!("[LCD] alarm rectangle draw failed: {error}");
                                    return;
                                }
                                log::info!("[LCD] alarm rectangle drawn after streamed snapshot");
                            }
                        }
                        log::info!("[SNAPSHOT] alarm image decoded sequence={sequence}");
                        if let Some((history_id, timestamp_ms)) =
                            alarm_history_ids.get(&sequence).copied()
                        {
                            let plan = match (event_history.as_mut(), storage.as_ref()) {
                                (Some(history), Some(storage)) => {
                                    storage.with_activity(&mut status_leds, || {
                                        history.refresh_capacity(storage)?;
                                        history.prepare_snapshot_write(
                                            history_id,
                                            timestamp_ms,
                                            jpeg.len(),
                                        )
                                    })
                                }
                                _ => Err("SD history is unavailable".to_owned()),
                            };
                            match (plan, &history_snapshot_save_requests) {
                                (Ok(plan), Some(sender)) => {
                                    let file_name = plan.file_name().to_owned();
                                    match sender.try_send((sequence, plan, jpeg)) {
                                        Ok(()) => {
                                            if let Err(error) =
                                                status_leds.set_storage_activity(true)
                                            {
                                                log::error!("[LED] {error}");
                                            }
                                            log::info!(
                                                "[HISTORY] snapshot SD write queued event={history_id} file={file_name}"
                                            );
                                        }
                                        Err(TrySendError::Full((_, plan, _))) => {
                                            if let Some(history) = event_history.as_mut() {
                                                let _ = history.finish_snapshot_write(
                                                    plan,
                                                    Err("snapshot writer queue is full".to_owned()),
                                                );
                                            }
                                            alarm_history_ids.remove(&sequence);
                                            ui.set_history_snapshot_failed(history_id);
                                            log::error!("[HISTORY] snapshot writer queue is full");
                                        }
                                        Err(TrySendError::Disconnected((_, plan, _))) => {
                                            if let Some(history) = event_history.as_mut() {
                                                let _ = history.finish_snapshot_write(
                                                    plan,
                                                    Err("snapshot writer stopped".to_owned()),
                                                );
                                            }
                                            alarm_history_ids.remove(&sequence);
                                            ui.set_history_snapshot_failed(history_id);
                                            history_snapshot_save_requests = None;
                                            history_snapshot_save_results = None;
                                            log::error!("[HISTORY] snapshot writer stopped");
                                        }
                                    }
                                }
                                (Ok(plan), None) => {
                                    if let Some(history) = event_history.as_mut() {
                                        let _ = history.finish_snapshot_write(
                                            plan,
                                            Err("snapshot writer is unavailable".to_owned()),
                                        );
                                    }
                                    alarm_history_ids.remove(&sequence);
                                    ui.set_history_snapshot_failed(history_id);
                                    log::error!("[HISTORY] snapshot writer is unavailable");
                                }
                                (Err(error), _) => {
                                    alarm_history_ids.remove(&sequence);
                                    ui.set_history_snapshot_failed(history_id);
                                    log::error!("[HISTORY] snapshot could not be queued: {error}");
                                }
                            }
                        }
                    }
                    Ok((sequence, Err(error))) => {
                        if let Some((history_id, _)) = alarm_history_ids.remove(&sequence) {
                            ui.set_history_snapshot_failed(history_id);
                        }
                        ui.set_alarm_snapshot(sequence, None);
                        log::error!(
                            "[SNAPSHOT] alarm download failed sequence={sequence}: {error}"
                        );
                        redraw |= ui.screen == pager_ui::Screen::Alarm
                            && pager
                                .alarms
                                .get(pager.selected)
                                .is_some_and(|alarm| alarm.sequence == sequence);
                    }
                    Err(TryRecvError::Disconnected) => {
                        log::error!("[SNAPSHOT] alarm download worker stopped unexpectedly");
                        for (_, (history_id, _)) in alarm_history_ids.drain() {
                            ui.set_history_snapshot_failed(history_id);
                        }
                        for alarm in &pager.alarms {
                            ui.set_alarm_snapshot(alarm.sequence, None);
                        }
                        redraw = true;
                        alarm_snapshot_worker_disconnected = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                }
            }
        }
        if alarm_snapshot_worker_disconnected {
            alarm_snapshot_requests = None;
            alarm_snapshot_results = None;
        }

        if let Some(receiver) = &history_snapshot_save_results {
            loop {
                match receiver.try_recv() {
                    Ok((sequence, plan, write_result)) => {
                        let history_id = alarm_history_ids.remove(&sequence).map(|(id, _)| id);
                        let result = match event_history.as_mut() {
                            Some(history) => match storage.as_ref() {
                                Some(storage) => storage.with_activity(&mut status_leds, || {
                                    let file_name =
                                        history.finish_snapshot_write(plan, write_result)?;
                                    if let Err(error) = history.refresh_capacity(storage) {
                                        log::warn!("[STORAGE] post-snapshot capacity refresh failed: {error}");
                                    }
                                    Ok(file_name)
                                }),
                                None => history.finish_snapshot_write(plan, write_result),
                            },
                            None => Err("SD history is unavailable".to_owned()),
                        };
                        if storage.is_none() {
                            let _ = status_leds.set_storage_activity(false);
                        }
                        if let Some(history_id) = history_id {
                            if let Some(history) = &event_history {
                                ui.retain_history_ids(&history.entry_ids());
                            }
                            match result {
                                Ok(file_name) => {
                                    ui.set_history_snapshot_file(history_id, file_name);
                                    log::info!(
                                        "[HISTORY] snapshot attached to event id={history_id}"
                                    );
                                }
                                Err(error) => {
                                    ui.set_history_snapshot_failed(history_id);
                                    log::error!("[HISTORY] snapshot could not be saved: {error}");
                                }
                            }
                            redraw |= ui.screen == pager_ui::Screen::History
                                && ui
                                    .selected_history_entry()
                                    .is_some_and(|entry| entry.id == history_id);
                        }
                    }
                    Err(TryRecvError::Disconnected) => {
                        history_snapshot_save_requests = None;
                        history_snapshot_save_results = None;
                        log::error!("[HISTORY] snapshot writer result channel disconnected");
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                }
            }
        }

        let sounding = pager.sounding() && !acknowledge_pending.load(Ordering::Acquire);
        if sounding != previous_sounding {
            if let Some(audio) = &alarm_audio {
                audio.set_sounding(sounding);
            }
            log::info!(
                "[AUDIO] alarm sound {}",
                if sounding { "started" } else { "stopped" }
            );
            previous_sounding = sounding;
        }

        if let Some((history_id, receiver)) = history_snapshot_receiver.as_ref() {
            match receiver.try_recv() {
                Ok(Ok(image)) => {
                    if let Err(error) = status_leds.set_storage_activity(false) {
                        log::error!("[LED] failed to end history read indication: {error}");
                    }
                    if ui.screen == pager_ui::Screen::History
                        && ui
                            .selected_history_entry()
                            .is_some_and(|entry| entry.id == *history_id)
                    {
                        let file_name = ui
                            .selected_history_entry()
                            .and_then(|entry| entry.snapshot_file.clone())
                            .unwrap_or_default();
                        ui.set_history_snapshot(*history_id, file_name, image);
                        redraw = true;
                    }
                    history_snapshot_receiver = None;
                }
                Ok(Err(error)) => {
                    let _ = status_leds.set_storage_activity(false);
                    ui.set_history_snapshot_failed(*history_id);
                    log::error!("[HISTORY] saved snapshot could not be loaded: {error}");
                    history_snapshot_receiver = None;
                    redraw = true;
                }
                Err(TryRecvError::Disconnected) => {
                    let _ = status_leds.set_storage_activity(false);
                    ui.set_history_snapshot_failed(*history_id);
                    history_snapshot_receiver = None;
                    redraw = true;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        if ui.screen != pager_ui::Screen::History {
            history_snapshot_attempt = None;
        } else if history_snapshot_receiver.is_none() {
            let selected_snapshot = ui
                .selected_history_entry()
                .map(|entry| (entry.id, entry.snapshot_file.clone()));
            if let Some((history_id, snapshot_file)) = selected_snapshot {
                if history_snapshot_attempt != Some((history_id, snapshot_file.clone())) {
                    history_snapshot_attempt = Some((history_id, snapshot_file.clone()));
                    if let Some(file_name) = snapshot_file {
                        match history::EventHistory::snapshot_path(&file_name) {
                            Ok(path) => {
                                ui.set_history_snapshot_loading(history_id);
                                if let Err(error) = status_leds.set_storage_activity(true) {
                                    log::error!(
                                        "[LED] failed to show history read activity: {error}"
                                    );
                                }
                                let (sender, receiver) = mpsc::sync_channel(1);
                                let (row_sender, row_receiver) = mpsc::sync_channel(2);
                                let worker = thread::Builder::new()
                                    .name("history-snapshot".to_owned())
                                    .stack_size(16 * 1024)
                                    .spawn(move || {
                                        let read_started = std::time::Instant::now();
                                        log::info!(
                                            "[SNAPSHOT] history JPEG read started id={history_id}"
                                        );
                                        let result = std::fs::File::open(path)
                                            .map_err(|_| "saved JPEG could not be read".to_owned())
                                            .and_then(|file| {
                                                pager_dahua::read_limited_bytes(
                                                    file,
                                                    MAX_SNAPSHOT_BYTES,
                                                )
                                                .map_err(|error| match error {
                                                    pager_dahua::BoundedReadError::Read => {
                                                        "saved JPEG read failed".to_owned()
                                                    }
                                                    pager_dahua::BoundedReadError::TooLarge => {
                                                        "saved JPEG exceeds the device limit"
                                                            .to_owned()
                                                    }
                                                    pager_dahua::BoundedReadError::InsufficientMemory => {
                                                        "insufficient free PSRAM for saved JPEG"
                                                            .to_owned()
                                                    }
                                                })
                                            })
                                            .and_then(|jpeg| {
                                                log::info!(
                                                    "[SNAPSHOT] history JPEG read complete id={history_id} bytes={} elapsed_ms={}",
                                                    jpeg.len(),
                                                    read_started.elapsed().as_millis()
                                                );
                                                let decode_started = std::time::Instant::now();
                                                log::info!(
                                                    "[SNAPSHOT] block JPEG decode started source=history id={history_id} bytes={}",
                                                    jpeg.len()
                                                );
                                                let result = decode_snapshot_in_blocks(
                                                    &jpeg,
                                                    SnapshotOwner::History(history_id),
                                                    row_sender.clone(),
                                                );
                                                match &result {
                                                    Ok(image) => log::info!(
                                                        "[SNAPSHOT] JPEG decode complete source=history id={history_id} pixels={} elapsed_ms={}",
                                                        image.len(),
                                                        decode_started.elapsed().as_millis()
                                                    ),
                                                    Err(error) => log::warn!(
                                                        "[SNAPSHOT] JPEG decode failed source=history id={history_id} elapsed_ms={} error={error}",
                                                        decode_started.elapsed().as_millis()
                                                    ),
                                                }
                                                result
                                            });
                                        let _ = sender.send(result);
                                    });
                                if worker.is_ok() {
                                    history_snapshot_receiver = Some((history_id, receiver));
                                    history_snapshot_rows = Some(row_receiver);
                                } else {
                                    let _ = status_leds.set_storage_activity(false);
                                    ui.set_history_snapshot_failed(history_id);
                                }
                                redraw = true;
                            }
                            Err(error) => {
                                ui.set_history_snapshot_failed(history_id);
                                log::error!("[HISTORY] invalid saved snapshot reference: {error}");
                                redraw = true;
                            }
                        }
                    } else if !ui.history_snapshot_pending(history_id) {
                        ui.set_history_snapshot_failed(history_id);
                    }
                }
            }
        }

        let area_editor_before_input = ui.area_editor_visual_state();
        let full_redraw_pending_before_input = redraw;

        while let Some(button_press) = pending_button_events
            .pop_front()
            .or_else(|| button_events.try_recv().ok())
        {
            let button_index = button_press.index;
            log::info!(
                "[INPUT] queued button press index={} ack_latched={} dispatch_delay_ms={}",
                button_index,
                button_press.acknowledged_alarm,
                button_press.accepted_at.elapsed().as_millis()
            );
            if button_index == 0 {
                inactivity_timer.record_activity(started_at.elapsed().as_millis() as u64);
                let was_asleep = ui.is_asleep();
                if was_asleep && ui.press_joystick() {
                    log::info!("[INPUT] joystick press=wake; screen={:?}", ui.screen);
                    redraw = true;
                } else if let Some(action) = ui.press_joystick_select(&mut pager) {
                    log::info!("[INPUT] joystick action={action:?}; screen={:?}", ui.screen);
                    redraw = true;
                    if matches!(action, Action::OpenSelectedSetting | Action::OpenAreas)
                        && ui.screen == pager_ui::Screen::AreaCameras
                    {
                        camera_refresh = begin_camera_refresh(&mut ui, config.as_ref());
                    }
                    if action == Action::SelectAreaCamera {
                        if let Some((result, rows)) = begin_area_snapshot(&mut ui, config.as_ref())
                        {
                            area_snapshot = Some(result);
                            area_snapshot_rows = Some(rows);
                        }
                    }
                } else if ui.press_joystick() {
                    log::info!(
                        "[INPUT] joystick press=toggle area cell; screen={:?}",
                        ui.screen
                    );
                    redraw = true;
                }
            } else {
                let physical_index = button_index - 1;
                let previous_screen = ui.screen;
                let previous_asleep = ui.is_asleep();
                if let Some(action) = ui.press_action_button(physical_index, &mut pager) {
                    inactivity_timer.record_activity(started_at.elapsed().as_millis() as u64);
                    log::info!(
                        "[INPUT] BTN{} action={action:?}; screen={previous_screen:?}->{:?}; asleep={previous_asleep}->{}",
                        physical_index + 1,
                        ui.screen,
                        ui.is_asleep()
                    );
                    if action == Action::Acknowledge {
                        redraw_button_legend = true;
                        if let Some(audio) = &alarm_audio {
                            audio.set_sounding(false);
                        }
                        acknowledge_pending.store(false, Ordering::Release);
                        previous_sounding = false;
                        log::info!("[ALARM] acknowledged all alarms received so far");
                    } else {
                        redraw = true;
                    }
                    if action == Action::SaveSchedule {
                        persist_schedule(
                            &mut ui,
                            &mut config,
                            storage.as_ref(),
                            &mut status_leds,
                            &mut pager,
                        );
                        redraw = true;
                    }
                    if action == Action::SaveAreas {
                        persist_areas(&mut ui, &mut config, storage.as_ref(), &mut status_leds);
                        redraw = true;
                    }
                    if matches!(action, Action::OpenSelectedSetting | Action::OpenAreas)
                        && ui.screen == pager_ui::Screen::AreaCameras
                    {
                        camera_refresh = begin_camera_refresh(&mut ui, config.as_ref());
                        redraw = true;
                    }
                    if action == Action::SelectAreaCamera {
                        if let Some((result, rows)) = begin_area_snapshot(&mut ui, config.as_ref())
                        {
                            area_snapshot = Some(result);
                            area_snapshot_rows = Some(rows);
                        }
                    }
                }
            }
            if button_press.acknowledged_alarm {
                acknowledge_pending.store(false, Ordering::Release);
            }
            acknowledge_available.store(
                ui.physical_actions()[2] == Some(Action::Acknowledge)
                    && !acknowledge_pending.load(Ordering::Acquire),
                Ordering::Release,
            );
            pending_button_count.fetch_sub(1, Ordering::AcqRel);
        }

        acknowledge_available.store(
            ui.physical_actions()[2] == Some(Action::Acknowledge)
                && !acknowledge_pending.load(Ordering::Acquire),
            Ordering::Release,
        );

        match display.poll_touch() {
            Ok(position) => {
                if let Some(event) = touch_tracker.poll(position) {
                    inactivity_timer.record_activity(started_at.elapsed().as_millis() as u64);
                    let effect = touch_gesture.apply(event, &mut ui, &mut pager);
                    match effect {
                        TouchEffect::None => {}
                        TouchEffect::Wake => {
                            log::info!("[INPUT] touch woke LCD; screen={:?}", ui.screen);
                            redraw = true;
                        }
                        TouchEffect::Redraw => {
                            if !matches!(event, TouchEvent::Moved(_))
                                || ui.screen != pager_ui::Screen::AreaEditor
                            {
                                log::info!("[INPUT] touch {event:?}; screen={:?}", ui.screen);
                            }
                            redraw = true;
                        }
                        TouchEffect::ScreenChanged { from, to } => {
                            log::info!("[INPUT] touch changed screen {from:?} -> {to:?}");
                            match (from, to) {
                                (pager_ui::Screen::Settings, pager_ui::Screen::AreaCameras) => {
                                    camera_refresh = begin_camera_refresh(&mut ui, config.as_ref());
                                }
                                (pager_ui::Screen::AreaCameras, pager_ui::Screen::AreaEditor) => {
                                    if let Some((result, rows)) =
                                        begin_area_snapshot(&mut ui, config.as_ref())
                                    {
                                        area_snapshot = Some(result);
                                        area_snapshot_rows = Some(rows);
                                    }
                                }
                                _ => {}
                            }
                            redraw = true;
                        }
                    }
                }
            }
            Err(error) => {
                log::error!("[TOUCH] read failed: {error}");
                return;
            }
        }

        if last_axis_read.elapsed() >= std::time::Duration::from_millis(30) {
            let current_x = match joystick_x.read_raw() {
                Ok(value) => value,
                Err(error) => {
                    log::error!("[JOYSTICK] X read failed: {error}");
                    return;
                }
            };
            let current_y = match joystick_y.read_raw() {
                Ok(value) => value,
                Err(error) => {
                    log::error!("[JOYSTICK] Y read failed: {error}");
                    return;
                }
            };
            let direction =
                classify_joystick(current_x, current_y, joystick_center.0, joystick_center.1);
            let now_ms = started_at.elapsed().as_millis() as u64;
            if direction.is_some() {
                inactivity_timer.record_activity(now_ms);
            }
            if let Some(direction) = joystick_repeater.poll(direction, now_ms) {
                if ui.joystick_move(direction, &mut pager) {
                    log::info!(
                        "[INPUT] joystick direction={direction:?}; screen={:?}",
                        ui.screen
                    );
                    redraw = true;
                }
            }

            last_axis_read = std::time::Instant::now();
        }

        let idle_now_ms = started_at.elapsed().as_millis() as u64;
        if !ui.is_asleep() && inactivity_timer.has_timed_out(idle_now_ms) {
            if ui.sleep_display() {
                log::info!(
                    "[POWER] display sleeping after {} seconds without user activity",
                    DISPLAY_IDLE_TIMEOUT_MS / 1_000
                );
                redraw = true;
            }
        }

        if let Err(error) = status_leds.set_armed(pager.mode == pager_core::Mode::Armed) {
            log::error!("[LED] failed to update armed status: {error}");
            return;
        }

        if redraw && !full_redraw_pending_before_input {
            if let (Some(previous), Some(current)) =
                (area_editor_before_input, ui.area_editor_visual_state())
            {
                if previous.camera_index == current.camera_index {
                    let area_update = display.render_area_editor_changes(
                        &ui,
                        &previous,
                        &current,
                        &mut area_cell_buffer,
                        &mut transfer_buffer,
                    );
                    match area_update {
                        Ok(true) => redraw = false,
                        Ok(false) => {}
                        Err(error) => {
                            log::error!("[LCD] area cell refresh failed: {error}");
                            return;
                        }
                    }
                }
            }
        }

        if redraw {
            let time = clock::display_time();
            match display.render_ui(
                &ui,
                &pager,
                connection_status,
                &time,
                &mut tile_buffer,
                &mut transfer_buffer,
                || {
                    acknowledge_pending.load(Ordering::Acquire)
                        || pending_button_count.load(Ordering::Acquire) > 0
                },
            ) {
                Ok(true) => {}
                Ok(false) => redraw_pending = true,
                Err(error) => {
                    log::error!("[LCD] redraw failed: {error}");
                    return;
                }
            }
        } else if redraw_button_legend {
            if let Err(error) =
                display.render_button_legend(&ui, &mut tile_buffer, &mut transfer_buffer)
            {
                log::error!("[LCD] button legend refresh failed: {error}");
                return;
            }
        }

        if last_heartbeat.elapsed() >= std::time::Duration::from_secs(60) {
            let uptime = started_at.elapsed().as_secs();
            let free_heap = unsafe { esp_idf_svc::sys::esp_get_free_heap_size() };
            log::info!(
                "[HEARTBEAT] alive uptime={}s free_heap={} bytes",
                uptime,
                free_heap
            );
            last_heartbeat = std::time::Instant::now();
        }

        esp_idf_svc::hal::delay::FreeRtos::delay_ms(10);
    }
}

fn scheduled_mode_at(schedule: &ScheduleSettings, minute: u16) -> Option<pager_core::Mode> {
    schedule.mode_at_minute(minute).map(|mode| match mode {
        pager_dahua::ScheduledMode::Armed => pager_core::Mode::Armed,
        pager_dahua::ScheduledMode::Disarmed => pager_core::Mode::Disarmed,
    })
}

fn random_demo_detection(ui: &Ui) -> Option<(u8, Rectangle)> {
    let candidates = (0..ui.cameras().len().min(6))
        .flat_map(|camera| {
            ui.selected_area_cells(camera as u8)
                .into_iter()
                .map(move |(row, col)| (camera as u8, row, col))
        })
        .collect::<Vec<_>>();
    let entropy = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as usize;
    let &(camera, row, col) = candidates.get(entropy % candidates.len().max(1))?;
    let seed = entropy as u32 ^ (u32::from(camera) << 24) ^ (row as u32 * 65_537) ^ col as u32;
    let rectangle = pager_ui::demo_rectangle_for_cell(row, col, seed)?;
    ui.area_contains(camera, rectangle)
        .then_some((camera, rectangle))
}

fn scheduled_transition_at(schedule: &ScheduleSettings, minute: u16) -> Option<pager_core::Mode> {
    schedule
        .transition_at_minute(minute)
        .map(|mode| match mode {
            pager_dahua::ScheduledMode::Armed => pager_core::Mode::Armed,
            pager_dahua::ScheduledMode::Disarmed => pager_core::Mode::Disarmed,
        })
}

fn persist_schedule(
    ui: &mut Ui,
    config: &mut Option<Config>,
    storage: Option<&storage::Storage>,
    leds: &mut leds::StatusLeds<'_>,
    pager: &mut Pager,
) {
    if !ui.schedule_values_valid() {
        ui.schedule_save_failed(true);
        log::warn!("[CONFIG] schedule save rejected because the times are invalid");
        return;
    }
    let (Some(storage), Some(config)) = (storage, config.as_mut()) else {
        ui.schedule_save_failed(false);
        log::error!("[CONFIG] schedule save failed; SD configuration is unavailable");
        return;
    };

    let old_schedule = config.schedule.clone();
    let (
        auto_arm_enabled,
        auto_arm_hour,
        auto_arm_minute,
        auto_disarm_enabled,
        auto_disarm_hour,
        auto_disarm_minute,
    ) = ui.schedule_values();
    config.schedule = ScheduleSettings {
        auto_arm_enabled,
        auto_arm_hour,
        auto_arm_minute,
        auto_disarm_enabled,
        auto_disarm_hour,
        auto_disarm_minute,
    };
    match storage.save_config(config, leds) {
        Ok(()) => {
            ui.schedule_save_completed();
            log::info!("[CONFIG] schedule saved to SD");
            if let Some((_, minute)) = clock::local_minute() {
                if let Some(mode) = scheduled_mode_at(&config.schedule, minute) {
                    if pager.mode != mode {
                        log::info!(
                            "[SCHEDULE] applying saved schedule: {:?} -> {:?}",
                            pager.mode,
                            mode
                        );
                        pager.set_mode(mode);
                    }
                }
            }
        }
        Err(error) => {
            config.schedule = old_schedule;
            ui.schedule_save_failed(false);
            log::error!("[CONFIG] {error}");
        }
    }
}

fn configured_areas(config: &Option<Config>) -> Vec<AreaCamera> {
    let Some(config) = config else {
        return Vec::new();
    };
    config
        .cameras
        .iter()
        .enumerate()
        .filter_map(|(position, camera)| {
            let mask = camera.decode_mask().ok()?;
            let mut area = AreaCamera::new(position as u32 + 1, camera.camera_id.clone());
            for (offset, selected) in mask.into_iter().enumerate() {
                area.mask[offset / AREA_COLUMNS][offset % AREA_COLUMNS] = selected;
            }
            Some(area)
        })
        .collect()
}

fn spawn_camera_refresh(
    config: NvrConfig,
) -> Result<Receiver<Result<Vec<Camera>, String>>, String> {
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("camera-refresh".to_owned())
        .stack_size(16 * 1024)
        .spawn(move || {
            let result = nvr::fetch_cameras(&config);
            let _ = sender.send(result);
        })
        .map_err(|_| "camera refresh thread could not start".to_owned())?;
    Ok(receiver)
}

fn begin_camera_refresh(
    ui: &mut Ui,
    config: Option<&Config>,
) -> Option<Receiver<Result<Vec<Camera>, String>>> {
    ui.begin_camera_refresh();
    match config.map(|config| config.nvr.clone()) {
        Some(nvr_config) => match spawn_camera_refresh(nvr_config) {
            Ok(receiver) => Some(receiver),
            Err(error) => {
                ui.fail_camera_refresh();
                log::error!("[CAMERAS] could not start refresh: {error}");
                None
            }
        },
        None => {
            ui.fail_camera_refresh();
            None
        }
    }
}

fn begin_area_snapshot(ui: &mut Ui, config: Option<&Config>) -> Option<AreaSnapshotWorker> {
    let channel = ui
        .cameras()
        .get(ui.selected_camera())
        .map(|camera| camera.index)?;
    match config.and_then(|config| spawn_area_snapshot(config.nvr.clone(), channel).ok()) {
        Some(worker) => Some(worker),
        None => {
            ui.set_camera_image(channel, None);
            log::error!("[SNAPSHOT] could not start Area Settings download");
            None
        }
    }
}

fn spawn_area_snapshot(config: NvrConfig, channel: u32) -> Result<AreaSnapshotWorker, String> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let (row_sender, row_receiver) = mpsc::sync_channel(2);
    thread::Builder::new()
        .name("area-snapshot".to_owned())
        .stack_size(16 * 1024)
        .spawn(move || {
            let result = fetch_and_decode_area_snapshot(&config, channel, row_sender);
            let _ = sender.send((channel, result));
        })
        .map_err(|_| "snapshot worker could not start".to_owned())?;
    Ok((receiver, row_receiver))
}

fn spawn_alarm_snapshot_worker(config: NvrConfig) -> Result<AlarmSnapshotWorker, String> {
    let (request_sender, request_receiver) = mpsc::sync_channel::<(u64, u32)>(8);
    let (result_sender, result_receiver) = mpsc::sync_channel(1);
    let (row_sender, row_receiver) = mpsc::sync_channel(2);
    thread::Builder::new()
        .name("alarm-snapshot".to_owned())
        .stack_size(16 * 1024)
        .spawn(move || {
            while let Ok((sequence, channel)) = request_receiver.recv() {
                let result =
                    fetch_and_decode_alarm_snapshot(&config, channel, sequence, row_sender.clone());
                if result_sender.send((sequence, result)).is_err() {
                    break;
                }
            }
        })
        .map_err(|_| "alarm snapshot worker could not start".to_owned())?;
    Ok((request_sender, result_receiver, row_receiver))
}

fn spawn_history_snapshot_writer() -> Result<
    (
        SyncSender<SnapshotSaveRequest>,
        Receiver<SnapshotSaveResult>,
    ),
    String,
> {
    let (request_sender, request_receiver) = mpsc::sync_channel::<SnapshotSaveRequest>(2);
    let (result_sender, result_receiver) = mpsc::sync_channel::<SnapshotSaveResult>(2);
    thread::Builder::new()
        .name("history-snapshot-writer".to_owned())
        .stack_size(8 * 1024)
        .spawn(move || {
            while let Ok((sequence, plan, jpeg)) = request_receiver.recv() {
                let started_at = std::time::Instant::now();
                log::info!(
                    "[HISTORY] snapshot SD write started sequence={sequence} bytes={}",
                    jpeg.len()
                );
                let result = history::EventHistory::write_snapshot_file(&plan, &jpeg);
                log::info!(
                    "[HISTORY] snapshot SD write {} sequence={sequence} elapsed_ms={}",
                    if result.is_ok() { "complete" } else { "failed" },
                    started_at.elapsed().as_millis()
                );
                if result_sender.send((sequence, plan, result)).is_err() {
                    break;
                }
            }
        })
        .map_err(|_| "history snapshot writer could not start".to_owned())?;
    Ok((request_sender, result_receiver))
}

fn fetch_and_decode_area_snapshot(
    config: &NvrConfig,
    channel: u32,
    preview_sender: SyncSender<SnapshotRow>,
) -> Result<Vec<Rgb565>, String> {
    let download_started = std::time::Instant::now();
    log::info!("[SNAPSHOT] download started source=area channel={channel}");
    let jpeg = match nvr::fetch_snapshot(config, channel) {
        Ok(jpeg) => {
            log::info!(
                "[SNAPSHOT] download complete source=area channel={channel} bytes={} elapsed_ms={}",
                jpeg.len(),
                download_started.elapsed().as_millis()
            );
            jpeg
        }
        Err(error) => {
            log::warn!(
                "[SNAPSHOT] download failed source=area channel={channel} elapsed_ms={} error={error}",
                download_started.elapsed().as_millis()
            );
            return Err(error);
        }
    };

    let decode_started = std::time::Instant::now();
    log::info!(
        "[SNAPSHOT] block JPEG decode started source=area channel={channel} bytes={}",
        jpeg.len()
    );
    match decode_snapshot_in_blocks(&jpeg, SnapshotOwner::Area(channel), preview_sender) {
        Ok(image) => {
            log::info!(
                "[SNAPSHOT] block JPEG decode complete source=area channel={channel} pixels={} elapsed_ms={}",
                image.len(),
                decode_started.elapsed().as_millis()
            );
            Ok(image)
        }
        Err(error) => {
            log::warn!(
                "[SNAPSHOT] block JPEG decode failed source=area channel={channel} elapsed_ms={} error={error}",
                decode_started.elapsed().as_millis()
            );
            Err(error)
        }
    }
}

fn fetch_and_decode_alarm_snapshot(
    config: &NvrConfig,
    channel: u32,
    sequence: u64,
    preview_sender: SyncSender<SnapshotRow>,
) -> Result<(Vec<Rgb565>, Vec<u8>), String> {
    let download_started = std::time::Instant::now();
    log::info!("[SNAPSHOT] download started source=alarm channel={channel}");
    let jpeg = nvr::fetch_snapshot(config, channel).map_err(|error| {
        log::warn!(
            "[SNAPSHOT] download failed source=alarm channel={channel} elapsed_ms={} error={error}",
            download_started.elapsed().as_millis()
        );
        error
    })?;
    log::info!(
        "[SNAPSHOT] download complete source=alarm channel={channel} bytes={} elapsed_ms={}",
        jpeg.len(),
        download_started.elapsed().as_millis()
    );

    let decode_started = std::time::Instant::now();
    log::info!(
        "[SNAPSHOT] block JPEG decode started source=alarm channel={channel} bytes={}",
        jpeg.len()
    );
    let image = match decode_snapshot_in_blocks(
        &jpeg,
        SnapshotOwner::Alarm(sequence),
        preview_sender,
    ) {
        Ok(image) => {
            log::info!(
                "[SNAPSHOT] block JPEG decode complete source=alarm channel={channel} pixels={} elapsed_ms={}",
                image.len(),
                decode_started.elapsed().as_millis()
            );
            image
        }
        Err(error) => {
            log::warn!(
                "[SNAPSHOT] block JPEG decode failed source=alarm channel={channel} elapsed_ms={} error={error}",
                decode_started.elapsed().as_millis()
            );
            return Err(error);
        }
    };
    Ok((image, jpeg))
}

fn event_timestamp_ms(event: &pager_dahua::Event) -> u64 {
    pager_dahua::event_timestamp_utc_ms(event)
        .or_else(|| {
            event
                .data
                .get("LocaleTime")
                .and_then(serde_json::Value::as_str)
                .and_then(clock::parse_local_timestamp_ms)
        })
        .or_else(clock::observed_unix_millis)
        .unwrap_or(0)
}

fn decode_snapshot_in_blocks(
    jpeg: &[u8],
    owner: SnapshotOwner,
    sender: SyncSender<SnapshotRow>,
) -> Result<Vec<Rgb565>, String> {
    if jpeg.is_empty() || jpeg.len() > i32::MAX as usize {
        return Err("JPEG input size is outside the decoder limit".to_owned());
    }

    let sink = Box::new(JpegBlockSink {
        owner,
        sender,
        source_width: 0,
        source_height: 0,
        next_target_row: 0,
        resizer: None,
        image: vec![Rgb565::BLACK; (AREA_IMAGE_WIDTH * AREA_IMAGE_HEIGHT) as usize],
        callback_error: None,
        started_at: std::time::Instant::now(),
    });
    let sink_pointer = Box::into_raw(sink);
    let mut image_width = 0_u16;
    let mut image_height = 0_u16;
    // SAFETY: the JPEG slice and boxed callback context stay alive for the
    // synchronous C decode call. The C bridge calls back only during that call.
    let decoder_result = unsafe {
        pager_jpeg_decode_blocks(
            jpeg.as_ptr(),
            jpeg.len(),
            jpeg_block_ready,
            sink_pointer.cast(),
            &mut image_width,
            &mut image_height,
        )
    };
    // SAFETY: ownership of the box was transferred above and the C function
    // does not retain the callback context after it returns.
    let mut sink = unsafe { Box::from_raw(sink_pointer) };
    if let Some(error) = sink.callback_error.take() {
        return Err(error);
    }
    if decoder_result != 0 {
        return Err(format!(
            "Espressif block JPEG decoder error {decoder_result}"
        ));
    }
    if image_width == 0
        || image_height == 0
        || sink.next_target_row != AREA_IMAGE_HEIGHT as usize
        || !sink
            .resizer
            .as_ref()
            .is_some_and(Rgb565AreaResizer::is_complete)
    {
        return Err(format!(
            "block JPEG decoder returned incomplete geometry {image_width}x{image_height} rows={}",
            sink.next_target_row
        ));
    }
    if sink.source_width != usize::from(image_width)
        || sink.source_height != usize::from(image_height)
    {
        return Err("block callback dimensions do not match JPEG header".to_owned());
    }
    log::info!(
        "[SNAPSHOT] block JPEG dimensions={}x{}; LCD output={}x{}",
        image_width,
        image_height,
        AREA_IMAGE_WIDTH,
        AREA_IMAGE_HEIGHT
    );
    Ok(sink.image)
}

fn persist_areas(
    ui: &mut Ui,
    config: &mut Option<Config>,
    storage: Option<&storage::Storage>,
    leds: &mut leds::StatusLeds<'_>,
) {
    let (Some(storage), Some(config)) = (storage, config.as_mut()) else {
        ui.save_failed();
        log::error!("[CONFIG] area save failed; SD configuration is unavailable");
        return;
    };
    let updated = ui
        .cameras()
        .iter()
        .map(|camera| {
            let mask = camera.mask.iter().flatten().copied().collect::<Vec<_>>();
            CameraSettings::identified(&camera.name, &mask)
        })
        .collect::<Result<Vec<_>, _>>();
    let Ok(updated) = updated else {
        ui.save_failed();
        log::error!("[CONFIG] area save failed; a camera mask was invalid");
        return;
    };
    let previous = std::mem::replace(&mut config.cameras, updated);
    match storage.save_config(config, leds) {
        Ok(()) => {
            ui.save_completed();
            log::info!(
                "[CONFIG] saved area masks for {} camera(s)",
                config.cameras.len()
            );
        }
        Err(error) => {
            config.cameras = previous;
            ui.save_failed();
            log::error!("[CONFIG] {error}");
        }
    }
}

fn quiet_wifi_driver_logs() {
    // Keep the pager's concise [WIFI] status logs while suppressing verbose
    // ESP-IDF driver output, which can include the network name and IP address.
    unsafe {
        let error_level = esp_idf_svc::sys::esp_log_level_t_ESP_LOG_ERROR;
        for tag in [
            c"wifi",
            c"wifi_init",
            c"phy_init",
            c"pp",
            c"net80211",
            c"sdspi_transaction",
        ] {
            esp_idf_svc::sys::esp_log_level_set(tag.as_ptr(), error_level);
        }
    }
}
